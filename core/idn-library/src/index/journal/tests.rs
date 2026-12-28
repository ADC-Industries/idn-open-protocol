use super::*;

/// A folder of a test's own with the library's own folder in it, removed with the test.
fn dir(tag: &str) -> idn_common::testing::TempDir {
    let d = idn_common::testing::TempDir::new(&format!("idn-libjournal-{tag}"));
    std::fs::create_dir_all(d.join(META_DIR)).unwrap();
    d
}

fn entry(id: &str, path: &str) -> Entry {
    Entry::new(id.into(), path.into(), 10, 20)
}

/// The journal's records as JSON.
fn records(ix: &Index) -> Vec<Value> {
    let b = std::fs::read(journal_path(ix)).unwrap();
    let rest = b.strip_prefix(JOURNAL_MAGIC.as_slice()).unwrap();
    let (vs, end) = unframe(rest, 0);
    assert_eq!(end, rest.len());
    vs
}

/// The journal's folder is synced as the journal is made, not at each line after.
#[test]
fn a_journal_just_made_has_its_folder_synced() {
    let d = dir("made");
    let path = d.join(META_DIR).join(JOURNAL_FILE);
    assert!(append(&path, b"one").unwrap());
    assert!(!append(&path, b"two").unwrap());
    assert_eq!(std::fs::read(&path).unwrap(), b"onetwo");
}

#[test]
fn changes_go_to_the_journal_and_come_back() {
    let d = dir("back");
    let mut ix = Index::load(&d).unwrap();
    ix.put(entry("00000000000000a1", "x.mp4"));
    ix.save().unwrap();
    // (The first write is whole.)
    assert!(!journal_path(&ix).exists());
    ix.put(entry("00000000000000b2", "y.mp4"));
    ix.take("00000000000000a1");
    ix.put_alias("00000000000000a1", "00000000000000b2");
    ix.sets.insert(
        "5e70000000000001".into(),
        Set {
            id: "5e70000000000001".into(),
            name: "Sunday".into(),
            items: vec!["00000000000000b2".into()],
            ..Default::default()
        },
    );
    ix.top_sets.push("5e70000000000001".into());
    ix.marks
        .insert("h".into(), ["00000000000000b2".to_owned()].into());
    ix.seq = 7;
    ix.save().unwrap();
    assert_eq!(records(&ix).len(), 6, "{:?}", records(&ix));
    // Nothing more changed: nothing written.
    ix.save().unwrap();
    assert_eq!(records(&ix).len(), 6);
    // One item changed and the feed's place moved with it: one record, the item and
    // the place, not every setting again.
    let mut e = ix.items["00000000000000b2"].clone();
    e.title = "T".into();
    ix.put(e);
    ix.seq = 8;
    ix.save().unwrap();
    let r = records(&ix);
    assert_eq!(r.len(), 7, "{r:?}");
    assert_eq!(r[6]["item"]["title"], "T");
    assert_eq!(r[6]["seq"], 8);
    assert_eq!(Index::load(&d).unwrap().seq, 8);
    let back = Index::load(&d).unwrap();
    assert!(back.get("00000000000000b2").is_some() && !back.items.contains_key("00000000000000a1"));
    assert_eq!(
        back.get("00000000000000a1").map(|e| e.id.as_str()),
        Some("00000000000000b2")
    );
    assert_eq!(
        back.aliases_of("00000000000000b2"),
        vec!["00000000000000a1".to_owned()]
    );
    assert_eq!(back.sets["5e70000000000001"].name, "Sunday");
    assert_eq!(back.top_sets, vec!["5e70000000000001".to_owned()]);
    assert_eq!(back.holders("00000000000000a1"), vec!["h".to_owned()]);
    assert_eq!(back.seq, 8);
    assert_eq!(back.items["00000000000000b2"].title, "T");
    // Read with a journal: folded at the next write.
    back.save().unwrap();
    assert!(!journal_path(&back).exists());
    let again = Index::load(&d).unwrap();
    assert_eq!(again.items, back.items);
    assert_eq!(again.sets, back.sets);
}

#[test]
fn a_last_line_cut_short_is_left_out() {
    let d = dir("cut");
    let mut ix = Index::load(&d).unwrap();
    ix.put(entry("00000000000000a1", "x.mp4"));
    ix.save().unwrap();
    ix.put(entry("00000000000000b2", "y.mp4"));
    ix.save().unwrap();
    let p = journal_path(&ix);
    let mut f = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
    let whole = frame(&json!({"item": {"id": "00000000000000c3", "path": "z.mp4"}}));
    f.write_all(&whole[..whole.len() - 3]).unwrap();
    drop(f);
    let mut back = Index::load(&d).unwrap();
    assert!(back.get("00000000000000b2").is_some());
    assert!(back.get("00000000000000c3").is_none());
    // The next change isn't written after the bytes no one can read past: it is read
    // back.
    back.put(entry("00000000000000d4", "w.mp4"));
    back.save().unwrap();
    let again = Index::load(&d).unwrap();
    assert!(again.get("00000000000000d4").is_some() && again.get("00000000000000b2").is_some());
    // Nor after a journal a power cut left empty.
    std::fs::write(journal_path(&again), b"").unwrap();
    let mut back = Index::load(&d).unwrap();
    back.put(entry("00000000000000e5", "v.mp4"));
    back.save().unwrap();
    assert!(Index::load(&d).unwrap().get("00000000000000e5").is_some());
}

/// A record whose bytes changed (its CRC-32 no longer theirs) is left out, and so is
/// everything after it.
#[test]
fn a_damaged_record_and_those_after_it_are_left_out() {
    let d = dir("damaged");
    let mut ix = Index::load(&d).unwrap();
    ix.put(entry("00000000000000a1", "x.mp4"));
    ix.save().unwrap();
    ix.put(entry("00000000000000b2", "y.mp4"));
    ix.save().unwrap();
    let b2_ends = std::fs::metadata(journal_path(&ix)).unwrap().len() as usize;
    ix.put(entry("00000000000000c3", "z.mp4"));
    ix.save().unwrap();
    ix.put(entry("00000000000000d4", "w.mp4"));
    ix.save().unwrap();
    let mut b = std::fs::read(journal_path(&ix)).unwrap();
    b[b2_ends + 12] ^= 0xff;
    std::fs::write(journal_path(&ix), b).unwrap();
    let back = Index::load(&d).unwrap();
    assert!(back.get("00000000000000b2").is_some());
    assert!(back.get("00000000000000c3").is_none() && back.get("00000000000000d4").is_none());
}

/// A holder's marks: what was added or taken away, not all of them each time.
#[test]
fn marks_are_written_as_what_changed() {
    let d = dir("marks");
    let mut ix = Index::load(&d).unwrap();
    let ids: Vec<String> = (0..50).map(|i| format!("{i:016x}")).collect();
    for id in &ids {
        ix.put(entry(id, &format!("{id}.mp4")));
    }
    ix.marks
        .insert("show-app".into(), ids[..40].iter().cloned().collect());
    ix.save().unwrap();
    ix.marks
        .get_mut("show-app")
        .unwrap()
        .insert(ids[45].clone());
    ix.save().unwrap();
    ix.marks.get_mut("show-app").unwrap().remove(&ids[0]);
    ix.marks.insert("other".into(), [ids[1].clone()].into());
    ix.save().unwrap();
    let r = records(&ix);
    assert!(
        r.contains(&json!({"marks_add": ["show-app", [ids[45]]]})),
        "{r:?}"
    );
    assert!(
        r.contains(&json!({"marks_remove": ["show-app", [ids[0]]]})),
        "{r:?}"
    );
    assert!(r.contains(&json!({"marks": ["other", [ids[1]]]})), "{r:?}");
    ix.marks.remove("other");
    ix.save().unwrap();
    assert_eq!(records(&ix).last(), Some(&json!({"marks_gone": "other"})));
    let back = Index::load(&d).unwrap();
    assert_eq!(back.marks, ix.marks);
}

#[test]
fn read_again_over_a_newer_snapshot_ends_the_same() {
    let d = dir("refold");
    let mut ix = Index::load(&d).unwrap();
    ix.put(entry("00000000000000a1", "x.mp4"));
    ix.save().unwrap();
    let mut e = entry("00000000000000a1", "x.mp4");
    e.title = "one".into();
    ix.put(e.clone());
    ix.save().unwrap();
    e.title = "two".into();
    ix.put(e);
    ix.take("00000000000000a1");
    ix.put(entry("00000000000000b2", "y.mp4"));
    ix.save().unwrap();
    // A fold cut after the snapshot, before the journal went.
    let j = std::fs::read(journal_path(&ix)).unwrap();
    ix.save_whole().unwrap();
    std::fs::write(journal_path(&ix), j).unwrap();
    let back = Index::load(&d).unwrap();
    assert_eq!(back.items, ix.items);
}

/// A set's entries, folders and layout go to the journal and the snapshot and come
/// back as they were; a set kept before them (no such fields) comes back with its
/// items its whole layout.
#[test]
fn a_sets_entries_folders_and_layout_come_back() {
    let d = dir("set-parts");
    let mut ix = Index::load(&d).unwrap();
    ix.put(entry("00000000000000a1", "x.mp4"));
    ix.put(entry("00000000000000b2", "y.pptx"));
    ix.save().unwrap();
    let (sid, e1, e2, f1) = (
        "5e70000000000001",
        "e000000000000001",
        "e000000000000002",
        "f000000000000001",
    );
    let mut s = Set {
        id: sid.into(),
        name: "Sunday".into(),
        items: vec!["00000000000000a1".into()],
        rev: 4,
        ..Default::default()
    };
    s.entries.insert(
        e1.into(),
        SetEntry {
            id: e1.into(),
            kind: "presentation".into(),
            name: "Welcome".into(),
            item: Some("00000000000000b2".into()),
            data: Some(json!({"slides": [1, 2, {"#1": "x"}], "deadbeefdeadbeef": null})),
            rev: 3,
            changed: 1_765_000_000_100,
        },
    );
    s.entries.insert(
        e2.into(),
        SetEntry {
            id: e2.into(),
            kind: "playlist".into(),
            name: "Songs".into(),
            rev: 1,
            ..Default::default()
        },
    );
    s.folders.insert(
        f1.into(),
        SetFolder {
            id: f1.into(),
            name: "Music".into(),
            parent: None,
            data: Some(json!({"colour": "blue"})),
            changed: 1_765_000_000_100,
        },
    );
    s.layout.insert(String::new(), vec![e1.into(), f1.into()]);
    s.layout
        .insert(f1.into(), vec!["00000000000000a1".into(), e2.into()]);
    s.layout_at = 1_765_000_000_123;
    s.layout_by = Some(json!({"holder": "show-app", "user": "ann"}));
    s.settle();
    ix.sets.insert(sid.into(), s.clone());
    ix.top_sets.push(sid.into());
    ix.save().unwrap();
    assert!(records(&ix).iter().any(|r| r["set"]["id"] == sid));
    let back = Index::load(&d).unwrap();
    assert_eq!(back.sets[sid], s);
    assert_eq!(back.sets[sid].folders[f1].parent, None);
    // Folded into the snapshot: the same.
    back.save_whole().unwrap();
    assert_eq!(Index::load(&d).unwrap().sets[sid], s);

    // A set as kept before entries and folders, in the journal.
    let old = "5e70000000000002";
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .open(journal_path(&ix))
        .or_else(|_| {
            std::fs::write(journal_path(&ix), JOURNAL_MAGIC)?;
            std::fs::OpenOptions::new()
                .append(true)
                .open(journal_path(&ix))
        })
        .unwrap();
    f.write_all(&frame(&json!({"set": {"id": old, "name": "Old",
            "items": ["00000000000000b2", "00000000000000a1"], "children": [], "rev": 2}})))
        .unwrap();
    drop(f);
    let back = Index::load(&d).unwrap();
    let o = &back.sets[old];
    assert_eq!(o.items, ["00000000000000b2", "00000000000000a1"]);
    assert!(o.entries.is_empty() && o.folders.is_empty());
    assert_eq!(o.layout, BTreeMap::from([(String::new(), o.items.clone())]));
    assert_eq!(o.layout_at, 0);
    // (Its things' times not kept then: the layout's.)
    assert_eq!(o.placed.len(), 2);
    assert!(o.placed.values().chain(o.ordered.values()).all(|t| *t == 0));
    assert_eq!(back.sets[sid], s);
}

const SID: &str = "5e70000000000001";
const F1: &str = "f000000000000001";
const F2: &str = "f000000000000002";

/// Entry `i`'s id in [`set_of`].
fn e(i: usize) -> String {
    format!("e{i:015x}")
}

/// A set of `n` entries (no media items) spread over two folders and its top,
/// settled.
fn set_of(sid: &str, n: usize) -> Set {
    let mut s = Set {
        id: sid.into(),
        name: "Sunday".into(),
        rev: 1,
        layout_at: 1_765_000_000_000,
        ..Default::default()
    };
    for f in [F1, F2] {
        s.folders.insert(
            f.into(),
            SetFolder {
                id: f.into(),
                name: "Folder".into(),
                ..Default::default()
            },
        );
        s.layout.entry(String::new()).or_default().push(f.into());
    }
    let lists = [String::new(), F1.to_owned(), F2.to_owned()];
    for i in 0..n {
        s.entries.insert(
            e(i),
            SetEntry {
                id: e(i),
                kind: "presentation".into(),
                name: format!("Entry {i}"),
                data: Some(json!({ "slides": i })),
                rev: 1,
                ..Default::default()
            },
        );
        s.layout.entry(lists[i % 3].clone()).or_default().push(e(i));
    }
    s.settle();
    s
}

/// The journal's records of sets: `set`, `set_parts`, `set_gone`.
fn set_records(ix: &Index) -> Vec<Value> {
    records(ix)
        .into_iter()
        .filter(|r| {
            ["set", "set_parts", "set_gone"]
                .iter()
                .any(|k| r.get(*k).is_some())
        })
        .collect()
}

/// Changes noted part by part are written as those parts only (one entry changed: that
/// entry and the set's head), and read back as the set they were made to: from the
/// journal, from the journal read twice, and over a newer snapshot.
#[test]
fn a_sets_parts_come_back_as_the_set_they_were_made_to() {
    let d = dir("parts");
    let mut ix = Index::load(&d).unwrap();
    ix.sets.insert(SID.into(), set_of(SID, 300));
    ix.top_sets.push(SID.into());
    ix.save().unwrap();
    {
        let (s, t) = ix.sets.edit(SID).unwrap();
        s.entries.get_mut(&e(3)).unwrap().name = "Renamed".into();
        s.rev += 1;
        t.entry(&e(3));
    }
    ix.save().unwrap();
    let r = set_records(&ix);
    assert_eq!(r.len(), 1, "{r:?}");
    let p = &r[0]["set_parts"];
    assert_eq!(p["entries"].as_array().map(Vec::len), Some(1));
    assert_eq!(p["entries"][0]["name"], "Renamed");
    assert_eq!(p["head"]["rev"], 2);
    assert!(p.get("lists").is_none() && p.get("items").is_none(), "{p}");
    assert!(frame(&r[0]).len() < 300, "{}", frame(&r[0]).len());

    // An entry deleted, a folder renamed, the top's order given.
    {
        let (s, t) = ix.sets.edit(SID).unwrap();
        let gone = e(7);
        let k = s.list_of(&gone).unwrap().to_owned();
        s.layout.get_mut(&k).unwrap().retain(|i| *i != gone);
        s.entries.remove(&gone);
        s.placed.remove(&gone);
        t.entry(&gone);
        t.list(&k);
        s.folders.get_mut(F1).unwrap().name = "Songs".into();
        s.set_folder_changed(F1, 1_765_000_000_500);
        t.folder(F1);
        s.layout.get_mut("").unwrap().reverse();
        s.set_ordered("", 1_765_000_000_600);
        t.list("");
        s.rev += 1;
    }
    ix.save().unwrap();
    // A folder deleted with what it holds.
    {
        let (s, t) = ix.sets.edit(SID).unwrap();
        for i in s.layout.remove(F2).unwrap() {
            s.entries.remove(&i);
            s.placed.remove(&i);
            t.entry(&i);
        }
        s.folders.remove(F2);
        s.ordered.remove(F2);
        s.placed.remove(F2);
        s.layout.get_mut("").unwrap().retain(|i| i != F2);
        t.folder(F2);
        t.list(F2);
        t.list("");
        s.rev += 1;
    }
    ix.save().unwrap();
    let r = set_records(&ix);
    assert_eq!(r.len(), 3, "{r:?}");
    assert!(r.iter().all(|r| r["set_parts"]["id"] == SID), "{r:?}");
    assert_eq!(r[2]["set_parts"]["folders_gone"], json!([F2]));
    assert_eq!(r[2]["set_parts"]["lists_gone"], json!([F2]));
    let want = ix.sets[SID].clone();
    // (Still settled, as every change leaves a set.)
    let mut settled = want.clone();
    settled.settle();
    assert_eq!(settled, want);
    assert_eq!(Index::load(&d).unwrap().sets[SID], want);

    // Read twice: the same.
    let j = std::fs::read(journal_path(&ix)).unwrap();
    let mut twice = j.clone();
    twice.extend_from_slice(&j[JOURNAL_MAGIC.len()..]);
    std::fs::write(journal_path(&ix), &twice).unwrap();
    assert_eq!(Index::load(&d).unwrap().sets[SID], want);
    // Over a newer snapshot (a fold cut before the journal went): the same.
    Index::load(&d).unwrap().save_whole().unwrap();
    assert!(!journal_path(&ix).exists());
    std::fs::write(journal_path(&ix), &j).unwrap();
    let back = Index::load(&d).unwrap();
    assert_eq!(back.sets[SID], want);
    assert!(back.sets == ix.sets);
}

/// A change through the set as a whole (nothing noted) is still written: the set is
/// compared whole and what differs written; one changed in most of its parts is
/// written whole, and parts after it read over it. A set taken away: said gone.
#[test]
fn a_change_that_notes_nothing_is_still_written() {
    let d = dir("unnoted");
    let mut ix = Index::load(&d).unwrap();
    ix.sets.insert(SID.into(), set_of(SID, 100));
    ix.save().unwrap();
    ix.sets
        .get_mut(SID)
        .unwrap()
        .entries
        .get_mut(&e(5))
        .unwrap()
        .name = "Changed".into();
    ix.save().unwrap();
    let r = set_records(&ix);
    assert_eq!(r.len(), 1, "{r:?}");
    assert_eq!(
        r[0]["set_parts"]["entries"].as_array().map(Vec::len),
        Some(1)
    );
    assert_eq!(r[0]["set_parts"]["entries"][0]["name"], "Changed");
    assert_eq!(Index::load(&d).unwrap().sets[SID], ix.sets[SID]);
    // Its head through `edit`, nothing noted: written.
    ix.sets.edit(SID).unwrap().0.name = "Easter".into();
    ix.save().unwrap();
    assert_eq!(set_records(&ix)[1]["set_parts"]["head"]["name"], "Easter");
    // Most of it changed: written whole.
    for en in ix.sets.get_mut(SID).unwrap().entries.values_mut() {
        en.rev += 1;
    }
    ix.save().unwrap();
    let r = set_records(&ix);
    assert_eq!(r.len(), 3, "{r:?}");
    assert_eq!(r[2]["set"]["id"], SID);
    {
        let (s, t) = ix.sets.edit(SID).unwrap();
        s.entries.get_mut(&e(9)).unwrap().name = "After".into();
        t.entry(&e(9));
    }
    ix.save().unwrap();
    assert_eq!(set_records(&ix)[3]["set_parts"]["id"], SID);
    assert!(Index::load(&d).unwrap().sets == ix.sets);
    ix.sets.remove(SID);
    ix.save().unwrap();
    assert_eq!(set_records(&ix).last(), Some(&json!({ "set_gone": SID })));
    assert!(Index::load(&d).unwrap().sets.is_empty());
}

/// A journal cut short inside a set's parts' record: read up to the record before it.
#[test]
fn a_sets_parts_cut_short_are_left_out() {
    let d = dir("parts-cut");
    let mut ix = Index::load(&d).unwrap();
    ix.sets.insert(SID.into(), set_of(SID, 30));
    ix.save().unwrap();
    {
        let (s, t) = ix.sets.edit(SID).unwrap();
        s.entries.get_mut(&e(1)).unwrap().name = "One".into();
        s.rev += 1;
        t.entry(&e(1));
    }
    ix.save().unwrap();
    let kept = ix.sets[SID].clone();
    let len = std::fs::metadata(journal_path(&ix)).unwrap().len() as usize;
    {
        let (s, t) = ix.sets.edit(SID).unwrap();
        s.entries.get_mut(&e(2)).unwrap().name = "Two".into();
        s.rev += 1;
        t.entry(&e(2));
    }
    ix.save().unwrap();
    let b = std::fs::read(journal_path(&ix)).unwrap();
    assert!(b.len() > len + 16);
    std::fs::write(journal_path(&ix), &b[..len + (b.len() - len) / 2]).unwrap();
    let back = Index::load(&d).unwrap();
    assert_eq!(back.sets[SID], kept);
    assert_eq!(back.sets[SID].entries[&e(2)].name, "Entry 2");
}

/// Records older versions wrote, with fields no longer kept (an item's `away`, an entry's
/// `conflict_of`, `conflict_by` and `chosen_at`, a set's `gone_at`, the `sync_max_mb`
/// setting), still load: those fields left out, an item whose file wasn't held here left
/// out and counted, gone from the files at the next write.
#[test]
fn old_records_load() {
    let d = dir("old-records");
    let (a, b, c, sid) = (
        "00000000000000a1",
        "00000000000000b2",
        "00000000000000c3",
        "5e70000000000001",
    );
    let item = |id: &str, path: &str, extra: Value| {
        let mut v = entry(id, path).to_json();
        for (k, x) in extra.as_object().unwrap() {
            v[k] = x.clone();
        }
        v
    };
    let set = json!({"id": sid, "name": "Sunday", "items": [a, b], "children": [], "rev": 2,
    "gone_at": [{"campus": "00000000000000d4", "name": "Other", "at": 1}],
    "entries": [
        {"id": "e000000000000001", "kind": "presentation", "name": "Welcome", "rev": 3,
            "chosen_at": 1_765_000_000_200u64},
        {"id": "e000000000000002", "kind": "presentation", "name": "Welcome", "rev": 1,
            "conflict_of": "e000000000000001", "conflict_by": "00000000000000d4"}
    ]});
    let snapshot = json!({"seq": 7, "trash_days": 0, "roots": {}, "top_sets": [sid],
        "sync_max_mb": 5,
        "items": [item(a, "a.mp4", json!({"too_big": true})),
            item(b, "b.mp4", json!({"away": true}))],
        "trash": [], "marks": {}, "gone": [], "sets": [set], "aliases": {}, "replaced": []});
    let mut bytes = INDEX_MAGIC.to_vec();
    bytes.extend_from_slice(&frame(&snapshot));
    std::fs::write(d.join(META_DIR).join(crate::index::INDEX_FILE), bytes).unwrap();
    // In the journal: one more not held here, and one held here before let go of.
    let mut j = JOURNAL_MAGIC.to_vec();
    j.extend_from_slice(&frame(
        &json!({"item": item(c, "c.mp4", json!({"away": true}))}),
    ));
    j.extend_from_slice(&frame(
        &json!({"item": item(a, "a.mp4", json!({"away": true}))}),
    ));
    j.extend_from_slice(&frame(&json!({"item": item(a, "a.mp4", json!({}))})));
    std::fs::write(d.join(META_DIR).join(JOURNAL_FILE), j).unwrap();
    let ix = Index::load(&d).unwrap();
    assert_eq!(ix.items.keys().collect::<Vec<_>>(), [a]);
    assert_eq!(ix.not_held_count(), 2);
    let s = &ix.sets[sid];
    assert_eq!(s.entries.len(), 2);
    assert!(s.to_json().get("gone_at").is_none());
    for e in s.entries.values() {
        let v = e.to_json();
        for k in ["conflict_of", "conflict_by", "chosen_at"] {
            assert!(v.get(k).is_none(), "{k}: {v}");
        }
    }
    assert!(ix.meta_json().get("sync_max_mb").is_none());
    // Written (whole, as the next write is), and read again: nothing left to leave out.
    ix.save().unwrap();
    let again = Index::load(&d).unwrap();
    assert_eq!(again.not_held_count(), 0);
    assert_eq!(again.items.keys().collect::<Vec<_>>(), [a]);
    assert!(again.items[a].to_json().get("too_big").is_none());
    assert_eq!(again.sets[sid].entries.len(), 2);
}

/// An archive's object still to be deleted: written before the item that no longer names it,
/// read back from the journal and from the snapshot, and gone from both once it is deleted.
#[test]
fn an_unneeded_object_is_written_before_its_item() {
    let d = dir("unneeded");
    let id = "00000000000000a1";
    let mut ix = Index::load(&d).unwrap();
    ix.put(entry(id, "x.mp4"));
    ix.save().unwrap();
    ix.note_unneeded("Lib/x.mp4".into(), None);
    ix.items.get_mut(id).unwrap().rev += 1;
    ix.save().unwrap();
    let r = records(&ix);
    assert!(r[0]["unneeded"].is_object(), "{r:?}");
    assert!(r[1]["item"].is_object(), "{r:?}");

    let place = ("loc-a".to_owned(), "idn-library".to_owned());
    assert!(ix.place_unneeded(&place) && !ix.place_unneeded(&place));
    ix.save().unwrap();
    let mut back = Index::load(&d).unwrap();
    assert_eq!(back.unneeded, ix.unneeded);
    let u = back.unneeded.values().next().unwrap();
    assert_eq!(
        (u.key.as_str(), u.place.as_ref()),
        ("Lib/x.mp4", Some(&place))
    );
    back.save_whole().unwrap();
    assert_eq!(Index::load(&d).unwrap().unneeded, ix.unneeded);

    back.unneeded.clear();
    back.save().unwrap();
    assert!(Index::load(&d).unwrap().unneeded.is_empty());
}

/// Another index put in the folder's place since this one was read: this one is not written
/// over it, whole or as a journal's records, and a look at the folder changes nothing; read
/// anew, it is the one there, its feed past both.
#[test]
fn another_index_in_the_folder_is_not_written_over() {
    let d = dir("another");
    let meta = d.join(META_DIR);
    let mut ix = Index::load(&d).unwrap();
    assert!(ix.folder_is_same());
    ix.put(entry("00000000000000a1", "x.mp4"));
    ix.seq = 3;
    // One made elsewhere, put there.
    let other = dir("another-other");
    let mut theirs = Index::load(&other).unwrap();
    theirs.put(entry("00000000000000b2", "y.mp4"));
    theirs.seq = 9;
    theirs.save().unwrap();
    let file = |d: &Path| d.join(META_DIR).join(crate::index::INDEX_FILE);
    std::fs::copy(file(&other), file(&d)).unwrap();
    let kept = std::fs::read(file(&d)).unwrap();
    assert_eq!(ix.folder_now().unwrap(), FolderNow::Another);
    assert!(ix.save().is_err() && ix.save_whole().is_err());
    assert!(!ix.rescan());
    assert!(ix.get("00000000000000a1").is_some());
    assert_eq!(std::fs::read(file(&d)).unwrap(), kept);
    assert!(!meta.join(JOURNAL_FILE).exists());
    let mut now = ix.read_anew().unwrap();
    assert!(now.get("00000000000000b2").is_some() && now.get("00000000000000a1").is_none());
    assert_eq!(now.seq, 10);
    assert!(now.changes(3).2 && now.changes(9).2, "missed by all");
    // That one is written as any other.
    now.put(entry("00000000000000c3", "z.mp4"));
    now.save().unwrap();
    now.save_whole().unwrap();
    assert!(now.folder_is_same());
    // Its files gone: nothing written either.
    std::fs::remove_dir_all(&meta).unwrap();
    assert_eq!(now.folder_now().unwrap(), FolderNow::Gone);
    assert!(now.save_whole().is_err());
    assert!(!meta.exists());
}

/// A write that couldn't be made, its cause gone: the next one goes through.
#[test]
fn a_failed_write_is_made_good_by_the_next() {
    let d = dir("failed");
    let mut ix = Index::load(&d).unwrap();
    ix.put(entry("00000000000000a1", "x.mp4"));
    ix.save().unwrap();
    // (A folder in the journal's place: it can't be written.)
    std::fs::create_dir(journal_path(&ix)).unwrap();
    ix.put(entry("00000000000000b2", "y.mp4"));
    assert!(ix.save().is_err() && ix.save_whole().is_err());
    std::fs::remove_dir(journal_path(&ix)).unwrap();
    ix.save().unwrap();
    assert_eq!(Index::load(&d).unwrap().items, ix.items);
}

/// The library's files can't be looked at just after this index wrote them: the next write
/// doesn't take what is there for another index, and looks again.
#[test]
fn a_look_that_fails_after_a_write_refuses_nothing() {
    let d = dir("unseen");
    let mut ix = Index::load(&d).unwrap();
    ix.put(entry("00000000000000a1", "x.mp4"));
    ix.save().unwrap();
    let before = ix.written.borrow().seen.clone();
    ix.put(entry("00000000000000b2", "y.mp4"));
    ix.save().unwrap();
    // As the second write leaves it when its look fails: a folder where a file would be
    // read can be opened and not read.
    let bad = d.join(META_DIR).join(OLD_JOURNAL_FILE);
    std::fs::create_dir(&bad).unwrap();
    {
        let mut w = ix.written.borrow_mut();
        w.seen = before;
        w.see_again(&d);
    }
    std::fs::remove_dir(&bad).unwrap();
    assert_eq!(ix.folder_now().unwrap(), FolderNow::Same);
    ix.put(entry("00000000000000c3", "z.mp4"));
    ix.save().unwrap();
    assert!(!ix.written.borrow().unseen, "looked at again");
    let back = Index::load(&d).unwrap();
    for id in ["00000000000000a1", "00000000000000b2", "00000000000000c3"] {
        assert!(back.get(id).is_some(), "{id}");
    }
}

/// A journal damaged part way: what comes after the damage can't be read, and the file is kept
/// beside before the index is written without it.
#[test]
fn a_damaged_journal_is_kept_beside() {
    let d = dir("journal-hurt");
    let mut ix = Index::load(&d).unwrap();
    ix.put(entry("00000000000000a1", "x.mp4"));
    ix.save().unwrap();
    ix.put(entry("00000000000000b2", "y.mp4"));
    ix.save().unwrap();
    ix.put(entry("00000000000000c3", "z.mp4"));
    ix.save().unwrap();
    let journal = journal_path(&ix);
    let mut b = std::fs::read(&journal).unwrap();
    b[JOURNAL_MAGIC.len() + 10] ^= 0xff;
    std::fs::write(&journal, &b).unwrap();
    let ix = Index::load(&d).unwrap();
    assert!(ix.get("00000000000000a1").is_some() && ix.get("00000000000000c3").is_none());
    let copies = || idn_common::fsutil::set_aside_copies(&journal);
    assert!(copies().is_empty(), "reading writes nothing");
    ix.save().unwrap();
    assert_eq!(copies().len(), 1);
    assert_eq!(std::fs::read(&copies()[0]).unwrap(), b);
}

/// A journal grown long is folded into the snapshot by the next change, and nothing is lost.
#[test]
fn a_long_journal_is_folded_while_running() {
    let d = dir("long");
    let mut ix = Index::load(&d).unwrap();
    ix.put(entry("00000000000000a1", "x.mp4"));
    ix.save().unwrap();
    ix.put(entry("00000000000000b2", "y.mp4"));
    ix.save().unwrap();
    assert_eq!(records(&ix).len(), 1);
    ix.written.borrow_mut().lines = FOLD_LINES;
    ix.put(entry("00000000000000c3", "z.mp4"));
    ix.save().unwrap();
    assert!(!journal_path(&ix).exists());
    assert_eq!(lines(&ix), 0);
    assert_eq!(Index::load(&d).unwrap().items, ix.items);
}

/// A large library's journal is folded once it is half as long as the snapshot, not at a small
/// one's length; what is in it is read back all the same after a stop.
#[test]
fn a_large_librarys_journal_grows_with_its_snapshot() {
    let d = dir("long-large");
    let mut ix = Index::load(&d).unwrap();
    ix.put(entry("00000000000000a1", "x.mp4"));
    ix.save().unwrap();
    {
        let mut w = ix.written.borrow_mut();
        assert_eq!(w.snapshot, std::fs::metadata(ix.file()).unwrap().len());
        w.snapshot = 6 * FOLD_BYTES;
        (w.lines, w.bytes) = (FOLD_LINES + 1, FOLD_BYTES + 1);
        assert!(!w.long());
    }
    ix.put(entry("00000000000000b2", "y.mp4"));
    ix.save().unwrap();
    assert_eq!(records(&ix).len(), 1, "added to the journal");
    assert_eq!(Index::load(&d).unwrap().items, ix.items);
    {
        let mut w = ix.written.borrow_mut();
        w.bytes = 3 * FOLD_BYTES;
        assert!(w.long());
        (w.lines, w.bytes) = (3 * FOLD_LINES, 0);
    }
    ix.put(entry("00000000000000c3", "z.mp4"));
    ix.save().unwrap();
    assert!(!journal_path(&ix).exists());
    assert_eq!(Index::load(&d).unwrap().items, ix.items);
}

/// Item `n`'s id and place in a restore's list of those expected back.
fn expected(n: usize) -> (Entry, u64, bool) {
    let e = entry(&format!("{n:016x}"), &format!("Sunday/{n}.mp4"));
    (e, 1_765_000_000, true)
}

/// A library that expects `n` items back, saved.
fn expecting(d: &Path, n: usize) -> Index {
    let mut ix = Index::load(d).unwrap();
    ix.gone = (0..n).map(expected).collect();
    ix.save().unwrap();
    ix
}

/// Of a long list of items expected back, each write holds those that came in, not the list;
/// it is read back as it was, in its order.
#[test]
fn items_expected_back_are_written_as_what_changed() {
    let d = dir("expected");
    let mut ix = expecting(&d, 2_000);
    for n in [0, 700, 1_999] {
        let at = ix.gone.iter().position(|g| *g == expected(n)).unwrap();
        let (e, ..) = ix.gone.remove(at).unwrap();
        let id = e.id.clone();
        ix.put(e);
        ix.save().unwrap();
        let r = records(&ix);
        assert_eq!(
            r.last().unwrap()["gone_part"],
            json!({"out": [id], "put": []})
        );
    }
    let bytes = std::fs::metadata(journal_path(&ix)).unwrap().len();
    assert!(bytes < 3 * 1_000, "{bytes} bytes for three items");
    assert_eq!(Index::load(&d).unwrap().gone, ix.gone);
    // One put aside, one put aside again (at the end), one more gone.
    ix.gone
        .push_back((entry("ffffffffffffff01", "x.mp4"), 5, false));
    let (e, ..) = ix.gone.remove(10).unwrap();
    ix.gone.push_back((e, 6, false));
    ix.gone.pop_front();
    ix.save().unwrap();
    let last = records(&ix).pop().unwrap();
    assert_eq!(last["gone_part"]["out"].as_array().unwrap().len(), 2);
    assert_eq!(last["gone_part"]["put"].as_array().unwrap().len(), 2);
    assert_eq!(Index::load(&d).unwrap().gone, ix.gone);
    // Put in another order: the list whole.
    ix.gone.swap(3, 4);
    ix.save().unwrap();
    assert!(records(&ix).pop().unwrap()["gone"].is_array());
    assert_eq!(Index::load(&d).unwrap().gone, ix.gone);
    // Most of it gone at once: whole too, and shorter.
    ix.gone.truncate(5);
    ix.save().unwrap();
    assert!(records(&ix).pop().unwrap()["gone"].is_array());
    assert_eq!(Index::load(&d).unwrap().gone, ix.gone);
}

/// A restore stopped at any byte of a write of its list: every item it expected is an item
/// here or still expected, and the next writes go on from there.
#[test]
fn a_stop_within_a_write_of_the_expected_loses_none() {
    let d = dir("expected-cut");
    let mut ix = expecting(&d, 40);
    let comes = |ix: &mut Index| {
        let (e, ..) = ix.gone.pop_front().unwrap();
        ix.put(e);
        ix.save().unwrap();
        std::fs::read(journal_path(ix)).unwrap()
    };
    let before = comes(&mut ix).len();
    let whole = comes(&mut ix);
    for end in before..=whole.len() {
        std::fs::write(journal_path(&ix), &whole[..end]).unwrap();
        let mut back = Index::load(&d).unwrap();
        for n in 0..40 {
            let (e, ..) = expected(n);
            let waits = back.gone.iter().any(|(g, ..)| g.id == e.id);
            assert!(waits || back.items.contains_key(&e.id), "{n} at {end}");
        }
        // (Once, at the end: it writes the files the cuts are made from.)
        if end == whole.len() - 3 {
            back.gone.retain(|(g, ..)| !back.items.contains_key(&g.id));
            back.save().unwrap();
            let again = Index::load(&d).unwrap();
            assert_eq!((again.gone, again.items), (back.gone, back.items));
            return;
        }
    }
    panic!("no cut near the end");
}

/// The journal read again over a snapshot written after it (a fold cut before the journal
/// went): the same list, in its order.
#[test]
fn the_expected_read_again_over_a_newer_snapshot_are_the_same() {
    let d = dir("expected-refold");
    let mut ix = expecting(&d, 30);
    let (e, ..) = ix.gone.remove(4).unwrap();
    ix.put(e);
    ix.save().unwrap();
    let (e, at, back) = ix.gone.remove(7).unwrap();
    ix.gone.push_back((e, at + 1, back));
    ix.save().unwrap();
    ix.gone
        .push_back((entry("ffffffffffffff01", "x.mp4"), 5, false));
    ix.save().unwrap();
    let j = std::fs::read(journal_path(&ix)).unwrap();
    ix.save_whole().unwrap();
    std::fs::write(journal_path(&ix), j).unwrap();
    assert_eq!(Index::load(&d).unwrap().gone, ix.gone);
}
