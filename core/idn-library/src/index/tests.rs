use super::*;

fn dir(t: &str) -> idn_common::testing::TempDir {
    idn_common::testing::TempDir::new(&format!("lib-index-{t}"))
}

#[test]
fn ids_and_paths_from_files_stay_inside_the_library() {
    assert!(is_id("0123456789abcdef") && !is_id("../../..") && !is_id("/srv"));
    assert!(is_sha(&"a".repeat(64)) && !is_sha("../x"));
    for ok in [
        "a.mp4",
        "Sunday/Welcome.mp4",
        "@NAS/x/y.wav",
        "Sunday/take:1.mp4",
    ] {
        assert!(is_safe_path(ok), "{ok}");
    }
    for bad in [
        "",
        "/etc/shadow",
        "../x",
        "a/../../x",
        "a//b",
        "./a",
        "a\\..\\b",
        "a\0b",
    ] {
        assert!(!is_safe_path(bad), "{bad:?}");
    }
    // (A drive on Windows; a plain name elsewhere.)
    for drive in ["C:x", "Sunday/a:b.mp4"] {
        assert_eq!(is_safe_path(drive), !cfg!(windows), "{drive}");
    }
    // An entry naming a place outside, or an id that isn't one: not taken.
    let e = |id: &str, path: &str| Entry::from_json(&json!({"id": id, "path": path}));
    assert!(e("0123456789abcdef", "a.mp4").is_some());
    assert!(e("/srv", "a.mp4").is_none() && e("0123456789abcdef", "/abs").is_none());
    let t = json!({"entry": {"id": "../..", "path": "x.mp4"}, "at": 0});
    assert!(Trashed::from_json(&t).is_none());
}

#[test]
fn readable_index_refuses_a_folder_without_one() {
    let d = dir("readable");
    // No such folder, and a folder with no index: refused, nothing written.
    let e = readable_index(&d.join("nowhere")).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::NotFound);
    let e = readable_index(&d).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::NotFound);
    assert!(!d.join(META_DIR).exists());
    // Once indexed, it reads.
    std::fs::write(d.join("a.mp4"), b"aaaa").unwrap();
    let mut ix = Index::open(&d);
    assert!(ix.rescan());
    ix.save().unwrap();
    let v: Value = serde_json::from_str(&readable_index(&d).unwrap()).unwrap();
    assert_eq!(v["items"].as_array().map(|a| a.len()), Some(1));
}

/// A file in the library's exports is local only, as a recording is: known from its
/// place, through a look and a reopen; elsewhere (a folder only named so lower down, or
/// `Exports` as a file's name) a file isn't.
#[test]
fn exports_are_local_only() {
    assert!(in_exports("Exports/Sunday/main.wav") && in_exports("exports/x.wav"));
    for not in [
        "Exports",
        "Sunday/Exports/x.wav",
        "ExportsX/x.wav",
        "@NAS/Exports/x.wav",
    ] {
        assert!(!in_exports(not), "{not}");
    }
    let d = dir("exports");
    std::fs::create_dir_all(d.join("Exports/Sunday/stems")).unwrap();
    std::fs::write(d.join("Exports/Sunday/main.wav"), b"main").unwrap();
    std::fs::write(d.join("Exports/Sunday/stems/01 Kick.wav"), b"kick").unwrap();
    std::fs::write(d.join("Welcome.mp4"), b"welcome").unwrap();
    crate::recording::fake(&d, "Sunday", 480);
    let mut ix = Index::open(&d);
    assert!(ix.rescan());
    let only = |ix: &Index, p: &str| ix.by_path(p).unwrap().local_only();
    let check = |ix: &Index| {
        assert_eq!(ix.by_path("Exports/Sunday/main.wav").unwrap().kind, "sound");
        assert!(only(ix, "Exports/Sunday/main.wav"));
        assert!(only(ix, "Exports/Sunday/stems/01 Kick.wav"));
        assert!(only(ix, "Recordings/Sunday"));
        assert!(!only(ix, "Welcome.mp4"));
    };
    check(&ix);
    ix.save().unwrap();
    ix.rescan();
    check(&ix);
    drop(ix);
    let mut ix = Index::open(&d);
    ix.rescan();
    check(&ix);
}

#[test]
fn ids_last_through_renames_and_moves() {
    let d = dir("ids");
    std::fs::write(d.join("a.mp4"), b"aaaa").unwrap();
    std::fs::create_dir_all(d.join("Sunday")).unwrap();
    let mut ix = Index::open(&d);
    assert!(ix.rescan());
    let id = ix.by_path("a.mp4").unwrap().id.clone();
    assert_eq!(id.len(), 16);
    // Moved and renamed: the same item.
    std::fs::rename(d.join("a.mp4"), d.join("Sunday/Welcome.mp4")).unwrap();
    assert!(ix.rescan());
    assert_eq!(ix.by_path("Sunday/Welcome.mp4").unwrap().id, id);
    assert!(ix.by_path("a.mp4").is_none());
    let (ch, next, missed) = ix.changes(0);
    assert!(!missed && next == ix.seq());
    assert_eq!(
        ch.iter().map(|c| c.kind).collect::<Vec<_>>(),
        ["added", "changed"]
    );
    // Saved and opened again: the same.
    ix.save().unwrap();
    let ix2 = Index::open(&d);
    assert_eq!(ix2.get(&id).unwrap().path, "Sunday/Welcome.mp4");
}

/// A file moved away and back after a look found it gone (out of the folder, or to a
/// name the library doesn't take): the same item again, at its place, removed and
/// added; also after the index was saved and opened between; not after the time kept.
#[test]
fn a_file_back_after_a_look_found_it_gone_keeps_its_id() {
    let d = dir("gone-back");
    std::fs::write(d.join("a.mp4"), b"aaaa").unwrap();
    let out = idn_common::testing::TempDir::new("lib-index-gone-out");
    let mut ix = Index::open(&d);
    assert!(ix.rescan());
    let id = ix.by_path("a.mp4").unwrap().id.clone();
    let away = || std::fs::rename(d.join("a.mp4"), out.join("a.mp4")).unwrap();
    let back = || std::fs::rename(out.join("a.mp4"), d.join("a.mp4")).unwrap();
    away();
    assert!(ix.rescan());
    assert!(ix.get(&id).is_none());
    back();
    assert!(ix.rescan());
    assert_eq!(ix.by_path("a.mp4").unwrap().id, id);
    let (ch, _, _) = ix.changes(0);
    assert_eq!(
        ch.iter().map(|c| c.kind).collect::<Vec<_>>(),
        ["added", "removed", "added"]
    );
    assert!(ch.iter().all(|c| c.id == id));
    // Saved and opened between the two looks: the same.
    away();
    assert!(ix.rescan());
    ix.save().unwrap();
    let mut ix = Index::open(&d);
    back();
    assert!(ix.rescan());
    assert_eq!(ix.by_path("a.mp4").unwrap().id, id);
    // Back at another name: a new item, and that one again once its bytes are read.
    hash_all(&mut ix);
    away();
    assert!(ix.rescan());
    assert!(ix.get(&id).is_none());
    std::fs::rename(out.join("a.mp4"), d.join("b.mp4")).unwrap();
    assert!(ix.rescan());
    assert_ne!(ix.by_path("b.mp4").unwrap().id, id);
    hash_all(&mut ix);
    assert_eq!(ix.by_path("b.mp4").unwrap().id, id);
    // Kept no longer: a new item.
    ix.set_gone_kept_s(1);
    away_b(&d, &out);
    assert!(ix.rescan());
    ix.gone.iter_mut().for_each(|(_, at, _)| *at = 0);
    std::fs::rename(out.join("b.mp4"), d.join("b.mp4")).unwrap();
    assert!(ix.rescan());
    assert_ne!(ix.by_path("b.mp4").unwrap().id, id);
}

fn away_b(d: &Path, out: &Path) {
    std::fs::rename(d.join("b.mp4"), out.join("b.mp4")).unwrap();
}

/// A file copied back with another time after its item went away: by its SHA-256,
/// once worked out, that item again (the new id removed). A file rewritten in place
/// to the same bytes as one gone stays itself.
#[test]
fn a_file_back_with_another_time_is_its_item_by_sha() {
    let d = dir("gone-sha");
    std::fs::write(d.join("a.mp4"), b"aaaa").unwrap();
    std::fs::write(d.join("keep.mp4"), b"kkkkkk").unwrap();
    let mut ix = Index::open(&d);
    assert!(ix.rescan());
    let a = ix.by_path("a.mp4").unwrap().clone();
    let keep = ix.by_path("keep.mp4").unwrap().id.clone();
    let sha = sha256_of(&d.join("a.mp4"), 0).unwrap();
    ix.set_sha(&a.id, (a.size, a.mtime), sha.clone());
    std::fs::remove_file(d.join("a.mp4")).unwrap();
    assert!(ix.rescan());
    // (Another time: a size the move match can't take.)
    std::fs::write(d.join("copy.mp4"), b"aaaa").unwrap();
    let f = std::fs::File::options()
        .write(true)
        .open(d.join("copy.mp4"))
        .unwrap();
    f.set_modified(UNIX_EPOCH + std::time::Duration::from_secs(1_000_000))
        .unwrap();
    drop(f);
    assert!(ix.rescan());
    let new = ix.by_path("copy.mp4").unwrap().clone();
    assert_ne!(new.id, a.id);
    ix.set_sha(&new.id, (new.size, new.mtime), sha.clone());
    assert_eq!(ix.by_path("copy.mp4").unwrap().id, a.id);
    assert!(ix.get(&new.id).is_none());
    assert_eq!(ix.by_sha(&sha).unwrap().id, a.id);
    // Rewritten in place to the bytes of one gone: itself still.
    std::fs::remove_file(d.join("copy.mp4")).unwrap();
    assert!(ix.rescan());
    std::fs::write(d.join("keep.mp4"), b"aaaa").unwrap();
    assert!(ix.rescan());
    let k = ix.by_path("keep.mp4").unwrap().clone();
    ix.set_sha(&k.id, (k.size, k.mtime), sha);
    assert_eq!(ix.by_path("keep.mp4").unwrap().id, keep);
}

/// The SHA-256 of every item that waits for it worked out, as the library's background
/// does.
fn hash_all(ix: &mut Index) {
    while let Some((id, path)) = ix.unhashed().into_iter().next() {
        let next = ix.next_unhashed(|_| true).unwrap();
        assert_eq!((&next.id, &next.path), (&id, &path), "the list's first");
        let f = ix.full(&path).unwrap();
        let m = std::fs::metadata(&f).unwrap();
        ix.set_sha(&id, (m.len(), mtime_of(&m)), sha256_of(&f, 0).unwrap());
    }
}

/// The next item to hash without the list is the list's first of those that may be done:
/// a check of a new file's size, new files, others, then the other checks.
#[test]
fn the_next_to_hash_is_the_lists_first() {
    let d = dir("next-unhashed");
    let mut ix = Index::open(&d);
    for (id, size, sha, unsettled) in [
        ("a", 9, Some("00"), true),
        ("b", 5, None, false),
        ("c", 7, None, true),
        ("d", 7, Some("01"), true),
        ("e", 8, None, true),
        ("f", 7, Some("02"), false),
        ("g", 7, Some("03"), true),
    ] {
        let mut e = Entry::new(id.into(), format!("{id}.mp4"), size, 1);
        (e.sha256, e.unsettled) = (sha.map(str::to_owned), unsettled);
        ix.put(e);
    }
    let list: Vec<String> = ix.unhashed().into_iter().map(|(id, _)| id).collect();
    assert_eq!(list, ["d", "g", "c", "e", "b", "a"]);
    let mut done: Vec<String> = Vec::new();
    while let Some(e) = ix.next_unhashed(|e| !done.contains(&e.id)) {
        let id = e.id.clone();
        done.push(id);
    }
    assert_eq!(done, list);
    // (Those that may not be done still count as new files.)
    let left = |e: &Entry| e.sha256.is_some();
    assert_eq!(ix.next_unhashed(left).unwrap().id, "d");
}

/// `bytes` in the file at `path` (its folder made), last changed at `mtime`.
fn put_at(path: &Path, bytes: &[u8], mtime: u64) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(UNIX_EPOCH + std::time::Duration::from_secs(mtime))
        .unwrap();
}

/// Eight files of one size and time, each with its own bytes, `FOLDER/N.mp4` titled `clip
/// N`, hashed; their ids by number.
fn eight_alike(d: &Path, folder: &str) -> (Index, Vec<String>) {
    for n in 0..8 {
        let f = d.join(folder).join(format!("{n}.mp4"));
        put_at(&f, format!("bytes {n}").as_bytes(), 1_000_000);
    }
    let mut ix = Index::open(d);
    assert!(ix.rescan());
    let ids: Vec<String> = (0..8)
        .map(|n| {
            let p = format!("{folder}/{n}.mp4");
            ix.by_path(&p).unwrap().id.clone()
        })
        .collect();
    for (n, id) in ids.iter().enumerate() {
        ix.set_info(id, &format!("clip {n}"), &[]).unwrap();
    }
    hash_all(&mut ix);
    (ix, ids)
}

/// Item `id` is here with the bytes and the title of clip `n`, its SHA-256 theirs.
fn is_clip(ix: &Index, id: &str, n: usize) {
    let e = ix.get(id).unwrap();
    let f = ix.full(&e.path).unwrap();
    assert_eq!(std::fs::read(&f).unwrap(), format!("bytes {n}").as_bytes());
    assert_eq!(e.title, format!("clip {n}"));
    assert_eq!(e.sha256, Some(sha256_of(&f, 0).unwrap()));
    assert!(!e.unsettled);
}

/// A folder of files of one size and time renamed: each keeps its id at once, by its
/// name, and has its own bytes. (Seven of eight had another's id and SHA-256.)
#[test]
fn a_renamed_folder_of_files_alike_keeps_each_id() {
    let d = dir("alike-folder");
    let (mut ix, ids) = eight_alike(&d, "Loops");
    std::fs::rename(d.join("Loops"), d.join("Sunday")).unwrap();
    assert!(ix.rescan());
    for (n, id) in ids.iter().enumerate() {
        assert_eq!(ix.get(id).unwrap().path, format!("Sunday/{n}.mp4"));
    }
    hash_all(&mut ix);
    assert_eq!(ix.items.len(), 8);
    assert!(ix.gone.is_empty());
    for (n, id) in ids.iter().enumerate() {
        is_clip(&ix, id, n);
    }
}

/// Files of one size and time renamed in their folder: new ids for a moment, none
/// another's, then each its own again by its bytes, also when the index was closed and
/// opened between, and still in its set though the set was changed meanwhile.
#[test]
fn renamed_files_alike_get_their_ids_back_by_their_bytes() {
    let d = dir("alike-names");
    let (mut ix, ids) = eight_alike(&d, "Loops");
    for n in 0..8 {
        let to = d.join(format!("Loops/{}.mp4", (b'a' + 7 - n) as char));
        std::fs::rename(d.join(format!("Loops/{n}.mp4")), to).unwrap();
    }
    assert!(ix.rescan());
    assert!(ids.iter().all(|id| ix.get(id).is_none()));
    assert_eq!((ix.items.len(), ix.gone.len()), (8, 8));
    assert_eq!(ix.set_items_kept(&ids), ids, "kept in their sets");
    ix.save().unwrap();
    let mut ix = Index::open(&d);
    ix.rescan();
    hash_all(&mut ix);
    assert_eq!(ix.items.len(), 8);
    assert!(ix.gone.is_empty());
    for (n, id) in ids.iter().enumerate() {
        is_clip(&ix, id, n);
    }
}

/// Files renamed, and the library closed for longer than items are kept aside before they
/// were read: each is still its item once it is. Then the one with no file is let go of.
#[test]
fn an_item_a_file_to_be_read_may_be_is_not_let_go_of() {
    let d = dir("alike-late");
    let (mut ix, ids) = eight_alike(&d, "Loops");
    std::fs::remove_file(d.join("Loops/0.mp4")).unwrap();
    for n in 1..8 {
        let to = d.join(format!("Loops/x{n}.mp4"));
        std::fs::rename(d.join(format!("Loops/{n}.mp4")), to).unwrap();
    }
    assert!(ix.rescan());
    assert_eq!(ix.gone.len(), 8);
    ix.gone.iter_mut().for_each(|(_, at, _)| *at = 0);
    // (One of another size: no file may be it.)
    let other = Entry {
        sha256: Some("ab".repeat(32)),
        ..Entry::new("00112233445566aa".into(), "other.mp4".into(), 99, 1)
    };
    ix.gone.push_back((other, 0, false));
    ix.save().unwrap();
    let mut ix = Index::open(&d);
    ix.rescan();
    assert_eq!(ix.gone.len(), 8);
    hash_all(&mut ix);
    for (n, id) in ids.iter().enumerate().skip(1) {
        is_clip(&ix, id, n);
    }
    assert_eq!(ix.gone.len(), 1);
    ix.rescan();
    assert!(ix.gone.is_empty());
}

/// An item kept aside a file still to be read may be is not among the oldest let go of
/// when there are too many; once the file is read, it is.
#[test]
fn an_item_waited_for_is_kept_beside_the_most_kept_aside() {
    let d = dir("gone-max-late");
    put_at(&d.join("new.mp4"), b"n", 1_000_000);
    let mut ix = Index::open(&d);
    ix.rescan();
    let now = idn_common::epoch::secs();
    let e = |n: usize, size: u64| Entry {
        sha256: Some("ab".repeat(32)),
        ..Entry::new(format!("{n:016x}"), format!("f{n}.mp4"), size, 1)
    };
    ix.gone.push_back((e(0, 1), now, false));
    for n in 1..=GONE_KEPT_MAX + 5 {
        ix.gone.push_back((e(n, 2), now, false));
    }
    ix.rescan();
    assert_eq!(ix.gone.len(), GONE_KEPT_MAX + 1);
    assert_eq!(ix.gone[0].0.id, format!("{:016x}", 0));
    assert_eq!(ix.gone[1].0.id, format!("{:016x}", 6));
    hash_all(&mut ix);
    ix.rescan();
    assert_eq!(ix.gone.len(), GONE_KEPT_MAX);
    assert_eq!(ix.gone[0].0.id, format!("{:016x}", 6));
}

/// A holder that gives all its marks again while an item is kept aside still holds it when
/// it is back.
#[test]
fn a_mark_on_an_item_kept_aside_stays() {
    let d = dir("alike-marks");
    let (mut ix, ids) = eight_alike(&d, "Loops");
    std::fs::rename(d.join("Loops/2.mp4"), d.join("Loops/x.mp4")).unwrap();
    std::fs::rename(d.join("Loops/3.mp4"), d.join("Loops/y.mp4")).unwrap();
    ix.rescan();
    assert!(ix.get(&ids[2]).is_none());
    let mut all = ids[..4].to_vec();
    all.push("made-up".into());
    assert_eq!(ix.mark("show-app", "set", &all).unwrap(), 4);
    hash_all(&mut ix);
    assert_eq!(ix.holders(&ids[2]), ["show-app"]);
    assert!(ix.delete(&ids[2], "x").is_err());
}

/// One file deleted and another of the same size and time renamed between two looks: the
/// renamed one is itself, never the deleted one.
#[test]
fn one_deleted_and_one_renamed_are_told_apart() {
    let d = dir("alike-deleted");
    let (mut ix, ids) = eight_alike(&d, "Loops");
    std::fs::remove_file(d.join("Loops/0.mp4")).unwrap();
    std::fs::rename(d.join("Loops/1.mp4"), d.join("Loops/x.mp4")).unwrap();
    assert!(ix.rescan());
    let now = &ix.by_path("Loops/x.mp4").unwrap().id;
    assert!(!ids.contains(now));
    hash_all(&mut ix);
    assert_eq!(ix.by_path("Loops/x.mp4").unwrap().id, ids[1]);
    is_clip(&ix, &ids[1], 1);
    assert!(ix.get(&ids[0]).is_none());
}

/// A new file of the size and time of one gone before is a new item with its own SHA-256;
/// under that one's name in another folder it is taken for it, until its bytes are read.
#[test]
fn a_new_file_like_one_gone_is_a_new_item() {
    let d = dir("alike-new");
    let (mut ix, ids) = eight_alike(&d, "Loops");
    std::fs::remove_file(d.join("Loops/0.mp4")).unwrap();
    assert!(ix.rescan());
    put_at(&d.join("Loops/new.mp4"), b"other 0", 1_000_000);
    assert!(ix.rescan());
    hash_all(&mut ix);
    let e = ix.by_path("Loops/new.mp4").unwrap();
    assert!(!ids.contains(&e.id));
    assert_eq!(
        e.sha256,
        Some(sha256_of(&d.join("Loops/new.mp4"), 0).unwrap())
    );
    put_at(&d.join("Else/0.mp4"), b"other 1", 1_000_000);
    assert!(ix.rescan());
    hash_all(&mut ix);
    let e = ix.by_path("Else/0.mp4").unwrap();
    assert!(!ids.contains(&e.id));
    assert!(e.title.is_empty());
    assert!(ix.gone.iter().any(|(g, ..)| g.id == ids[0]));
}

/// The only file gone and the only one new have the same size and time, but other bytes:
/// taken for a move, then put right once the bytes are read; the item gone is itself again
/// when its file comes back.
#[test]
fn a_move_that_was_none_is_put_right() {
    let d = dir("not-moved");
    put_at(&d.join("a.mp4"), b"aaaa", 1_000_000);
    let mut ix = Index::open(&d);
    ix.rescan();
    hash_all(&mut ix);
    let a = ix.by_path("a.mp4").unwrap().id.clone();
    ix.set_info(&a, "A", &[]).unwrap();
    std::fs::remove_file(d.join("a.mp4")).unwrap();
    put_at(&d.join("b.mp4"), b"bbbb", 1_000_000);
    ix.rescan();
    assert_eq!(ix.by_path("b.mp4").unwrap().id, a);
    let (_, at, _) = ix.changes(0);
    hash_all(&mut ix);
    let b = ix.by_path("b.mp4").unwrap().clone();
    assert_ne!(b.id, a);
    assert!(b.title.is_empty());
    assert_eq!(b.sha256, Some(sha256_of(&d.join("b.mp4"), 0).unwrap()));
    let told: Vec<_> = ix
        .changes(at)
        .0
        .into_iter()
        .map(|c| (c.kind, c.id))
        .collect();
    assert_eq!(told, [("removed", a.clone()), ("added", b.id.clone())]);
    put_at(&d.join("c.mp4"), b"aaaa", 2_000_000);
    ix.rescan();
    hash_all(&mut ix);
    let c = ix.by_path("c.mp4").unwrap();
    assert_eq!((c.id.as_str(), c.title.as_str()), (a.as_str(), "A"));
    assert_eq!(ix.by_path("b.mp4").unwrap().id, b.id);
}

/// The first of the items, none of them hashed, that has a title.
fn titled(ix: &Index) -> Option<&Entry> {
    ix.items().find(|e| !e.title.is_empty())
}

/// An item with no SHA-256 yet: moved or renamed it keeps its id, also over a save; a file
/// of its size and second with other bytes at another place, or at its own, is a new item.
/// (It got the item's id and title for good: nothing was there to check it against.)
#[test]
fn an_unhashed_item_is_held_to_its_files_ends() {
    let d = dir("ends");
    put_at(&d.join("a.mp4"), b"aaaa", 1_000_000);
    let mut ix = Index::open(&d);
    ix.rescan();
    let a = ix.by_path("a.mp4").unwrap().id.clone();
    ix.set_info(&a, "A", &[]).unwrap();
    std::fs::rename(d.join("a.mp4"), d.join("b.mp4")).unwrap();
    ix.rescan();
    assert_eq!(ix.by_path("b.mp4").unwrap().id, a);
    ix.save().unwrap();
    let mut ix = Index::open(&d);
    assert!(ix.get(&a).unwrap().ends.is_some());
    // Another file in its stead, elsewhere.
    std::fs::remove_file(d.join("b.mp4")).unwrap();
    put_at(&d.join("c.mp4"), b"cccc", 1_000_000);
    ix.rescan();
    assert_ne!(ix.by_path("c.mp4").unwrap().id, a);
    assert!(titled(&ix).is_none());
    // At its own place, and under its name.
    put_at(&d.join("b.mp4"), b"bbbb", 1_000_000);
    put_at(&d.join("Else/b.mp4"), b"eeee", 1_000_000);
    ix.rescan();
    assert!(titled(&ix).is_none());
    // Its own file back: itself.
    std::fs::remove_file(d.join("Else/b.mp4")).unwrap();
    std::fs::remove_file(d.join("b.mp4")).unwrap();
    std::fs::remove_file(d.join("c.mp4")).unwrap();
    ix.rescan();
    put_at(&d.join("b.mp4"), b"aaaa", 1_000_000);
    ix.rescan();
    assert_eq!(titled(&ix).map(|e| e.id.as_str()), Some(a.as_str()));
    // Once hashed, its SHA-256 says it all.
    hash_all(&mut ix);
    assert!(ix.items().all(|e| e.ends.is_none()));
}

/// The ends of a file are its first and last bytes; those not read by the look are listed
/// for the background, and not taken for a file that changed meanwhile.
#[test]
fn a_files_ends_are_read_in_the_background_too() {
    let d = dir("ends-later");
    let mut bytes = vec![7u8; 300_000];
    put_at(&d.join("a.mp4"), &bytes, 1_000_000);
    let mut ix = Index::open(&d);
    ix.rescan();
    let e = ix.by_path("a.mp4").unwrap().clone();
    ix.items.get_mut(&e.id).unwrap().ends = None;
    let read = |ix: &Index| {
        let (id, f) = ix.without_ends().next().unwrap();
        assert_eq!(id, e.id);
        (f.at, f.read())
    };
    let (at, ends) = read(&ix);
    assert_eq!(ends, e.ends);
    // (The last byte another one.)
    bytes[299_999] = 8;
    put_at(&d.join("a.mp4"), &bytes, 1_000_000);
    assert_ne!(read(&ix).1, e.ends);
    // (Written since it was found.)
    put_at(&d.join("a.mp4"), &bytes, 1_000_001);
    assert_eq!(read(&ix).1, None);
    ix.set_ends(&e.id, (at.0, at.1 + 1), ends.clone().unwrap());
    assert!(ix.get(&e.id).unwrap().ends.is_none());
    ix.set_ends(&e.id, at, ends.unwrap());
    assert!(ix.without_ends().next().is_none());
}

/// A recording, which never has a SHA-256, is held to its manifest: renamed it is itself,
/// another one of its size and second in its stead is not.
#[test]
fn a_recording_is_held_to_its_manifest() {
    let d = dir("ends-recording");
    let at = |dir: &Path| {
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let f = std::fs::File::options().write(true).open(e.path()).unwrap();
            f.set_modified(UNIX_EPOCH + std::time::Duration::from_secs(1_000_000))
                .unwrap();
        }
    };
    at(&crate::recording::fake(&d, "One", 480));
    let mut ix = Index::open(&d);
    ix.rescan();
    let one = ix.by_path("Recordings/One").unwrap().id.clone();
    let recs = d.join("Recordings");
    std::fs::rename(recs.join("One"), recs.join("Two")).unwrap();
    ix.rescan();
    assert_eq!(ix.by_path("Recordings/Two").unwrap().id, one);
    // Another one, started a second later.
    std::fs::remove_dir_all(recs.join("Two")).unwrap();
    let three = crate::recording::fake(&d, "Three", 480);
    let manifest = three.join(crate::recording::SESSION);
    let text = std::fs::read_to_string(&manifest).unwrap();
    std::fs::write(&manifest, text.replace("10:30:00", "10:30:01")).unwrap();
    at(&three);
    ix.rescan();
    assert_ne!(ix.by_path("Recordings/Three").unwrap().id, one);
}

/// Files whose sizes tell them apart keep their ids at once when their folder is renamed
/// and they are too, with the SHA-256 they had, which is checked afterwards.
#[test]
fn a_renamed_folder_keeps_its_ids_at_once() {
    let d = dir("folder-sizes");
    for n in 1..5usize {
        put_at(
            &d.join(format!("A/{n}.mp4")),
            "x".repeat(n).as_bytes(),
            1_000_000,
        );
    }
    let mut ix = Index::open(&d);
    ix.rescan();
    hash_all(&mut ix);
    let was: Vec<Entry> = ix.items().cloned().collect();
    std::fs::rename(d.join("A"), d.join("B")).unwrap();
    for n in 1..5 {
        std::fs::rename(d.join(format!("B/{n}.mp4")), d.join(format!("B/n{n}.mp4"))).unwrap();
    }
    ix.rescan();
    for e in &was {
        let now = ix.get(&e.id).unwrap();
        assert_eq!(now.path, format!("B/n{}.mp4", e.size));
        assert_eq!(now.sha256, e.sha256);
    }
    assert_eq!(ix.unhashed().len(), 4);
    hash_all(&mut ix);
    assert!(ix.unhashed().is_empty() && ix.gone.is_empty());
    assert!(was.iter().all(|e| ix.get(&e.id).is_some()));
}

/// A new id marked in use and titled before its bytes were read answers as the item it
/// turns out to be, which has the mark and the title.
#[test]
fn a_new_id_in_use_answers_as_the_item_it_is() {
    let d = dir("alike-held");
    let (mut ix, ids) = eight_alike(&d, "Loops");
    std::fs::rename(d.join("Loops/2.mp4"), d.join("Loops/x.mp4")).unwrap();
    std::fs::rename(d.join("Loops/3.mp4"), d.join("Loops/y.mp4")).unwrap();
    ix.rescan();
    let x = ix.by_path("Loops/x.mp4").unwrap().id.clone();
    ix.mark("show-app", "add", std::slice::from_ref(&x))
        .unwrap();
    ix.set_info(&x, "Named now", &[]).unwrap();
    hash_all(&mut ix);
    assert_eq!(ix.resolve(&x), ids[2]);
    assert_eq!(ix.holders(&ids[2]), ["show-app"]);
    assert_eq!(ix.get(&x).unwrap().title, "Named now");
    is_clip(&ix, &ids[3], 3);
}

/// The items whose file has another SHA-256, every file read as a check of the library
/// does.
fn read_for_check(ix: &Index) -> Vec<Checked> {
    let mut all = ix.to_check();
    for x in &mut all {
        x.sha = sha256_of(&ix.full(&x.path).unwrap(), 0).unwrap();
    }
    all.retain(|x| x.sha != x.was);
    all
}

/// The items of [`eight_alike`] with their files swapped round: each carries the id, title
/// and SHA-256 of the next one's file.
fn swapped(d: &Path) -> (Index, Vec<String>) {
    let (mut ix, ids) = eight_alike(d, "Loops");
    let mut all: Vec<Entry> = ids.iter().map(|id| ix.take(id).unwrap()).collect();
    for (n, e) in all.iter_mut().enumerate() {
        e.path = format!("Loops/{}.mp4", (n + 1) % 8);
    }
    all.into_iter().for_each(|e| ix.put(e));
    (ix, ids)
}

/// Eight items that each carry another file's id are put right in one step, those marked
/// in use too; a library that is right has nothing to put right.
#[test]
fn items_with_another_files_id_are_put_right_at_once() {
    let d = dir("right-swapped");
    let (mut ix, ids) = swapped(&d);
    ix.mark("show-app", "add", &ids[..1]).unwrap();
    let wrong = read_for_check(&ix);
    assert_eq!(wrong.len(), 8);
    let (_, at, _) = ix.changes(0);
    let r = ix.put_right(&wrong);
    assert_eq!(
        (r.put_right, r.new_ids, r.kept_aside, r.skipped),
        (8, 0, 0, 0)
    );
    assert!(ix.gone.is_empty());
    for (n, id) in ids.iter().enumerate() {
        is_clip(&ix, id, n);
        assert_eq!(ix.get(id).unwrap().path, format!("Loops/{n}.mp4"));
    }
    assert_eq!(ix.holders(&ids[0]), ["show-app"]);
    assert!(ix.changes(at).0.iter().all(|c| c.kind == "changed"));
    assert!(read_for_check(&ix).is_empty());
    let (seq, was) = (ix.seq(), ix.items.clone());
    let r = ix.put_right(&[]);
    assert!(r.given.is_empty());
    assert_eq!((ix.seq(), &ix.items), (seq, &was));
}

/// A file whose item is gone for good gets a new id, and the item it carried, whose own
/// file is not here, is kept aside, then itself again when that file comes back.
#[test]
fn a_file_whose_item_is_gone_gets_a_new_id() {
    let d = dir("right-gone");
    let (mut ix, ids) = swapped(&d);
    // (Clip 0's file away with the item it carries, clip 7's.)
    std::fs::remove_file(d.join("Loops/0.mp4")).unwrap();
    ix.rescan();
    ix.gone.clear();
    let wrong = read_for_check(&ix);
    let r = ix.put_right(&wrong);
    assert_eq!((r.put_right, r.new_ids, r.kept_aside), (6, 1, 1));
    for (n, id) in ids.iter().enumerate().take(7).skip(1) {
        is_clip(&ix, id, n);
    }
    let new = ix.by_path("Loops/7.mp4").unwrap();
    assert!(!ids.contains(&new.id) && new.title.is_empty());
    assert!(ix.get(&ids[0]).is_none());
    put_at(&d.join("back.mp4"), b"bytes 0", 2_000_000);
    ix.rescan();
    hash_all(&mut ix);
    is_clip(&ix, &ids[0], 0);
}

/// An item that carries the only file left of another item, neither one's own bytes or
/// item here any more: the file is not taken for that item edited in place, which looks the
/// same. It gets a new id, without the other's title.
#[test]
fn a_file_with_a_deleted_items_id_does_not_keep_it() {
    let d = dir("right-deleted");
    put_at(&d.join("a.mp4"), b"aaaa", 1_000_000);
    put_at(&d.join("b.mp4"), b"bbbb", 1_000_000);
    let mut ix = Index::open(&d);
    ix.rescan();
    hash_all(&mut ix);
    let mut a = ix.by_path("a.mp4").unwrap().clone();
    let b = ix.by_path("b.mp4").unwrap().id.clone();
    ix.set_info(&a.id, "A", &[]).unwrap();
    // (File a deleted, file b renamed and once taken for item a; item b let go of.)
    std::fs::remove_file(d.join("a.mp4")).unwrap();
    std::fs::rename(d.join("b.mp4"), d.join("c.mp4")).unwrap();
    ix.take(&b);
    a.title = "A".into();
    a.path = "c.mp4".into();
    let id = a.id.clone();
    ix.put(a);
    let r = ix.put_right(&read_for_check(&ix));
    assert_eq!((r.put_right, r.new_ids, r.kept_aside), (0, 1, 1));
    let c = ix.by_path("c.mp4").unwrap();
    assert!(c.id != id && c.title.is_empty());
}

/// `bytes` written over the file at `path` as some tag editors do, its time kept.
fn edit_at(path: &Path, bytes: &[u8]) {
    let m = std::fs::metadata(path).unwrap();
    assert_eq!(m.len(), bytes.len() as u64);
    put_at(path, bytes, mtime_of(&m));
}

/// A library with `a.mp4` titled `A`, tagged and in a set, `b.mp4` beside it, both hashed;
/// then `a.mp4` edited in place, its size and time kept. Its id and the set's.
fn edited(d: &Path) -> (Index, String, String) {
    put_at(&d.join("a.mp4"), b"aaaa", 1_000_000);
    put_at(&d.join("b.mp4"), b"bbbb", 1_000_000);
    let mut ix = Index::open(d);
    ix.rescan();
    hash_all(&mut ix);
    let a = ix.by_path("a.mp4").unwrap().id.clone();
    ix.set_info(&a, "A", &["tag".into()]).unwrap();
    let set = "00000000000000aa".to_owned();
    let mut s = Set {
        id: set.clone(),
        name: "Sunday".into(),
        items: vec![a.clone()],
        ..Default::default()
    };
    s.settle();
    ix.sets.insert(set.clone(), s);
    edit_at(&d.join("a.mp4"), b"AAAA");
    ix.rescan();
    assert_eq!(ix.by_path("a.mp4").unwrap().id, a, "not seen by a look");
    (ix, a, set)
}

/// A file edited in place, its size and time kept, keeps its item: id, title, tags and
/// sets, with the new SHA-256; also when the index was closed and read again before the
/// check. (It got a new id, and the title, tags and sets went with the old one.)
#[test]
fn a_file_edited_in_place_keeps_its_item() {
    let d = dir("right-edited");
    let (ix, a, set) = edited(&d);
    ix.save().unwrap();
    drop(ix);
    let mut ix = Index::open(&d);
    assert!(ix.get(&a).unwrap().sha_here);
    let (_, at, _) = ix.changes(0);
    let r = ix.put_right(&read_for_check(&ix));
    assert_eq!(
        (r.edited, r.put_right, r.new_ids, r.kept_aside, r.skipped),
        (1, 0, 0, 0, 0)
    );
    assert_eq!(r.given, std::slice::from_ref(&a));
    let e = ix.by_path("a.mp4").unwrap();
    assert_eq!((e.id.as_str(), e.title.as_str()), (a.as_str(), "A"));
    assert_eq!(e.tags, ["tag"]);
    assert_eq!(e.sha256, Some(sha256_of(&d.join("a.mp4"), 0).unwrap()));
    assert!(e.sha_here && !e.unsettled);
    assert_eq!(ix.sets[&set].items, std::slice::from_ref(&a));
    assert!(ix.gone.is_empty());
    let told = ix.changes(at).0;
    assert!(told.iter().all(|c| c.kind == "changed" && c.id == a));
    assert_eq!(told.len(), 1);
    assert!(read_for_check(&ix).is_empty());
}

/// The same with an item whose SHA-256 is not known to be of the file at its place (one
/// from before that was kept): a new id, until a check has found the two alike once.
#[test]
fn a_file_edited_in_place_is_another_when_its_item_was_never_checked() {
    let d = dir("right-edited-unknown");
    let (mut ix, a, _) = edited(&d);
    ix.items.get_mut(&a).unwrap().sha_here = false;
    let r = ix.put_right(&read_for_check(&ix));
    assert_eq!((r.edited, r.new_ids, r.kept_aside), (0, 1, 1));
    let e = ix.by_path("a.mp4").unwrap();
    assert!(e.id != a && e.title.is_empty());

    // A check that finds item and file alike says so from then on.
    let b = ix.by_path("b.mp4").unwrap().id.clone();
    ix.items.get_mut(&b).unwrap().sha_here = false;
    let all = ix.to_check();
    let x = all.iter().find(|x| x.id == b).unwrap();
    assert!(ix.sha_found_here(x));
    assert!(!ix.sha_found_here(x), "nothing new");
    edit_at(&d.join("b.mp4"), b"BBBB");
    let r = ix.put_right(&read_for_check(&ix));
    assert_eq!((r.edited, r.new_ids), (1, 0));
    assert_eq!(ix.by_path("b.mp4").unwrap().id, b);
}

/// A file with other bytes than its item's is not taken for edited when something else may
/// explain them: its item's bytes are at another place, or another file was put over it.
#[test]
fn a_file_put_over_another_is_not_taken_for_edited() {
    // Its old bytes in a new file, read or not yet.
    for read in [true, false] {
        let d = dir("right-edited-moved");
        let (mut ix, a, _) = edited(&d);
        put_at(&d.join("moved.mp4"), b"aaaa", 2_000_000);
        ix.rescan();
        if read {
            hash_all(&mut ix);
        }
        let r = ix.put_right(&read_for_check(&ix));
        assert_eq!((r.edited, r.new_ids), (0, 1), "read: {read}");
        assert_ne!(ix.by_path("a.mp4").unwrap().id, a);
    }
    // Another file of its size and time renamed over it, that one's item let go of since.
    let d = dir("right-edited-over");
    let (mut ix, a, _) = edited(&d);
    std::fs::rename(d.join("b.mp4"), d.join("a.mp4")).unwrap();
    ix.rescan();
    assert!(!ix.get(&a).unwrap().sha_here);
    ix.gone.clear();
    let r = ix.put_right(&read_for_check(&ix));
    assert_eq!((r.edited, r.new_ids), (0, 1));
    let e = ix.by_path("a.mp4").unwrap();
    assert!(e.id != a && e.title.is_empty());
}

/// An item told by size and time (moved, or its file back) has a SHA-256 that was not read
/// from the file there, until it is; one the library moves itself keeps what it knew.
#[test]
fn a_sha_is_of_the_file_at_its_place_until_that_is_guessed() {
    let d = dir("sha-here");
    let (mut ix, ids) = eight_alike(&d, "Loops");
    let here = |ix: &Index, id: &str| ix.get(id).unwrap().sha_here;
    assert!(ids.iter().all(|id| here(&ix, id)));
    ix.move_to(&ids[0], "Else", None).unwrap();
    assert!(here(&ix, &ids[0]));
    std::fs::rename(d.join("Loops"), d.join("Sunday")).unwrap();
    ix.rescan();
    assert!(ids[1..].iter().all(|id| !here(&ix, id)));
    hash_all(&mut ix);
    assert!(ids[1..].iter().all(|id| here(&ix, id)));
    // Gone and back at its place.
    let out = dir("sha-here-out");
    std::fs::rename(d.join("Sunday/1.mp4"), out.join("1.mp4")).unwrap();
    ix.rescan();
    assert!(ix.get(&ids[1]).is_none());
    std::fs::rename(out.join("1.mp4"), d.join("Sunday/1.mp4")).unwrap();
    ix.rescan();
    assert!(!here(&ix, &ids[1]));
}

/// A file changed after it was read for the check is passed over; the others are put
/// right.
#[test]
fn a_file_changed_during_the_check_is_passed_over() {
    let d = dir("right-changed");
    let (mut ix, ids) = swapped(&d);
    let wrong = read_for_check(&ix);
    // (Not seen by a look yet.)
    put_at(&d.join("Loops/3.mp4"), b"newer bytes", 3_000_000);
    let carried = ix.by_path("Loops/3.mp4").unwrap().id.clone();
    let r = ix.put_right(&wrong);
    assert_eq!(r.skipped, 1);
    assert_eq!(ix.by_path("Loops/3.mp4").unwrap().id, carried);
    // Clip 2's id is still at the file passed over: clip 2's file has a new one.
    assert_eq!(carried, ids[2]);
    assert_eq!((r.put_right, r.new_ids, r.kept_aside), (6, 1, 1));
    for n in [0, 1, 4, 5, 6, 7] {
        is_clip(&ix, &ids[n], n);
    }
}

/// A NAS share indexed in place: its files get ids (`@NAME/…`), read-only; a share
/// down a moment keeps its items; removed, they leave.
#[test]
fn a_folder_is_indexed_in_place() {
    let d = dir("roots");
    let nas = dir("roots-nas");
    std::fs::create_dir_all(nas.join("Videos")).unwrap();
    std::fs::write(nas.join("Videos/Christmas.mp4"), b"xmas").unwrap();
    let mut ix = Index::open(&d);
    assert!(ix.add_root("bad name", &nas).is_err());
    assert!(ix.add_root("NAS", Path::new("relative")).is_err());
    ix.add_root("NAS", &nas).unwrap();
    ix.rescan();
    let e = ix.by_path("@NAS/Videos/Christmas.mp4").unwrap().clone();
    assert_eq!(ix.full(&e.path).unwrap(), nas.join("Videos/Christmas.mp4"));
    let err = ix.delete(&e.id, "x").unwrap_err();
    assert!(err.contains("indexed folder"), "{err}");
    assert!(nas.join("Videos/Christmas.mp4").exists());
    ix.save().unwrap();
    assert_eq!(Index::open(&d).roots().len(), 1);
    // Down a moment: kept.
    std::fs::rename(&nas, nas.with_extension("away")).unwrap();
    ix.rescan();
    assert!(ix.get(&e.id).is_some());
    std::fs::rename(nas.with_extension("away"), &nas).unwrap();
    ix.remove_root("NAS").unwrap();
    assert!(ix.get(&e.id).is_none());
    let _ = std::fs::remove_dir_all(&nas);
}

/// An index written by the release before the journal (one file, roots as paths, no
/// kinds or revisions) is read as it is: its ids, trash, marks and folders kept.
#[test]
fn an_index_from_before_the_journal_keeps_its_ids() {
    let d = dir("old-format");
    let nas = dir("old-format-nas");
    std::fs::write(d.join("Welcome.mp4"), b"welcome").unwrap();
    std::fs::create_dir_all(d.join(META_DIR)).unwrap();
    let old = json!({
        "seq": 7, "trash_days": 14,
        "roots": {"NAS": nas.to_string_lossy()},
        "items": [{"id": "00112233aabbccdd", "path": "Welcome.mp4", "size": 7,
            "mtime": mtime_of(&std::fs::metadata(d.join("Welcome.mp4")).unwrap()),
            "sha256": null, "added": 1, "title": "Hello", "tags": ["a"]}],
        "trash": [{"entry": {"id": "99887766aabbccdd", "path": "Old.mp4", "size": 3,
            "mtime": 1, "sha256": null, "added": 1, "title": "", "tags": []},
            "at": 5, "by": "x"}],
        "marks": {"show-app": ["00112233aabbccdd"]},
    });
    std::fs::write(d.join(META_DIR).join("index.json"), old.to_string()).unwrap();
    // (And its JSON-lines journal: a tag added after the snapshot.)
    let mut later = old["items"][0].clone();
    later["tags"] = json!(["a", "b"]);
    std::fs::write(
        d.join(META_DIR).join(OLD_JOURNAL_FILE),
        format!("{}\n", json!({ "item": later })),
    )
    .unwrap();
    let mut ix = Index::open(&d);
    assert_eq!(ix.by_path("Welcome.mp4").unwrap().tags, ["a", "b"]);
    ix.rescan();
    let e = ix.by_path("Welcome.mp4").unwrap();
    assert_eq!(e.id, "00112233aabbccdd");
    assert_eq!(e.title, "Hello");
    assert_eq!(e.kind, "video");
    assert_eq!(ix.trash().len(), 1);
    assert_eq!(ix.holders("00112233aabbccdd"), ["show-app"]);
    assert_eq!(ix.roots()["NAS"].path, nas.to_path_buf());
    assert_eq!(ix.trash_days(), 14);
    // Written in the new form at the first write: the JSON kept beside, its journal
    // gone.
    ix.save().unwrap();
    let meta = d.join(META_DIR);
    assert!(meta.join(INDEX_FILE).is_file());
    assert!(!meta.join(OLD_INDEX_FILE).exists() && meta.join("index.json.old").is_file());
    assert!(!meta.join(OLD_JOURNAL_FILE).exists());
    let again = Index::open(&d);
    assert_eq!(again.by_path("Welcome.mp4").unwrap().id, "00112233aabbccdd");
    assert_eq!(again.by_path("Welcome.mp4").unwrap().tags, ["a", "b"]);
    assert_eq!(again.holders("00112233aabbccdd"), ["show-app"]);
    let _ = std::fs::remove_dir_all(&nas);
}

/// An indexed folder with its write switch on: its items move, go to the trash and
/// come back there, and move into the library's own folder; off again: refused. Its
/// `all_files` switch takes in every file at once.
#[test]
fn a_shares_switches_open_it_to_the_library() {
    let d = dir("share-write");
    let nas = dir("share-write-nas");
    std::fs::create_dir_all(nas.join("Videos")).unwrap();
    std::fs::write(nas.join("Videos/Easter.mp4"), b"easter").unwrap();
    std::fs::write(nas.join("Videos/notes.txt"), b"notes").unwrap();
    let mut ix = Index::open(&d);
    ix.add_root("NAS", &nas).unwrap();
    ix.rescan();
    let id = ix.by_path("@NAS/Videos/Easter.mp4").unwrap().id.clone();
    assert!(ix.by_path("@NAS/Videos/notes.txt").is_none());
    assert!(ix.folder_place("@NAS/Old").is_err());
    assert!(ix.set_share("Nope", Some(true), None).is_err());
    assert!(!ix.set_share("NAS", Some(true), None).unwrap());

    let e = ix.move_to(&id, "@NAS/Old", None).unwrap();
    assert_eq!(e.path, "@NAS/Old/Easter.mp4");
    assert!(nas.join("Old/Easter.mp4").exists());
    ix.delete(&id, "x").unwrap();
    assert!(!nas.join("Old/Easter.mp4").exists());
    let e = ix.restore(&id).unwrap();
    assert_eq!(e.path, "@NAS/Old/Easter.mp4");
    assert!(nas.join("Old/Easter.mp4").exists());
    let e = ix.move_to(&id, "Moved", None).unwrap();
    assert_eq!(e.path, "Moved/Easter.mp4");
    assert!(d.join("Moved/Easter.mp4").exists());
    let e = ix.move_to(&id, "@NAS", None).unwrap();
    assert_eq!(e.path, "@NAS/Easter.mp4");

    // Deleted while writing is on, then turned off: put back there only once it's on
    // again (not into the library's own folder behind the person's back).
    ix.delete(&id, "x").unwrap();
    ix.set_share("NAS", Some(false), None).unwrap();
    let err = ix.restore(&id).unwrap_err();
    assert!(err.contains("write switch"), "{err}");
    assert_eq!(ix.trash().len(), 1);
    ix.set_share("NAS", Some(true), None).unwrap();
    assert_eq!(ix.restore(&id).unwrap().path, "@NAS/Easter.mp4");

    assert!(ix.set_share("NAS", None, Some(true)).unwrap());
    ix.rescan();
    assert!(ix.by_path("@NAS/Videos/notes.txt").is_some());
    ix.save().unwrap();
    let again = Index::open(&d);
    assert!(again.roots()["NAS"].write && again.roots()["NAS"].all_files);

    ix.set_share("NAS", Some(false), None).unwrap();
    let err = ix.move_to(&id, "", None).unwrap_err();
    assert!(err.contains("write switch"), "{err}");
    assert!(ix.delete(&id, "x").is_err());
    let _ = std::fs::remove_dir_all(&nas);
}

/// A folder that fails to list for a moment (in the library, or in an indexed folder
/// still there itself) keeps its items and their ids; one gone for good still loses
/// them. (Unreadable by its permissions: as root, every folder reads, and nothing is
/// shown.)
#[cfg(unix)]
#[test]
fn a_folder_that_fails_to_list_keeps_its_items() {
    use std::os::unix::fs::PermissionsExt;
    let d = dir("unlisted");
    let nas = dir("unlisted-nas");
    std::fs::create_dir_all(d.join("Sunday")).unwrap();
    std::fs::write(d.join("Sunday/Welcome.mp4"), b"video").unwrap();
    std::fs::create_dir_all(nas.join("Videos")).unwrap();
    std::fs::write(nas.join("Videos/Christmas.mp4"), b"xmas").unwrap();
    let mut ix = Index::open(&d);
    ix.add_root("NAS", &nas).unwrap();
    ix.rescan();
    let ids: Vec<String> = ["Sunday/Welcome.mp4", "@NAS/Videos/Christmas.mp4"]
        .iter()
        .map(|p| ix.by_path(p).unwrap().id.clone())
        .collect();
    let seq = ix.seq();
    let lock = |p: &Path, mode| {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap()
    };
    lock(&d.join("Sunday"), 0o000);
    lock(&nas.join("Videos"), 0o000);
    let changed = ix.rescan();
    lock(&d.join("Sunday"), 0o755);
    lock(&nas.join("Videos"), 0o755);
    assert!(!changed);
    for id in &ids {
        assert!(ix.get(id).is_some(), "{id} removed");
    }
    assert_eq!(ix.seq(), seq, "a change was told");
    // Listed again: the same items. Gone for good: removed.
    assert!(!ix.rescan());
    std::fs::remove_dir_all(d.join("Sunday")).unwrap();
    assert!(ix.rescan());
    assert!(ix.get(&ids[0]).is_none());
    assert!(ix.get(&ids[1]).is_some());
    let _ = std::fs::remove_dir_all(&nas);
}

#[test]
fn marks_protect_and_the_trash_restores() {
    let d = dir("trash");
    std::fs::write(d.join("b.mp3"), b"bbbb").unwrap();
    let mut ix = Index::open(&d);
    ix.rescan();
    let id = ix.by_path("b.mp3").unwrap().id.clone();
    ix.mark("mylibrary", "set", std::slice::from_ref(&id))
        .unwrap();
    // Only ids of items here are kept (any id, without end).
    assert_eq!(
        ix.mark("mylibrary", "add", &["made-up".into(), id.clone()])
            .unwrap(),
        1
    );
    assert!(ix.mark("", "add", std::slice::from_ref(&id)).is_err());
    let e = ix.delete(&id, "Presenter").unwrap_err();
    assert!(e.contains("mylibrary"), "{e}");
    // Overriding needs the name (or id) typed back; the holders see it.
    assert!(ix.delete_in_use(&id, "Presenter", "wrong").is_err());
    let held = ix.delete_in_use(&id, "Presenter", "b.mp3").unwrap();
    assert_eq!(held, ["mylibrary"]);
    assert_eq!(ix.changes(0).0.last().unwrap().kind, "removed_in_use");
    ix.restore(&id).unwrap();
    ix.mark("mylibrary", "set", &[]).unwrap();
    ix.delete(&id, "Presenter").unwrap();
    assert!(!d.join("b.mp3").exists() && ix.get(&id).is_none());
    assert_eq!(ix.trash()[0].by, "Presenter");
    let back = ix.restore(&id).unwrap();
    assert_eq!(
        (back.id.as_str(), back.path.as_str()),
        (id.as_str(), "b.mp3")
    );
    assert!(d.join("b.mp3").exists());
    // The trash's length: adjustable, 1–365 days, kept.
    assert_eq!(ix.trash_days(), TRASH_DAYS);
    assert!(ix.set_trash_days(0).is_err() && ix.set_trash_days(400).is_err());
    ix.set_trash_days(7).unwrap();
    ix.save().unwrap();
    assert_eq!(Index::open(&d).trash_days(), 7);
    // The preview copies' settings: the defaults, changed in part and kept; refused
    // out of bounds.
    assert_eq!(ix.previews(), crate::proxy::Previews::default());
    assert!(ix.set_previews(&json!({"height": 4000})).is_err());
    ix.set_previews(&json!({"height": 720, "kbps": 2500}))
        .unwrap();
    ix.save().unwrap();
    let p = Index::open(&d).previews();
    assert_eq!((p.on, p.height, p.kbps), (true, 720, 2500));
    // The library's folder out of reach (a drive not mounted yet): its items kept.
    let away = d.with_extension("away");
    std::fs::rename(&d, &away).unwrap();
    assert!(!ix.rescan());
    assert!(ix.get(&id).is_some());
    std::fs::rename(&away, &d).unwrap();
    let sha = sha256_of(&d.join("b.mp3"), 0).unwrap();
    assert_eq!(sha.len(), 64);
}

/// A title and tags kept in the index (and in its file); a move keeps the id, is
/// refused while held unless the name is typed back, and stays inside the library.
#[test]
fn titles_tags_and_moves_keep_the_id() {
    let d = dir("move");
    std::fs::create_dir_all(d.join("Sunday")).unwrap();
    std::fs::write(d.join("Sunday/Welcome.mp4"), b"video").unwrap();
    std::fs::write(d.join("Welcome.mp4"), b"other").unwrap();
    let mut ix = Index::open(&d);
    ix.rescan();
    let id = ix.by_path("Sunday/Welcome.mp4").unwrap().id.clone();
    let e = ix
        .set_info(&id, " Welcome! ", &["intro".into(), " ".into()])
        .unwrap();
    assert_eq!(
        (e.title.as_str(), e.tags.clone()),
        ("Welcome!", vec!["intro".to_owned()])
    );
    assert!(ix.set_info("nope", "x", &[]).is_err());
    ix.save().unwrap();
    assert_eq!(Index::open(&d).get(&id).unwrap().tags, ["intro"]);
    ix.mark("show", "set", std::slice::from_ref(&id)).unwrap();
    assert!(ix.move_to(&id, "", None).unwrap_err().contains("show"));
    assert!(ix.move_to(&id, "", Some("wrong")).is_err());
    for bad in ["../x", "@NAS", "a/../../b"] {
        assert!(ix.move_to(&id, bad, Some("Welcome.mp4")).is_err(), "{bad}");
    }
    // Beside one of the same name: numbered; the id, title and tags kept.
    let e = ix.move_to(&id, "", Some("Welcome.mp4")).unwrap();
    assert_eq!(
        (e.id.as_str(), e.path.as_str()),
        (id.as_str(), "Welcome (2).mp4")
    );
    assert_eq!(e.title, "Welcome!");
    assert!(d.join("Welcome (2).mp4").is_file() && !d.join("Sunday/Welcome.mp4").exists());
    ix.mark("show", "set", &[]).unwrap();
    let e = ix.move_to(&id, "Archive/2026", None).unwrap();
    assert_eq!(e.path, "Archive/2026/Welcome (2).mp4");
    // The folder looked at again: the same item, not a new one.
    assert!(!ix.rescan());
    assert_eq!(ix.by_path("Archive/2026/Welcome (2).mp4").unwrap().id, id);
}

/// `by_path` and `by_sha` answer as a look through every item would, through hashes,
/// copies, moves, rewrites, deletes and restores (kept in lookups
/// instead of a scan).
#[test]
fn lookups_follow_every_change() {
    let d = dir("lookups");
    std::fs::write(d.join("a.mp4"), b"aaaa").unwrap();
    std::fs::write(d.join("b.mp4"), b"bbbb").unwrap();
    let mut ix = Index::open(&d);
    ix.rescan();
    let check = |ix: &Index| {
        for e in ix.items() {
            let first = ix.items().find(|x| x.path == e.path).map(|x| &x.id);
            assert_eq!(ix.by_path(&e.path).map(|x| &x.id), first, "{}", e.path);
            if let Some(sha) = &e.sha256 {
                let first = ix
                    .items()
                    .find(|x| x.sha256.as_deref() == Some(sha))
                    .map(|x| &x.id);
                assert_eq!(ix.by_sha(sha).map(|x| &x.id), first);
            }
        }
    };
    let a = ix.by_path("a.mp4").unwrap().clone();
    let b = ix.by_path("b.mp4").unwrap().id.clone();
    let sha = sha256_of(&d.join("a.mp4"), 0).unwrap();
    ix.set_sha(&a.id, (a.size, a.mtime), sha.clone());
    assert_eq!(ix.by_sha(&sha).unwrap().id, a.id);
    // A copy: its own item, the same SHA-256.
    std::fs::write(d.join("c.mp4"), b"aaaa").unwrap();
    let c = ix.add("c.mp4", sha.clone(), None).unwrap().id;
    assert_eq!(ix.by_sha(&sha).unwrap().id, a.id.clone().min(c.clone()));
    check(&ix);
    // Moved in the folder: found at its new place only, its SHA-256 kept.
    std::fs::create_dir_all(d.join("Sunday")).unwrap();
    std::fs::rename(d.join("a.mp4"), d.join("Sunday/a.mp4")).unwrap();
    assert!(ix.rescan());
    assert!(ix.by_path("a.mp4").is_none());
    assert_eq!(ix.by_path("Sunday/a.mp4").unwrap().id, a.id);
    check(&ix);
    // The copy rewritten: its SHA-256 dropped.
    std::fs::write(d.join("c.mp4"), b"cccccc").unwrap();
    assert!(ix.rescan());
    assert_eq!(ix.by_sha(&sha).unwrap().id, a.id);
    check(&ix);
    // Moved by the library; deleted and restored.
    ix.move_to(&b, "Archive", None).unwrap();
    assert!(ix.by_path("b.mp4").is_none());
    assert_eq!(ix.by_path("Archive/b.mp4").unwrap().id, b);
    ix.delete(&a.id, "Presenter").unwrap();
    assert!(ix.by_sha(&sha).is_none() && ix.by_path("Sunday/a.mp4").is_none());
    ix.restore(&a.id).unwrap();
    assert_eq!(ix.by_sha(&sha).unwrap().id, a.id);
    check(&ix);
    // Saved and opened again: the same.
    ix.save().unwrap();
    let ix2 = Index::open(&d);
    assert_eq!(ix2.by_path("Sunday/a.mp4").unwrap().id, a.id);
    check(&ix2);
}

/// A set's layout holds each of its entries, folders and media items once, whatever it
/// was given: unknown ids and second places dropped, a gone folder's list and a loop of
/// folders brought to the top, parents taken from the lists; the media items in each
/// list follow `items`, and `items` is the layout's walk.
#[test]
fn a_sets_layout_holds_each_of_its_ids_once() {
    let id = |n: u32| format!("{n:016x}");
    let ids = |ns: &[u32]| ns.iter().map(|n| id(*n)).collect::<Vec<_>>();
    // Media items alone: the layout is the items.
    let mut s = Set {
        id: id(1),
        items: ids(&[10, 11, 12, 10]),
        ..Default::default()
    };
    s.settle();
    assert_eq!(s.items, ids(&[10, 11, 12]));
    assert_eq!(s.layout, BTreeMap::from([(String::new(), s.items.clone())]));

    for e in [20, 21] {
        s.entries.insert(
            id(e),
            SetEntry {
                id: id(e),
                kind: "show".into(),
                name: "x".into(),
                ..Default::default()
            },
        );
    }
    for f in [30, 31, 32] {
        s.folders.insert(
            id(f),
            SetFolder {
                id: id(f),
                name: "f".into(),
                parent: Some(id(32)),
                ..Default::default()
            },
        );
    }
    s.layout = BTreeMap::from([
        (String::new(), ids(&[20, 30, 99, 10])),
        (id(30), ids(&[11, 20])),
        // (A folder no longer there.)
        (id(40), ids(&[21, 12])),
        // (A loop: each in the other.)
        (id(31), ids(&[32])),
        (id(32), ids(&[31])),
    ]);
    s.settle();
    assert_eq!(s.layout[""], ids(&[20, 30, 10, 21, 12, 31]));
    assert_eq!(s.layout[&id(30)], ids(&[11]));
    assert_eq!(s.layout[&id(31)], ids(&[32]));
    assert!(s.layout[&id(32)].is_empty());
    assert!(!s.layout.contains_key(&id(40)));
    assert_eq!(s.folders[&id(30)].parent, None);
    assert_eq!(s.folders[&id(31)].parent, None);
    assert_eq!(s.folders[&id(32)].parent, Some(id(31)));
    assert_eq!(s.items, ids(&[11, 10, 12]));
    let all: Vec<&String> = s.layout.values().flatten().collect();
    let once: BTreeSet<&String> = all.iter().copied().collect();
    assert_eq!(all.len(), once.len());
    assert_eq!(all.len(), 2 + 3 + 3);

    // A new order of the items: the media items reorder in their places.
    s.items = ids(&[12, 10, 11]);
    s.settle();
    assert_eq!(s.layout[""], ids(&[20, 30, 12, 21, 10, 31]));
    assert_eq!(s.items, ids(&[11, 12, 10]));
    // A new layout: the items follow it.
    s.layout
        .insert(String::new(), ids(&[10, 20, 30, 12, 21, 31]));
    s.items_follow_layout();
    s.settle();
    assert_eq!(s.items, ids(&[10, 11, 12]));
    assert_eq!(s.layout[""], ids(&[10, 20, 30, 12, 21, 31]));
    // An item gone from `items` leaves the layout; one new goes to the top's end.
    s.items = ids(&[10, 11, 13]);
    s.settle();
    assert_eq!(s.layout[""], ids(&[10, 20, 30, 21, 31, 13]));
    assert_eq!(s.items, ids(&[10, 11, 13]));
    // A folder deep in levels: its depth and branch.
    assert_eq!((s.folder_depth(""), s.folder_depth(&id(32))), (0, 2));
    assert_eq!(s.folder_branch(&id(31)), vec![(id(31), 1), (id(32), 2)]);
    assert_eq!(s.list_of(&id(32)), Some(id(31).as_str()));

    // As kept and read back: the same.
    assert_eq!(Set::from_json(&s.to_json()).as_ref(), Some(&s));
    // A set kept before entries and folders: its items its whole layout.
    let old = json!({"id": id(2), "name": "Old", "parent": null, "holder": null,
            "items": ids(&[11, 10]), "children": [], "rights": null, "rev": 3});
    let o = Set::from_json(&old).unwrap();
    assert_eq!(o.layout, BTreeMap::from([(String::new(), ids(&[11, 10]))]));
    assert!(o.entries.is_empty() && o.folders.is_empty() && o.layout_by.is_none());
    let mut back = o.to_json();
    assert_eq!(back["layout"], json!({"": ids(&[11, 10])}));
    for k in [
        "entries",
        "folders",
        "layout",
        "layout_at",
        "placed",
        "ordered",
    ] {
        back.as_object_mut().unwrap().remove(k);
    }
    assert_eq!(back, old);
}

/// A set kept without its things' times (as before they were kept) takes its layout's
/// for all of them; one stamped keeps its own through being kept and read back, and
/// loses those of what is gone; [`Set::stamp_since`] stamps what moved and the lists
/// whose order changed, nothing else.
#[test]
fn a_set_kept_without_times_takes_its_layouts() {
    let id = |n: u32| format!("{n:016x}");
    let ids = |ns: &[u32]| ns.iter().map(|n| id(*n)).collect::<Vec<_>>();
    let old = json!({"id": id(1), "name": "Old", "items": ids(&[10, 11]),
            "entries": [{"id": id(20), "kind": "show", "name": "x"}],
            "folders": [{"id": id(30), "name": "f"}],
            "layout": {"": ids(&[30, 10]), id(30): ids(&[20, 11])},
            "layout_at": 1234, "rev": 2});
    let mut s = Set::from_json(&old).unwrap();
    assert_eq!(s.placed.len(), 4);
    assert!(s.placed.values().all(|t| *t == 1234));
    assert_eq!(
        s.ordered,
        BTreeMap::from([(String::new(), 1234), (id(30), 1234)])
    );
    assert_eq!(s.folders[&id(30)].changed, 1234);
    assert_eq!(s.folder_changed_at(&id(30)), 1234);
    assert_eq!((s.placed_at(&id(99)), s.ordered_at(&id(99))), (1234, 1234));

    // Stamped one at a time: the layout's time the newest.
    s.set_placed(&id(20), 2000);
    s.set_ordered(&id(30), 1500);
    s.set_folder_changed(&id(30), 1800);
    assert_eq!(s.layout_at, 2000);
    assert!(s.time_now() > 2000);
    let back = Set::from_json(&s.to_json()).unwrap();
    assert_eq!(back, s);

    // What moved, and the lists whose order changed.
    let was = s.layout.clone();
    s.layout.insert(String::new(), ids(&[11, 30, 10]));
    s.layout.insert(id(30), ids(&[20]));
    s.items_follow_layout();
    s.settle();
    let st = s.stamp_since(&was, 3000);
    assert_eq!(st.moved, [id(11)]);
    assert!(st.ordered.is_empty(), "{:?}", st.ordered);
    assert!(st.any);
    assert_eq!((s.placed_at(&id(11)), s.placed_at(&id(10))), (3000, 1234));
    let was = s.layout.clone();
    s.layout.insert(String::new(), ids(&[30, 11, 10]));
    s.items_follow_layout();
    s.settle();
    let st = s.stamp_since(&was, 4000);
    assert!(st.moved.is_empty());
    assert_eq!(st.ordered, [String::new()]);
    assert_eq!((s.ordered_at(""), s.ordered_at(&id(30))), (4000, 1500));
    assert_eq!(s.layout_at, 4000);
    let same = s.layout.clone();
    let st = s.stamp_since(&same, 5000);
    assert!(!st.any && s.layout_at == 4000);

    // What is gone: its times with it.
    s.entries.clear();
    s.folders.clear();
    s.settle();
    assert_eq!(s.placed.keys().collect::<Vec<_>>(), [&id(10), &id(11)]);
    assert_eq!(s.ordered.keys().collect::<Vec<_>>(), [&String::new()]);
}

/// An item of a copy expected back comes back only at its own place: a file of its size
/// and time elsewhere is a new item; at its place it is that item again, also after the
/// index was saved and opened between.
#[test]
fn an_item_expected_back_comes_back_only_at_its_place() {
    let d = dir("expect-back");
    let id = "00112233445566aa";
    let copy = json!({"items": [{"id": id, "path": "old/a.mp4", "size": 4,
        "mtime": 1_000_000, "title": "A", "tags": ["x"]}]});
    let mut ix = Index::open(&d);
    let r = ix.expect_back(
        &copy,
        &[("old/a.mp4".into(), "a.mp4".into())],
        idn_common::epoch::secs(),
    );
    assert_eq!(r.times, vec![("a.mp4".to_owned(), 1_000_000, 4)]);
    let put = |name: &str| {
        std::fs::write(d.join(name), b"aaaa").unwrap();
        std::fs::File::options()
            .write(true)
            .open(d.join(name))
            .unwrap()
            .set_modified(UNIX_EPOCH + std::time::Duration::from_secs(1_000_000))
            .unwrap();
    };
    put("b.mp4");
    assert!(ix.rescan());
    assert_ne!(ix.by_path("b.mp4").unwrap().id, id);
    ix.save().unwrap();
    let mut ix = Index::open(&d);
    put("a.mp4");
    assert!(ix.rescan());
    let e = ix.by_path("a.mp4").unwrap();
    assert_eq!(
        (e.id.as_str(), e.title.as_str(), e.tags.clone()),
        (id, "A", vec!["x".to_owned()])
    );
}

/// A deleted archived recording that a copy brings back: while its small files are still
/// coming, its sound in the bucket is not the trash's to delete.
#[test]
fn an_archived_recording_expected_back_holds_its_objects() {
    let d = dir("expect-objects");
    let id = "00112233445566aa";
    let v = json!({"id": id, "path": "Recordings/Sunday", "size": 4, "mtime": 1,
        "kind": crate::recording::KIND, "archived": {"at": 5, "key": "k/Sunday",
        "files": [{"file": "01 Vox.wav", "size": 4, "mtime": 1, "sha256": "ab".repeat(32)}]}});
    let entry = Entry::from_json(&v).unwrap();
    let a = entry.archived.clone().unwrap();
    let mut ix = Index::open(&d);
    ix.trash.insert(
        id.to_owned(),
        Trashed {
            entry,
            at: 0,
            by: "x".into(),
            merged: None,
        },
    );
    assert!(ix.may_delete_object(&a, id));
    let file = "Recordings/Sunday/session.json".to_owned();
    let r = ix.expect_back(
        &json!({"items": [v]}),
        &[(file.clone(), file)],
        idn_common::epoch::secs(),
    );
    assert_eq!(r.expected, 1);
    let deleted = ix.trash.keys().next().unwrap().clone();
    assert_ne!(deleted, id);
    assert!(!ix.may_delete_object(&a, &deleted));
}

/// An archived item of a copy that was deleted here stays in the trash, and is named.
#[test]
fn a_copys_archived_item_in_the_trash_here_is_named() {
    let d = dir("expect-trashed");
    let id = "00112233445566aa";
    let v = json!({"id": id, "path": "Sunday/a.mp4", "size": 4, "mtime": 1,
        "archived": {"at": 5, "key": "k/a.mp4"}});
    let copy = json!({"items": [v, {"id": "10112233445566aa", "path": "b.mp4", "size": 4,
        "mtime": 1, "archived": {"at": 5, "key": "k/b.mp4"}}]});
    let mut ix = Index::open(&d);
    ix.trash.insert(
        id.to_owned(),
        Trashed {
            entry: Entry::from_json(&v).unwrap(),
            at: 0,
            by: "x".into(),
            merged: None,
        },
    );
    let (n, left) = ix.put_right_recordings(&copy, &|_, _| None);
    assert_eq!((n, left.len()), (0, 1));
    assert!(left[0].starts_with("Sunday/a.mp4: "), "{left:?}");
    assert_eq!(ix.expect_back(&copy, &[], 1).archived, 1);
    assert!(ix.trash.contains_key(id) && ix.get(id).is_none());
}

/// Items expected back from a copy are not counted in [`GONE_KEPT_MAX`] nor let go of
/// with the oldest kept aside.
#[test]
fn items_expected_back_are_kept_beside_the_most_kept_aside() {
    let d = dir("gone-max");
    let mut ix = Index::open(&d);
    let now = idn_common::epoch::secs();
    let e = |n: usize| Entry::new(format!("{n:016x}"), format!("f{n}.mp4"), 1, 1);
    ix.gone.push_back((e(0), now, true));
    for n in 1..=GONE_KEPT_MAX + 5 {
        ix.gone.push_back((e(n), now, false));
    }
    ix.rescan();
    assert_eq!(ix.gone.len(), GONE_KEPT_MAX + 1);
    assert!(ix.gone[0].2, "the one expected back kept");
    assert_eq!(ix.gone[1].0.id, format!("{:016x}", 6));
}

/// A free name keeps a file's ending; a name that only begins with a dot is all stem.
#[test]
fn a_free_name_beside_a_file_that_is_there() {
    let d = dir("free-name");
    for (name, next) in [
        ("a.wav", "a (2).wav"),
        (".notes", ".notes (2)"),
        ("plain", "plain (2)"),
    ] {
        assert_eq!(free_place(&d, name), d.join(name));
        std::fs::write(d.join(name), b"x").unwrap();
        assert_eq!(free_place(&d, name), d.join(next));
    }
}

/// A look given up as the library closes says nothing: half of one would have every item not
/// reached yet gone.
#[test]
fn a_look_given_up_says_nothing() {
    use std::sync::{Arc, atomic::AtomicBool};
    let d = dir("look-stop");
    std::fs::write(d.join("a.mp4"), b"some bytes").unwrap();
    assert!(
        look_until(
            &d,
            &BTreeMap::new(),
            &BTreeSet::new(),
            &Arc::new(AtomicBool::new(true))
        )
        .is_none()
    );
    let l = look_until(
        &d,
        &BTreeMap::new(),
        &BTreeSet::new(),
        &Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    assert_eq!(l.found.len(), 1);
}

/// The trash emptied of what is past its days: a file deleted since stays, one deleted before
/// goes with its folder there.
#[test]
fn only_what_is_past_its_days_leaves_the_trash() {
    let d = dir("purge");
    std::fs::write(d.join("old.mp4"), b"oooo").unwrap();
    std::fs::write(d.join("young.mp4"), b"yyyyy").unwrap();
    let mut ix = Index::open(&d);
    ix.rescan();
    let id = |ix: &Index, path: &str| ix.by_path(path).unwrap().id.clone();
    let (old, young) = (id(&ix, "old.mp4"), id(&ix, "young.mp4"));
    ix.set_trash_days(3).unwrap();
    ix.delete(&old, "me").unwrap();
    ix.delete(&young, "me").unwrap();
    let now = idn_common::epoch::secs();
    ix.trash.get_mut(&old).unwrap().at = now - 3 * 86_400 - 60;
    ix.trash.get_mut(&young).unwrap().at = now - 3 * 86_400 + 3600;
    let at = |ix: &Index, id: &str, path: &str| ix.trashed_at(path, id);
    ix.purge_trash();
    assert_eq!(ix.trash().len(), 1);
    assert!(!at(&ix, &old, "old.mp4").exists());
    let kept = at(&ix, &young, "young.mp4").join("young.mp4");
    assert_eq!(std::fs::read(kept).unwrap(), b"yyyyy");
    assert_eq!(ix.restore(&young).unwrap().path, "young.mp4");
}

/// The feed keeps the last 1000 changes: whoever is further behind is told that some were
/// missed.
#[test]
fn the_feed_keeps_the_last_changes() {
    let d = dir("feed");
    let mut ix = Index::open(&d);
    let id = "00000000000000a1";
    ix.put(Entry::new(id.into(), "a.mp4".into(), 1, 1));
    let from = ix.seq();
    for _ in 0..1001 {
        ix.note_changed(id);
    }
    let (all, next, missed) = ix.changes(from);
    assert_eq!((all.len(), next, missed), (1000, from + 1001, true));
    assert_eq!(all[0].seq, from + 2);
    let (rest, _, missed) = ix.changes(from + 1);
    assert_eq!((rest.len(), missed), (1000, false));
}

/// A folder that holds the library, or is in it, can't be indexed in place.
#[test]
fn a_folder_around_the_library_is_not_indexed() {
    let base = dir("around");
    let lib = base.join("library");
    std::fs::create_dir_all(lib.join("In")).unwrap();
    let mut ix = Index::open(&lib);
    for at in [&*base, lib.as_path(), &*lib.join("In")] {
        let why = ix.add_root("NAS", at).unwrap_err();
        assert!(why.contains("can't hold the library"), "{why}");
    }
    assert!(ix.roots().is_empty());
}

/// Marks and holders are bounded, and a request refused leaves no holder behind.
#[test]
fn marks_have_limits_and_a_refused_one_leaves_no_holder() {
    let d = dir("mark-limits");
    let mut ix = Index::open(&d);
    let ids: Vec<String> = (0..=MAX_MARKS).map(|n| format!("{n:016x}")).collect();
    for id in &ids {
        ix.put(Entry::new(id.clone(), format!("{id}.mp4"), 1, 1));
    }
    let one = &ids[..1];
    assert!(ix.mark("show", "set", &ids).is_err());
    assert!(ix.mark("show", "add", &ids).is_err());
    assert!(ix.mark("show", "other", one).is_err());
    assert!(
        ix.mark(&"x".repeat(MAX_HOLDER_NAME + 1), "add", one)
            .is_err()
    );
    assert!(ix.mark("", "add", one).is_err());
    assert!(ix.marks.is_empty());
    assert_eq!(ix.mark("show", "set", &ids[..MAX_MARKS]), Ok(MAX_MARKS));
    assert!(ix.mark("show", "add", &ids[MAX_MARKS..]).is_err());
    assert_eq!(ix.mark("show", "add", one), Ok(MAX_MARKS));

    for n in 1..MAX_HOLDERS {
        ix.mark(&format!("h{n}"), "add", one).unwrap();
    }
    assert!(ix.mark("one more", "add", one).is_err());
    assert_eq!(ix.mark("one more", "remove", one), Ok(0));
    assert_eq!(ix.marks.len(), MAX_HOLDERS);
    assert_eq!(ix.mark("h1", "remove", one), Ok(0));
    assert_eq!(ix.mark("one more", "add", one), Ok(1));
}

/// Item `id`, whose SHA-256 is known, given a copy under `key` of its file as it is now.
fn give_copy(ix: &mut Index, id: &str, key: &str) {
    let e = ix.items.get(id).unwrap().clone();
    let recording = e.kind == crate::recording::KIND;
    let files = if recording {
        let dir = ix.full(&e.path).unwrap();
        crate::archive::sound_files(&dir)
            .into_iter()
            .map(|(file, size)| {
                let m = std::fs::metadata(dir.join(&file)).unwrap();
                ArchivedFile {
                    file,
                    size,
                    mtime: mtime_of(&m),
                    sha256: "ab".repeat(32),
                }
            })
            .collect()
    } else {
        vec![ArchivedFile {
            file: String::new(),
            size: e.size,
            mtime: e.mtime,
            sha256: e.sha256.clone().unwrap(),
        }]
    };
    let disk = ix.disk_of_item(&e.path, recording);
    ix.put(Entry {
        copy: Some(Archived {
            at: 1,
            key: key.to_owned(),
            files,
            verified: "sha256".into(),
            disk,
            ..Default::default()
        }),
        ..e
    });
}

/// A library with the files `at` in it, each read, and the id of each.
fn with_files(name: &str, at: &[&str]) -> (idn_common::testing::TempDir, Index, Vec<String>) {
    let d = dir(name);
    for p in at {
        let f = d.join(p);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(&f, format!("the bytes of {p}")).unwrap();
    }
    let mut ix = Index::open(&d);
    ix.rescan();
    let ids: Vec<String> = at
        .iter()
        .map(|p| ix.by_path(p).unwrap().id.clone())
        .collect();
    for id in &ids {
        let e = ix.items.get(id).unwrap().clone();
        let sha = sha256_of(&ix.full(&e.path).unwrap(), 0).unwrap();
        ix.set_sha(id, (e.size, e.mtime), sha);
    }
    (d, ix, ids)
}

/// An item in both places is kept so in the index, one written before there were any is only
/// here or only in the bucket as it was, and the counts follow every change.
#[test]
fn a_copy_is_kept_and_counted() {
    let (d, mut ix, ids) = with_files("copy-kept", &["a.mp4", "Sunday/b.mp4"]);
    let (a, b) = (&ids[0], &ids[1]);
    let size = |ix: &Index, id: &str| ix.get(id).unwrap().size;
    assert_eq!((ix.totals.local.items, ix.totals.both.items), (2, 0));
    give_copy(&mut ix, a, "k/a.mp4");
    assert_eq!(ix.get(a).unwrap().cloud_state(), BOTH);
    assert_eq!((ix.totals.local.items, ix.totals.both.items), (1, 1));
    assert_eq!(ix.totals.checked, size(&ix, a));
    ix.save().unwrap();
    let again = Index::load(&d).unwrap();
    assert_eq!(again.get(a), ix.get(a));
    assert_eq!(again.totals, ix.totals);

    // Only in the bucket, then here again.
    let mut e = ix.take(b).unwrap();
    assert_eq!(ix.totals.local.items, 0);
    e.archived = Some(Archived {
        at: 1,
        key: "k/b.mp4".into(),
        ..Default::default()
    });
    ix.put(e);
    assert_eq!(ix.totals.cloud.bytes, size(&ix, b));
    ix.back_from_archive(b, 5);
    assert_eq!((ix.totals.local.items, ix.totals.cloud.items), (1, 0));

    // A record written before there were copies; one naming a file outside.
    let id = "0123456789abcdef";
    let old = json!({"id": id, "path": "x.mp4", "archived": {"at": 5, "key": "k/x.mp4"}});
    let old = Entry::from_json(&old).unwrap();
    assert_eq!(old.cloud_state(), CLOUD);
    assert_eq!(old.cloud_verified(), Some(BY_SIZE));
    let bad = json!({"id": id, "path": "x.mp4", "copy": {"key": "k/x.mp4",
        "files": [{"file": "../x", "size": 1, "sha256": "ab".repeat(32)}]}});
    assert_eq!(Entry::from_json(&bad).unwrap().cloud_state(), LOCAL);
}

/// An item in both places whose file gets other bytes, by a look at the folder or a new
/// SHA-256, is only here again in the same step, its copy a version of it that names the object
/// and the bytes it has; so is one taken from a copy of a library.
#[test]
fn a_changed_file_leaves_its_copy_as_a_version() {
    let (d, mut ix, ids) = with_files("copy-changed", &["a.mp4", "b.mp4", "c.mp4"]);
    ix.archive_place = Some(("nas".into(), "lib".into()));
    for (id, key) in ids.iter().zip(["k/a", "k/b", "k/c"]) {
        give_copy(&mut ix, id, key);
    }
    std::fs::write(d.join("a.mp4"), b"other bytes, more of them").unwrap();
    assert!(ix.rescan());
    assert_eq!(ix.get(&ids[0]).unwrap().cloud_state(), LOCAL);
    let kept = |ix: &Index, id: &str| -> Vec<(String, Option<ObjectPlace>)> {
        let all = ix.replaced(Some(id));
        all.iter()
            .map(|r| r.stored().unwrap())
            .map(|(a, place)| (a.key, place))
            .collect()
    };
    let place = Some(("nas".to_owned(), "lib".to_owned()));
    assert_eq!(kept(&ix, &ids[0]), [("k/a".to_owned(), place.clone())]);
    let r = ix.replaced(Some(&ids[0]))[0].to_json();
    assert_eq!((&r["in_store"], &r["size"]), (&json!(true), &json!(18)));
    assert!(ix.holds_object("k/a", ""));

    let mut e = ix.get(&ids[1]).unwrap().clone();
    e.sha256 = Some("cd".repeat(32));
    ix.put(e);
    assert_eq!(ix.get(&ids[1]).unwrap().cloud_state(), LOCAL);
    assert_eq!(kept(&ix, &ids[1]), [("k/b".to_owned(), place.clone())]);

    let mut e = ix.get(&ids[2]).unwrap().clone();
    e.copy.as_mut().unwrap().from_copy = true;
    ix.put(e);
    std::fs::write(d.join("c.mp4"), b"changed as well").unwrap();
    assert!(ix.rescan());
    assert_eq!(ix.get(&ids[2]).unwrap().cloud_state(), LOCAL);
    assert_eq!(kept(&ix, &ids[2]), [("k/c".to_owned(), place.clone())]);
    assert!(ix.unneeded.is_empty());

    // Kept over a restart, and gone after the trash's days: the objects are noted then, but for
    // another library's.
    ix.purge_trash();
    ix.save().unwrap();
    let mut ix = Index::load(&d).unwrap();
    assert_eq!(kept(&ix, &ids[0]).len(), 1);
    ix.trash_age.counted += ix.trash_days() * 86_400 - 3600;
    ix.purge_trash();
    assert_eq!(ix.replaced(None).len(), 3);
    ix.trash_age.counted += 3600;
    assert!(ix.purge_trash());
    assert!(ix.replaced(None).is_empty());
    let noted: Vec<_> = ix.unneeded.values().map(|u| u.key.as_str()).collect();
    assert_eq!(noted, ["k/a", "k/b"], "another library's object is left");
}

/// The trash's age counts the time that goes by, over a restart too, and none that the clock
/// jumped by, either way.
#[test]
fn a_clock_that_jumps_ages_nothing_in_the_trash() {
    let day = 86_400;
    let mut a = TrashAge::default();
    a.count(1_000_000);
    assert_eq!(a.counted, 0);
    a.count(1_000_000 + 3600);
    let mut a = TrashAge::from_json(&a.to_json());
    a.count(1_000_000 + 3600 + 2 * day);
    assert_eq!(a.counted, 3600 + 2 * day);
    // Ten years on, back again, and before.
    a.count(1_000_000 + 3650 * day);
    a.count(1_000_000 + 3 * day);
    a.count(1);
    a.count(2);
    assert_eq!(a.counted, 3600 + 2 * day + 1);

    // Nothing kept by it: nothing counted, nothing to write.
    let mut ix = Index::open(&dir("age-none"));
    assert!(!ix.purge_trash() && !ix.clock_jumped(5));
    assert_eq!(ix.trash_age, TrashAge::default());
}

/// A file in both places given another time only stays in both places, read again to say so;
/// with other bytes of the same size it is the same item, only here, its copy a version.
#[test]
fn a_file_given_another_time_keeps_its_copy() {
    let (d, mut ix, ids) = with_files("copy-touched", &["a.mp4", "b.mp4"]);
    give_copy(&mut ix, &ids[0], "k/a");
    give_copy(&mut ix, &ids[1], "k/b");
    std::fs::write(d.join("b.mp4"), b"The bytes of b.mp4").unwrap();
    for f in ["a.mp4", "b.mp4"] {
        let h = std::fs::File::options()
            .write(true)
            .open(d.join(f))
            .unwrap();
        h.set_modified(UNIX_EPOCH + std::time::Duration::from_secs(1_500_000_000))
            .unwrap();
    }
    assert!(ix.rescan());
    for id in &ids {
        let e = ix.get(id).unwrap();
        assert_eq!((e.cloud_state(), e.unsettled), (BOTH, true));
    }
    assert_eq!(ix.unhashed().len(), 2);
    // (Written and read back meanwhile: still so.)
    ix.save().unwrap();
    let mut ix = Index::load(&d).unwrap();
    assert!(ix.replaced(None).is_empty());
    for id in &ids {
        let e = ix.get(id).unwrap().clone();
        let sha = sha256_of(&ix.full(&e.path).unwrap(), 0).unwrap();
        ix.set_sha(id, (e.size, e.mtime), sha);
    }
    let a = ix.get(&ids[0]).unwrap();
    assert_eq!(
        (a.cloud_state(), a.unsettled, a.sha_here),
        (BOTH, false, true)
    );
    assert_eq!(a.copy.as_ref().unwrap().files[0].mtime, 1_500_000_000);
    assert!(ix.replaced(Some(&ids[0])).is_empty());
    assert_eq!(ix.by_path("b.mp4").unwrap().id, ids[1]);
    assert_eq!(ix.get(&ids[1]).unwrap().cloud_state(), LOCAL);
    assert_eq!(ix.replaced(Some(&ids[1])).len(), 1);
    assert!(!ix.rescan());
}

/// The file of an item in both places gone from its folder: the item is only in the bucket
/// then, with its id. Not while its folder is on another disk than its file was, or that isn't
/// known: it stays as it was, and so does its object. Moved, it is the same item in both places.
#[test]
fn a_missing_file_is_told_from_a_missing_disk() {
    let files = ["Sunday/a.mp4", "Big/b.mp4", "Old/c.mp4", "Sunday/dd.mp4"];
    let (d, mut ix, ids) = with_files("copy-gone", &files);
    for (n, id) in ids.iter().enumerate() {
        give_copy(&mut ix, id, &format!("k/{n}"));
    }
    let disk = |ix: &mut Index, id: &str, disk: Option<OnDisk>| {
        let e = ix.items.get_mut(id).unwrap();
        e.copy.as_mut().unwrap().disk = disk;
    };
    // (A disk that was mounted at `Big`: only its empty folder is there now.)
    let big = OnDisk {
        folder: "Big".into(),
        device: 77,
    };
    disk(&mut ix, &ids[1], Some(big));
    disk(&mut ix, &ids[2], None);
    for f in &files[..3] {
        std::fs::remove_file(d.join(f)).unwrap();
    }
    std::fs::rename(d.join("Sunday/dd.mp4"), d.join("dd.mp4")).unwrap();
    ix.rescan();
    let state = |ix: &Index, n: usize| ix.get(&ids[n]).unwrap().cloud_state();
    assert_eq!(state(&ix, 0), CLOUD);
    assert_eq!(state(&ix, 1), BOTH, "its disk is away");
    assert_eq!(state(&ix, 2), BOTH, "which disk it was on isn't known");
    assert_eq!(state(&ix, 3), BOTH, "moved");
    assert_eq!(ix.get(&ids[3]).unwrap().path, "dd.mp4");
    assert_eq!(ix.files_gone, 1);
    assert!(ix.unneeded.is_empty() && ix.gone.is_empty());
    let a = ix.get(&ids[0]).unwrap().archived.clone().unwrap();
    assert_eq!((a.key.as_str(), a.files.len()), ("k/0", 0));
    // Looked at again: nothing more.
    ix.rescan();
    assert_eq!((state(&ix, 0), state(&ix, 1)), (CLOUD, BOTH));
    assert_eq!(ix.files_gone, 1);
    // The disk back with the file: which it is, is kept with the item again.
    std::fs::write(d.join("Big/b.mp4"), b"the bytes of Big/b.mp4").unwrap();
    let e = ix.get(&ids[1]).unwrap().clone();
    let f = std::fs::File::options()
        .write(true)
        .open(d.join("Big/b.mp4"))
        .unwrap();
    f.set_modified(UNIX_EPOCH + std::time::Duration::from_secs(e.mtime))
        .unwrap();
    ix.rescan();
    assert_eq!(state(&ix, 1), BOTH);
    let now = ix.get(&ids[1]).unwrap().copy.as_ref().unwrap().disk.clone();
    assert_eq!(now, Some(OnDisk::default()));
}

/// A recording in both places counts by its sound files: a new marker leaves it so, another
/// track's bytes don't, and its tracks gone leave it only in the bucket.
#[test]
fn a_recordings_copy_is_of_its_sound() {
    let d = dir("copy-recording");
    crate::recording::fake(&d, "Sunday", 4800);
    let mut ix = Index::open(&d);
    ix.rescan();
    let id = ix.items().next().unwrap().id.clone();
    give_copy(&mut ix, &id, "k/rec");
    let folder = ix.full(&ix.get(&id).unwrap().path).unwrap();
    std::fs::write(folder.join("notes.txt"), b"a small file of its own").unwrap();
    ix.rescan();
    assert_eq!(ix.get(&id).unwrap().cloud_state(), BOTH);
    let tracks = crate::archive::sound_files(&folder);
    for (f, _) in &tracks {
        std::fs::remove_file(folder.join(f)).unwrap();
    }
    ix.rescan();
    let e = ix.get(&id).unwrap();
    assert_eq!(e.cloud_state(), CLOUD);
    assert_eq!(e.archived.as_ref().unwrap().files.len(), tracks.len());
}
