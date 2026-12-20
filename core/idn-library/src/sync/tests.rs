use super::*;
use idn_common::testing::TempDir;

fn dir(t: &str) -> TempDir {
    TempDir::new(&format!("lib-sync-{t}"))
}

/// A campus: its library (files hashed), its sync through `place`.
struct Campus {
    ix: Mutex<Index>,
    sync: SetSync,
}

impl Campus {
    fn new(lib: &Path, name: &str, place: &Path) -> Campus {
        let mut ix = Index::open(lib);
        ix.rescan();
        hash_all(&mut ix);
        let sync = SetSync::open(lib, name);
        sync.set_place(Some(Arc::new(FolderPlace::new(place))));
        Campus {
            ix: Mutex::new(ix),
            sync,
        }
    }

    /// Both kinds of step, as the library's threads run them.
    fn round(&self) {
        let ix = &self.ix;
        self.sync.step(ix, &|_| {}).unwrap();
        self.sync.files_step(ix, &|_| {}).unwrap();
        self.sync.step(ix, &|_| {}).unwrap();
    }

    fn look(&self) {
        let mut ix = self.ix.lock_ok();
        ix.rescan();
        hash_all(&mut ix);
    }

    /// One step of the index's changes alone: what changed here sent, then what came
    /// taken in.
    fn step(&self) {
        self.sync.step(&self.ix, &|_| {}).unwrap();
    }
}

fn hash_all(ix: &mut Index) {
    for (id, path) in ix.unhashed() {
        let f = ix.full(&path).unwrap();
        let m = std::fs::metadata(&f).unwrap();
        let sha = index::sha256_of(&f, 0).unwrap();
        ix.set_sha(&id, (m.len(), index::mtime_of(&m)), sha);
    }
}

fn make_set(ix: &mut Index, name: &str, items: &[&str]) -> String {
    let id = index::new_id();
    ix.sets.insert(
        id.clone(),
        Set {
            id: id.clone(),
            name: name.to_owned(),
            items: items.iter().map(|s| (*s).to_owned()).collect(),
            ..Default::default()
        },
    );
    ix.top_sets.push(id.clone());
    id
}

fn id_of(ix: &Index, path: &str) -> String {
    ix.by_path(path).unwrap().id.clone()
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        if e.file_type().unwrap().is_dir() {
            copy_dir(&e.path(), &to.join(e.file_name()));
        } else {
            std::fs::copy(e.path(), to.join(e.file_name())).unwrap();
        }
    }
}

/// A library's folder copied (restored at another campus) while the first goes on:
/// the copy notices its campus id in use, takes a new one, and each takes in the
/// other's changes from then on.
#[test]
fn a_copied_library_takes_a_new_campus_id() {
    let (la, lc, place) = (dir("copy-a"), dir("copy-c"), dir("copy-place"));
    std::fs::write(la.join("Welcome.mp4"), b"welcome").unwrap();
    std::fs::write(la.join("Outro.mp4"), b"outro").unwrap();
    let a = Campus::new(&la, "North", &place);
    let (w, o, top) = {
        let mut ix = a.ix.lock_ok();
        let (w, o) = (id_of(&ix, "Welcome.mp4"), id_of(&ix, "Outro.mp4"));
        let top = make_set(&mut ix, "Easter", &[&w, &o]);
        (w, o, top)
    };
    a.sync
        .link_with(&a.ix.lock_ok(), &top, Some(Mode::Both), Some(false))
        .unwrap();
    a.round();
    a.ix.lock_ok().save().unwrap();
    a.sync.save_state();
    copy_dir(&la, &lc);
    let c = Campus::new(&lc, "North", &place);
    let first = a.sync.state.lock_ok().campus.clone();
    assert_eq!(c.sync.state.lock_ok().campus, first);

    a.ix.lock_ok().items.get_mut(&w).unwrap().title = "From A".into();
    a.round();
    c.ix.lock_ok().items.get_mut(&o).unwrap().title = "From C".into();
    c.round();
    assert_eq!(a.sync.state.lock_ok().campus, first);
    assert_ne!(c.sync.state.lock_ok().campus, first);
    assert_eq!(c.ix.lock_ok().get(&w).unwrap().title, "From A");
    a.round();
    assert_eq!(a.ix.lock_ok().get(&o).unwrap().title, "From C");
    assert_eq!(a.ix.lock_ok().get(&w).unwrap().title, "From A");
    assert_eq!(c.ix.lock_ok().get(&o).unwrap().title, "From C");
}

/// A folder place's transfer under way ends when the library closes (its flag set),
/// leaving nothing half-copied in the place.
#[test]
fn a_folder_place_stops_at_closing() {
    let (place, local) = (dir("cancel-place"), dir("cancel-local"));
    let at: &Path = &place;
    std::fs::write(at.join("f"), vec![7u8; 3 << 20]).unwrap();
    let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let p = FolderPlace::new(at).cancelled_by(flag.clone());
    p.download("f", &local.join("f")).unwrap();
    assert_eq!(std::fs::metadata(local.join("f")).unwrap().len(), 3 << 20);
    flag.store(true, std::sync::atomic::Ordering::Relaxed);
    let e = p.download("f", &local.join("g")).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::Interrupted);
    let e = p.upload(&local.join("f"), "up/f").unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::Interrupted);
    assert!(std::fs::read_dir(at.join("up")).unwrap().next().is_none());
}

/// Changes from the place reach only what the synced set holds: an item or a set of
/// the library outside it is not merged away, deleted or changed by them.
#[test]
fn changes_reach_only_the_synced_set() {
    let (la, place) = (dir("reach-a"), dir("reach-place"));
    std::fs::write(la.join("Welcome.mp4"), b"welcome").unwrap();
    std::fs::write(la.join("Other.mp4"), b"other").unwrap();
    let a = Campus::new(&la, "North", &place);
    let (w, other, top, private) = {
        let mut ix = a.ix.lock_ok();
        let (w, other) = (id_of(&ix, "Welcome.mp4"), id_of(&ix, "Other.mp4"));
        let top = make_set(&mut ix, "Easter", &[&w]);
        let private = make_set(&mut ix, "Private", &[&other]);
        (w, other, top, private)
    };
    a.sync
        .link_with(&a.ix.lock_ok(), &top, Some(Mode::Both), Some(false))
        .unwrap();
    a.round();
    let forged = json!([
        {"k": "alias", "id": other, "from": other, "to": w},
        {"k": "set", "id": private, "now": {"name": "Changed", "items": []}},
        {"k": "set_gone", "id": private},
    ]);
    let place: &Path = &place;
    FolderPlace::new(place)
        .put(&batch_path(&top, "e000000000000001", 0), &encode(&forged))
        .unwrap();
    a.round();
    // (Read and passed: not merely not looked at.)
    assert_eq!(
        a.sync.state.lock_ok().links[&top]
            .read
            .get("e000000000000001"),
        Some(&0)
    );
    let ix = a.ix.lock_ok();
    assert!(ix.get(&other).is_some());
    assert_eq!(ix.sets[&private].name, "Private");
    assert_eq!(ix.sets[&private].items, vec![other.clone()]);
}

/// A recording in a synced set never leaves its campus, whatever the size limit: no
/// entry sent, none at the other campus, no bytes in the place, nothing to fetch; the
/// set's other items travel as ever, and one said to be a recording is passed over.
#[test]
fn a_recording_never_leaves_its_campus() {
    let (la, lb, place) = (dir("rec-a"), dir("rec-b"), dir("rec-place"));
    std::fs::write(la.join("Welcome.mp4"), b"welcome").unwrap();
    crate::recording::fake(&la, "Sunday", 480);
    let a = Campus::new(&la, "North", &place);
    let b = Campus::new(&lb, "South", &place);
    let (w, r, top) = {
        let mut ix = a.ix.lock_ok();
        ix.set_sync_max_mb(0).unwrap();
        let (w, r) = (id_of(&ix, "Welcome.mp4"), id_of(&ix, "Recordings/Sunday"));
        assert_eq!(ix.get(&r).unwrap().kind, crate::recording::KIND);
        let top = make_set(&mut ix, "Easter", &[&w, &r]);
        (w, r, top)
    };
    b.ix.lock_ok().set_sync_max_mb(0).unwrap();
    for c in [&a, &b] {
        c.sync
            .link_with(&c.ix.lock_ok(), &top, Some(Mode::Both), Some(false))
            .unwrap();
    }
    for _ in 0..2 {
        a.round();
        b.round();
    }
    {
        let ix = b.ix.lock_ok();
        assert!(ix.get(&w).is_some_and(|e| !e.away));
        assert!(ix.get(&r).is_none() && !ix.trash.contains_key(&r));
        assert!(!ix.items.values().any(|e| e.kind == crate::recording::KIND));
    }
    // Asked for or pinned there: nothing to fetch.
    assert_eq!(b.sync.fetch(&b.ix.lock_ok(), std::slice::from_ref(&r)), 0);
    b.sync
        .pins(
            &b.ix.lock_ok(),
            "show",
            "add",
            std::slice::from_ref(&r),
            &[],
            &BTreeMap::new(),
        )
        .unwrap();
    b.round();
    assert!(b.ix.lock_ok().get(&r).is_none());
    // In the place: the other item's bytes alone, and no entry for it in any change.
    let shas: Vec<String> = std::fs::read_dir(place.join(&top).join("f"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        shas,
        [a.ix.lock_ok().get(&w).unwrap().sha256.clone().unwrap()]
    );
    let mut items = Vec::new();
    for c in std::fs::read_dir(place.join(&top).join("c"))
        .unwrap()
        .flatten()
    {
        for f in std::fs::read_dir(c.path()).unwrap().flatten() {
            let bytes = std::fs::read(f.path()).unwrap();
            for rec in decode(&bytes)
                .and_then(|v| v.as_array().cloned())
                .unwrap_or_default()
            {
                if rec["k"] == "item" {
                    items.push(rec["id"].as_str().unwrap_or("").to_owned());
                }
            }
        }
    }
    assert!(items.contains(&w) && !items.contains(&r), "{items:?}");
    // A recording a forged change says comes is not taken in.
    let forged = json!([{"k": "item", "id": "00000000000000ab", "was": null,
            "now": {"size": 4, "sha256": null, "title": "", "tags": [], "kind": "recording"},
            "name": "Forged", "folder": "Easter"}]);
    FolderPlace::new(&*place)
        .put(&batch_path(&top, "e000000000000001", 0), &encode(&forged))
        .unwrap();
    b.round();
    assert!(b.ix.lock_ok().get("00000000000000ab").is_none());
}

/// A file in the library's exports in a synced set never leaves its campus: no entry,
/// no bytes, nothing to fetch or pin at the other; a change another campus says it
/// made to it is passed over. A set named `Exports` comes in at the other campus
/// beside the exports, its items travelling as ever.
#[test]
fn an_export_never_leaves_its_campus() {
    let (la, lb, place) = (dir("exp-a"), dir("exp-b"), dir("exp-place"));
    std::fs::write(la.join("Welcome.mp4"), b"welcome").unwrap();
    std::fs::write(la.join("Outro.mp4"), b"outro").unwrap();
    std::fs::create_dir_all(la.join("Exports/Sunday")).unwrap();
    std::fs::write(la.join("Exports/Sunday/main.wav"), b"the mix").unwrap();
    let a = Campus::new(&la, "North", &place);
    let b = Campus::new(&lb, "South", &place);
    let (w, x, o, top, named) = {
        let mut ix = a.ix.lock_ok();
        let w = id_of(&ix, "Welcome.mp4");
        let x = id_of(&ix, "Exports/Sunday/main.wav");
        let o = id_of(&ix, "Outro.mp4");
        assert!(ix.get(&x).unwrap().local_only());
        let top = make_set(&mut ix, "Easter", &[&w, &x]);
        let named = make_set(&mut ix, "Exports", &[&o]);
        (w, x, o, top, named)
    };
    for c in [&a, &b] {
        for s in [&top, &named] {
            c.sync
                .link_with(&c.ix.lock_ok(), s, Some(Mode::Both), Some(false))
                .unwrap();
        }
    }
    for _ in 0..2 {
        a.round();
        b.round();
    }
    {
        let ix = b.ix.lock_ok();
        assert!(ix.get(&w).is_some_and(|e| !e.away));
        assert!(ix.get(&x).is_none() && !ix.trash.contains_key(&x));
        // (Not in the exports there: it travels on.)
        let e = ix.get(&o).unwrap();
        assert!(
            e.path.starts_with("Exports (synced)/") && !e.local_only(),
            "{}",
            e.path
        );
    }
    assert_eq!(b.sync.fetch(&b.ix.lock_ok(), std::slice::from_ref(&x)), 0);
    b.sync
        .pins(
            &b.ix.lock_ok(),
            "show",
            "add",
            std::slice::from_ref(&x),
            &[],
            &BTreeMap::new(),
        )
        .unwrap();
    b.round();
    assert!(b.ix.lock_ok().get(&x).is_none());
    // In the place: the other item's bytes alone.
    let shas: Vec<String> = std::fs::read_dir(place.join(&top).join("f"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        shas,
        [a.ix.lock_ok().get(&w).unwrap().sha256.clone().unwrap()]
    );
    // A change to it said to come from another campus: passed over.
    let forged = json!([{"k": "item", "id": x, "was": null,
            "now": {"size": 4, "sha256": null, "title": "Forged", "tags": [], "kind": "sound"},
            "name": "main.wav", "folder": "Easter"}]);
    FolderPlace::new(&*place)
        .put(&batch_path(&top, "e000000000000001", 0), &encode(&forged))
        .unwrap();
    a.round();
    assert!(a.sync.choice(&x).is_none() && a.sync.item_state(&x).is_none());
    let ix = a.ix.lock_ok();
    let e = ix.get(&x).unwrap();
    assert!(e.title.is_empty() && e.path == "Exports/Sunday/main.wav");
}

/// A set sent from one campus arrives at another with its items' ids, entries first
/// and then their bytes; changes and deletes follow it, and marks travel.
#[test]
fn a_synced_set_arrives_with_the_same_ids() {
    let (la, lb, place) = (dir("a"), dir("b"), dir("place"));
    std::fs::write(la.join("Welcome.mp4"), b"welcome").unwrap();
    std::fs::write(la.join("Outro.mp4"), b"outro").unwrap();
    let a = Campus::new(&la, "North", &place);
    let b = Campus::new(&lb, "South", &place);
    let (w, o, top) = {
        let mut ix = a.ix.lock_ok();
        let (w, o) = (id_of(&ix, "Welcome.mp4"), id_of(&ix, "Outro.mp4"));
        let top = make_set(&mut ix, "Easter", &[&w, &o]);
        (w, o, top)
    };
    a.sync
        .link_with(&a.ix.lock_ok(), &top, Some(Mode::Both), Some(false))
        .unwrap();
    b.sync
        .link_with(&b.ix.lock_ok(), &top, Some(Mode::Both), Some(false))
        .unwrap();
    a.round();
    // The entries first: here, not yet with their files.
    b.sync.step(&b.ix, &|_| {}).unwrap();
    {
        let ix = b.ix.lock_ok();
        assert_eq!(ix.sets[&top].items, vec![w.clone(), o.clone()]);
        let e = ix.get(&w).unwrap();
        assert!(e.away);
        assert_eq!(e.path, "Easter/Welcome.mp4");
        assert_eq!(b.sync.item_state(&w).unwrap()["state"], "fetching");
    }
    b.sync.files_step(&b.ix, &|_| {}).unwrap();
    {
        let ix = b.ix.lock_ok();
        let e = ix.get(&w).unwrap();
        assert!(!e.away && b.sync.item_state(&w).is_none());
        assert_eq!(
            std::fs::read(lb.join("Easter/Welcome.mp4")).unwrap(),
            b"welcome"
        );
    }
    // A look at the folder takes the arrived files as they are.
    b.look();
    assert_eq!(id_of(&b.ix.lock_ok(), "Easter/Welcome.mp4"), w);
    b.round();
    a.round();
    assert_eq!(a.ix.lock_ok().items.len(), 2);

    // A title changed at one campus shows at the other.
    a.ix.lock_ok().items.get_mut(&w).unwrap().title = "Welcome!".into();
    a.round();
    b.round();
    assert_eq!(b.ix.lock_ok().get(&w).unwrap().title, "Welcome!");

    // Marks travel: a delete at the other campus is warned about them.
    b.ix.lock_ok()
        .mark("show", "add", std::slice::from_ref(&o))
        .unwrap();
    b.round();
    a.round();
    assert_eq!(a.ix.lock_ok().holders(&o), vec!["show@South".to_owned()]);
    b.ix.lock_ok()
        .mark("show", "remove", std::slice::from_ref(&o))
        .unwrap();
    b.round();
    a.round();
    assert!(a.ix.lock_ok().holders(&o).is_empty());

    // Deleted at one: in the trash at the other.
    a.ix.lock_ok().delete(&o, "x").unwrap();
    a.round();
    b.round();
    assert!(b.ix.lock_ok().get(&o).is_none());
    assert!(b.ix.lock_ok().trash().iter().any(|t| t.entry.id == o));
}

/// One campus publishes, the other takes: the taking campus's in-use marks still reach
/// the publishing one, and a delete from there never trashes an item held here.
#[test]
fn held_items_stay_and_marks_travel_one_way_links() {
    let (la, lb, place) = (dir("held-a"), dir("held-b"), dir("held-place"));
    std::fs::write(la.join("Welcome.mp4"), b"welcome").unwrap();
    std::fs::write(la.join("Outro.mp4"), b"outro").unwrap();
    let a = Campus::new(&la, "North", &place);
    let b = Campus::new(&lb, "South", &place);
    let (w, o, top) = {
        let mut ix = a.ix.lock_ok();
        let (w, o) = (id_of(&ix, "Welcome.mp4"), id_of(&ix, "Outro.mp4"));
        let top = make_set(&mut ix, "Easter", &[&w, &o]);
        (w, o, top)
    };
    a.sync
        .link_with(&a.ix.lock_ok(), &top, Some(Mode::Publish), Some(false))
        .unwrap();
    b.sync
        .link_with(&b.ix.lock_ok(), &top, Some(Mode::Take), Some(false))
        .unwrap();
    a.round();
    b.round();
    assert_eq!(b.ix.lock_ok().items.len(), 2);
    // Marks from the campus that only takes reach the one that publishes.
    b.ix.lock_ok()
        .mark("show", "add", std::slice::from_ref(&o))
        .unwrap();
    b.round();
    a.round();
    assert_eq!(a.ix.lock_ok().holders(&o), vec!["show@South".to_owned()]);
    // Deleted there before the mark here arrived: kept here while held.
    b.ix.lock_ok()
        .mark("show", "add", std::slice::from_ref(&w))
        .unwrap();
    a.ix.lock_ok().delete(&w, "x").unwrap();
    a.round();
    b.round();
    assert!(b.ix.lock_ok().get(&w).is_some(), "a held item was trashed");

    // In a set of this campus's own, or with a file of its own attached: kept too.
    b.ix.lock_ok()
        .mark("show", "remove", std::slice::from_ref(&o))
        .unwrap();
    b.round();
    a.round();
    let mine = make_set(&mut b.ix.lock_ok(), "Ours", &[&o]);
    a.ix.lock_ok().delete(&o, "x").unwrap();
    a.round();
    b.round();
    assert!(
        b.ix.lock_ok().get(&o).is_some(),
        "an item in a set here was trashed"
    );
    assert_eq!(b.ix.lock_ok().sets[&mine].items, vec![o.clone()]);
    std::fs::write(la.join("Third.mp4"), b"third").unwrap();
    a.look();
    let t = id_of(&a.ix.lock_ok(), "Third.mp4");
    a.ix.lock_ok()
        .sets
        .get_mut(&top)
        .unwrap()
        .items
        .push(t.clone());
    a.round();
    b.round();
    std::fs::write(lb.join("Third.srt"), b"subtitles").unwrap();
    b.look();
    {
        let mut ix = b.ix.lock_ok();
        let sub = id_of(&ix, "Third.srt");
        ix.items.get_mut(&sub).unwrap().attached_to = Some(t.clone());
    }
    a.ix.lock_ok().delete(&t, "x").unwrap();
    a.round();
    b.round();
    assert!(
        b.ix.lock_ok().get(&t).is_some(),
        "an item with a file attached here was trashed"
    );
}

/// Both campuses change one item before either sees the other's: nothing picked, a
/// choice at each; made at one, both agree.
#[test]
fn both_changed_is_a_choice() {
    let (la, lb, place) = (dir("both-a"), dir("both-b"), dir("both-place"));
    std::fs::write(la.join("Song.mp3"), b"song").unwrap();
    let a = Campus::new(&la, "North", &place);
    let b = Campus::new(&lb, "South", &place);
    let (s, top) = {
        let mut ix = a.ix.lock_ok();
        let s = id_of(&ix, "Song.mp3");
        (s.clone(), make_set(&mut ix, "Songs", &[&s]))
    };
    a.sync
        .link_with(&a.ix.lock_ok(), &top, Some(Mode::Both), Some(false))
        .unwrap();
    b.sync
        .link_with(&b.ix.lock_ok(), &top, Some(Mode::Both), Some(false))
        .unwrap();
    a.round();
    b.round();
    a.ix.lock_ok().items.get_mut(&s).unwrap().title = "North's".into();
    b.ix.lock_ok().items.get_mut(&s).unwrap().title = "South's".into();
    a.round();
    b.round();
    a.round();
    assert_eq!(a.sync.item_state(&s).unwrap()["state"], "needs_choice");
    assert_eq!(b.sync.item_state(&s).unwrap()["state"], "needs_choice");
    assert_eq!(a.ix.lock_ok().get(&s).unwrap().title, "North's");
    assert_eq!(b.ix.lock_ok().get(&s).unwrap().title, "South's");
    assert_eq!(a.sync.choice(&s).unwrap()["now"]["title"], "South's");

    a.sync.choose(&mut a.ix.lock_ok(), &s, true).unwrap();
    assert_eq!(a.ix.lock_ok().get(&s).unwrap().title, "South's");
    a.round();
    b.round();
    a.round();
    assert!(a.sync.item_state(&s).is_none() && b.sync.item_state(&s).is_none());
    assert_eq!(b.ix.lock_ok().get(&s).unwrap().title, "South's");
}

/// New bytes for an item at one campus replace the file at the other (put in place
/// whole); sets changed on both sides are merged.
#[test]
fn new_bytes_and_sets_changed_on_both_sides() {
    let (la, lb, place) = (dir("bytes-a"), dir("bytes-b"), dir("bytes-place"));
    std::fs::write(la.join("Loop.mp4"), b"loop one").unwrap();
    std::fs::write(la.join("Extra.mp4"), b"extra").unwrap();
    std::fs::write(lb.join("Local.mp4"), b"local").unwrap();
    let a = Campus::new(&la, "North", &place);
    let b = Campus::new(&lb, "South", &place);
    let (l, x, top) = {
        let mut ix = a.ix.lock_ok();
        let l = id_of(&ix, "Loop.mp4");
        let x = id_of(&ix, "Extra.mp4");
        (l.clone(), x, make_set(&mut ix, "Loops", &[&l]))
    };
    a.sync
        .link_with(&a.ix.lock_ok(), &top, Some(Mode::Both), Some(false))
        .unwrap();
    b.sync
        .link_with(&b.ix.lock_ok(), &top, Some(Mode::Both), Some(false))
        .unwrap();
    a.round();
    b.round();
    b.look();

    std::fs::write(la.join("Loop.mp4"), b"loop two, longer").unwrap();
    a.look();
    a.round();
    b.round();
    assert_eq!(
        std::fs::read(lb.join("Loops/Loop.mp4")).unwrap(),
        b"loop two, longer"
    );
    b.look();
    assert!(b.sync.item_state(&l).is_none());

    // Items added on both sides at once: both kept.
    let mine = id_of(&b.ix.lock_ok(), "Local.mp4");
    a.ix.lock_ok()
        .sets
        .get_mut(&top)
        .unwrap()
        .items
        .push(x.clone());
    b.ix.lock_ok()
        .sets
        .get_mut(&top)
        .unwrap()
        .items
        .push(mine.clone());
    a.round();
    b.round();
    a.round();
    b.round();
    // (In the same order at both: the order is the campus with the lower id's.)
    let got = a.ix.lock_ok().sets[&top].items.clone();
    assert_eq!(b.ix.lock_ok().sets[&top].items, got);
    let mut sorted = got.clone();
    sorted.sort();
    let mut want = vec![l.clone(), x.clone(), mine.clone()];
    want.sort();
    assert_eq!(sorted, want);
    assert_eq!(got[0], l);
    assert!(a.ix.lock_ok().get(&mine).is_some());
}

/// On-demand: items come as entries only; a pinned set's and one asked for are
/// fetched.
#[test]
fn on_demand_fetches_only_what_is_pinned_or_asked_for() {
    let (la, lb, place) = (dir("od-a"), dir("od-b"), dir("od-place"));
    for n in ["One", "Two", "Three"] {
        std::fs::write(la.join(format!("{n}.mp4")), n.as_bytes()).unwrap();
    }
    let a = Campus::new(&la, "North", &place);
    let b = Campus::new(&lb, "South", &place);
    let (one, two, three, top, sub) = {
        let mut ix = a.ix.lock_ok();
        let (one, two, three) = (
            id_of(&ix, "One.mp4"),
            id_of(&ix, "Two.mp4"),
            id_of(&ix, "Three.mp4"),
        );
        let top = make_set(&mut ix, "All", &[&one]);
        let sub = make_set(&mut ix, "Sub", &[&two]);
        ix.top_sets.retain(|t| *t != sub);
        ix.sets.get_mut(&sub).unwrap().parent = Some(top.clone());
        ix.sets.get_mut(&top).unwrap().children.push(sub.clone());
        ix.sets.get_mut(&top).unwrap().items.push(three.clone());
        (one, two, three, top, sub)
    };
    a.sync
        .link_with(&a.ix.lock_ok(), &top, Some(Mode::Publish), Some(false))
        .unwrap();
    b.sync.set_options(None, None, None, Some(true)).unwrap();
    b.sync
        .link_with(&b.ix.lock_ok(), &top, Some(Mode::Take), Some(false))
        .unwrap();
    a.round();
    b.round();
    {
        let ix = b.ix.lock_ok();
        assert!([&one, &two, &three].iter().all(|i| ix.get(i).unwrap().away));
        assert_eq!(b.sync.space(&ix)["not_local"], 3);
    }
    let ix = b.ix.lock_ok();
    assert_eq!(
        b.sync
            .pins(
                &ix,
                "show",
                "set",
                &[],
                std::slice::from_ref(&sub),
                &BTreeMap::new()
            )
            .unwrap(),
        1
    );
    assert!(
        b.sync
            .pins(&ix, "show", "nope", &[], &[], &BTreeMap::new())
            .is_err()
    );
    assert_eq!(b.sync.fetch(&ix, std::slice::from_ref(&three)), 1);
    drop(ix);
    b.round();
    let ix = b.ix.lock_ok();
    assert!(ix.get(&one).unwrap().away);
    assert!(!ix.get(&two).unwrap().away && !ix.get(&three).unwrap().away);
    assert_eq!(b.sync.space(&ix)["not_local"], 1);
    assert_eq!(b.sync.space(&ix)["pinned"], 1);
}

/// On-demand, kinds of entry pinned in a set: the files of its entries of those kinds
/// come (in the sets under it too), not its media items nor its other entries; the
/// pins read back, are taken away again, and a kind that isn't one is refused.
#[test]
fn pins_by_entry_kind_keep_only_those_entries_files() {
    let (la, lb, place) = (dir("kinds-a"), dir("kinds-b"), dir("kinds-place"));
    for n in ["Media", "Song", "Slide", "Media2", "Song2"] {
        std::fs::write(la.join(format!("{n}.mp4")), n.as_bytes()).unwrap();
    }
    let a = Campus::new(&la, "North", &place);
    let b = Campus::new(&lb, "South", &place);
    let entry = |id: &str, kind: &str, item: &str| index::SetEntry {
        id: id.into(),
        kind: kind.into(),
        name: id.into(),
        item: Some(item.to_owned()),
        rev: 1,
        ..Default::default()
    };
    let (ids, top) = {
        let mut ix = a.ix.lock_ok();
        let ids: Vec<String> = ["Media", "Song", "Slide", "Media2", "Song2"]
            .iter()
            .map(|n| id_of(&ix, &format!("{n}.mp4")))
            .collect();
        let top = make_set(&mut ix, "Sunday", &[&ids[0]]);
        let sub = make_set(&mut ix, "Evening", &[&ids[3]]);
        ix.top_sets.retain(|t| *t != sub);
        ix.sets.get_mut(&sub).unwrap().parent = Some(top.clone());
        let s = ix.sets.get_mut(&top).unwrap();
        s.children.push(sub.clone());
        s.entries.insert(
            "00000000000000c1".into(),
            entry("00000000000000c1", "song", &ids[1]),
        );
        s.entries.insert(
            "00000000000000c2".into(),
            entry("00000000000000c2", "slide", &ids[2]),
        );
        s.settle();
        let s = ix.sets.get_mut(&sub).unwrap();
        s.entries.insert(
            "00000000000000c3".into(),
            entry("00000000000000c3", "song", &ids[4]),
        );
        s.settle();
        (ids, top)
    };
    a.sync
        .link_with(&a.ix.lock_ok(), &top, Some(Mode::Publish), Some(false))
        .unwrap();
    b.sync.set_options(None, None, None, Some(true)).unwrap();
    b.sync
        .link_with(&b.ix.lock_ok(), &top, Some(Mode::Take), Some(false))
        .unwrap();
    a.round();
    b.round();
    assert!(ids.iter().all(|i| b.ix.lock_ok().get(i).unwrap().away));
    let kinds = |k: &[&str]| -> BTreeMap<String, Vec<String>> {
        BTreeMap::from([(top.clone(), k.iter().map(|x| (*x).to_owned()).collect())])
    };
    {
        let ix = b.ix.lock_ok();
        assert!(
            b.sync
                .pins(&ix, "show", "set", &[], &[], &kinds(&["Not A Kind"]))
                .is_err()
        );
        assert_eq!(
            b.sync
                .pins(&ix, "show", "set", &[], &[], &kinds(&["song"]))
                .unwrap(),
            1
        );
        // (The same kind again: still one pin.)
        assert_eq!(
            b.sync
                .pins(&ix, "show", "add", &[], &[], &kinds(&["song"]))
                .unwrap(),
            1
        );
    }
    b.round();
    {
        let ix = b.ix.lock_ok();
        let here = |i: usize| !ix.get(&ids[i]).unwrap().away;
        assert!(here(1) && here(4), "the songs' files came");
        assert!(
            !here(0) && !here(2) && !here(3),
            "only the songs' files come"
        );
        assert_eq!(b.sync.space(&ix)["pinned"], 2);
    }
    let p = b.sync.pinned("show");
    assert_eq!(p["count"], 1);
    assert_eq!(p["kinds"][&top], json!(["song"]));
    assert_eq!(p["ids"], json!([]));
    assert_eq!(b.sync.pinned("nobody")["count"], 0);
    // Kept through a restart of the sync.
    let back = SetSync::open(&lb, "South");
    assert_eq!(back.pinned("show"), p);
    // Taken away: all of the set's kinds when none is named.
    let ix = b.ix.lock_ok();
    assert_eq!(
        b.sync
            .pins(&ix, "show", "remove", &[], &[], &kinds(&[]))
            .unwrap(),
        0
    );
    assert_eq!(b.sync.pinned("show")["kinds"], json!({}));
}

/// A sync state written before kinds of entry could be pinned loads, its pins as they
/// were; one with kinds keeps them through a write and a read.
#[test]
fn an_older_sync_state_loads() {
    let d = dir("old-state");
    std::fs::create_dir_all(d.join(META_DIR)).unwrap();
    let old = json!({"campus": "00000000000000aa", "name": "North", "on_demand": true,
            "pins": {"show": {"ids": ["00000000000000a1"], "sets": ["00000000000000b1"]}},
            "wanted": [], "links": {}});
    std::fs::write(d.join(META_DIR).join(STATE_FILE), old.to_string()).unwrap();
    let s = SetSync::open(&d, "North");
    assert_eq!(
        s.pinned("show"),
        json!({"count": 2, "ids": ["00000000000000a1"], "sets": ["00000000000000b1"],
                "kinds": {}})
    );
    assert_eq!(s.status()["campus"], "00000000000000aa");
    let mut st = State::from_json(&old);
    st.pins.get_mut("show").unwrap().kinds.insert(
        "00000000000000b1".into(),
        BTreeSet::from(["song".to_owned(), "slide".to_owned()]),
    );
    assert_eq!(State::from_json(&st.to_json()).pins, st.pins);
}

/// Per set, `passes` counts the passes finished and `to_send`/`pending` say whether a
/// change made here waits for one: none before the first pass, a change here until
/// the pass that sends it.
#[test]
fn pending_and_passes_move() {
    let (_la, _lb, _p, a, b, [w, _o, top]) = pair("pending", [true, true]);
    let at = |c: &Campus| {
        let seq = c.ix.lock_ok().seq();
        c.sync.status_at(seq)["sets"][0].clone()
    };
    let before = at(&a);
    assert_eq!(before["to_send"], false, "{before}");
    assert_eq!(before["pending"], 0);
    let passes = before["passes"].as_u64().unwrap();
    assert!(passes > 0);
    a.ix.lock_ok().set_info(&w, "Changed", &[]).unwrap();
    let now = at(&a);
    assert_eq!(now["to_send"], true, "{now}");
    assert!(now["pending"].as_u64().unwrap() >= 1);
    a.step();
    let after = at(&a);
    assert_eq!(after["to_send"], false, "{after}");
    assert_eq!(after["passes"].as_u64().unwrap(), passes + 1);
    // (What came in at the other campus: one more pass there, then nothing to send.)
    b.step();
    assert_eq!(b.ix.lock_ok().get(&w).unwrap().title, "Changed");
    b.step();
    assert_eq!(at(&b)["to_send"], false);
    // The link changed: pending until its next pass.
    a.sync
        .link_with(&a.ix.lock_ok(), &top, Some(Mode::Both), None)
        .unwrap();
    assert_eq!(at(&a)["to_send"], true);
    a.step();
    assert_eq!(at(&a)["to_send"], false);
}

/// Two campuses move the same set at once, each under another set: after the merge
/// it is under one parent at both, listed by that parent only.
#[test]
fn a_set_moved_at_two_campuses_ends_under_one_parent() {
    let (_la, _lb, _p, a, b, [_w, _o, top]) = pair("two-parents", [true, true]);
    let (p2, p3, x) = {
        let mut ix = a.ix.lock_ok();
        let mut under = |name: &str| {
            let id = make_set(&mut ix, name, &[]);
            ix.top_sets.retain(|t| *t != id);
            ix.sets.get_mut(&id).unwrap().parent = Some(top.clone());
            ix.sets.get_mut(&top).unwrap().children.push(id.clone());
            id
        };
        (under("Two"), under("Three"), under("Moved"))
    };
    both(&a, &b);
    assert_eq!(
        b.ix.lock_ok().sets[&x].parent.as_deref(),
        Some(top.as_str())
    );
    let move_to = |c: &Campus, to: &str| {
        let mut ix = c.ix.lock_ok();
        ix.sets.get_mut(&top).unwrap().children.retain(|s| *s != x);
        ix.sets.get_mut(to).unwrap().children.push(x.clone());
        ix.sets.get_mut(&x).unwrap().parent = Some(to.to_owned());
    };
    move_to(&a, &p2);
    move_to(&b, &p3);
    both(&a, &b);
    let mut parents = Vec::new();
    for c in [&a, &b] {
        let ix = c.ix.lock_ok();
        let at = ix.sets[&x].parent.clone().unwrap();
        assert!(at == p2 || at == p3, "{at}");
        let listing: Vec<&String> = ix
            .sets
            .values()
            .filter(|s| s.children.contains(&x))
            .map(|s| &s.id)
            .collect();
        assert_eq!(listing, vec![&at], "listed under its parent only");
        assert!(!ix.top_sets.contains(&x));
        parents.push(at);
    }
    assert_eq!(parents[0], parents[1], "the same parent at both");
    // Settled: nothing more to send at either.
    both(&a, &b);
    for c in [&a, &b] {
        let seq = c.ix.lock_ok().seq();
        assert_eq!(c.sync.status_at(seq)["sets"][0]["to_send"], false);
    }
}

/// Moves the sync refuses: a synced top-level set under another set, a set of a
/// synced tree out of it. A move inside the tree, and one into it from outside, are
/// allowed and travel.
#[test]
fn moves_of_synced_sets() {
    let (_la, _lb, _p, a, b, [_w, _o, top]) = pair("moves", [true, true]);
    let (p2, p3, x, other) = {
        let mut ix = a.ix.lock_ok();
        let mut under = |name: &str| {
            let id = make_set(&mut ix, name, &[]);
            ix.top_sets.retain(|t| *t != id);
            ix.sets.get_mut(&id).unwrap().parent = Some(top.clone());
            ix.sets.get_mut(&top).unwrap().children.push(id.clone());
            id
        };
        let (p2, p3, x) = (under("Two"), under("Three"), under("Moved"));
        (p2, p3, x, make_set(&mut ix, "Elsewhere", &[]))
    };
    both(&a, &b);
    {
        let ix = a.ix.lock_ok();
        let e = a
            .sync
            .may_move(&ix, &top, Some(other.as_str()))
            .unwrap_err();
        assert!(
            e.contains("synced with other campuses as a top-level set"),
            "{e}"
        );
        assert!(e.contains("stop its sync first"), "{e}");
        let e = a.sync.may_move(&ix, &x, None).unwrap_err();
        assert!(
            e.contains("\"Moved\" is part of the synced set \"Easter\""),
            "{e}"
        );
        assert!(a.sync.may_move(&ix, &x, Some(other.as_str())).is_err());
        assert!(a.sync.may_move(&ix, &top, None).is_ok(), "where it is");
        assert!(a.sync.may_move(&ix, &x, Some(p3.as_str())).is_ok());
        assert!(a.sync.may_move(&ix, &other, Some(p2.as_str())).is_ok());
        assert!(a.sync.may_move(&ix, &p2, Some(top.as_str())).is_ok());
    }
    // Inside the tree, and into it from outside: both travel.
    {
        let mut ix = a.ix.lock_ok();
        ix.sets.get_mut(&top).unwrap().children.retain(|s| *s != x);
        ix.sets.get_mut(&p3).unwrap().children.push(x.clone());
        ix.sets.get_mut(&x).unwrap().parent = Some(p3.clone());
        ix.top_sets.retain(|t| *t != other);
        ix.sets.get_mut(&p2).unwrap().children.push(other.clone());
        ix.sets.get_mut(&other).unwrap().parent = Some(p2.clone());
    }
    both(&a, &b);
    let ix = b.ix.lock_ok();
    assert_eq!(ix.sets[&x].parent.as_deref(), Some(p3.as_str()));
    assert_eq!(ix.sets[&p3].children, vec![x.clone()]);
    assert!(!ix.sets[&top].children.contains(&x));
    assert_eq!(ix.sets[&other].name, "Elsewhere");
    assert_eq!(ix.sets[&other].parent.as_deref(), Some(p2.as_str()));
    assert_eq!(ix.sets[&p2].children, vec![other.clone()]);
    assert!(!ix.top_sets.contains(&other));
}

/// On-demand, room is made from unpinned files not used lately, least recently used
/// first; never a pinned or held one.
#[test]
fn unpinned_files_are_let_go_of_for_room() {
    let (la, lb, place) = (dir("go-a"), dir("go-b"), dir("go-place"));
    for n in ["Old", "Older", "Pinned", "Held"] {
        std::fs::write(la.join(format!("{n}.mp4")), n.as_bytes()).unwrap();
    }
    let a = Campus::new(&la, "North", &place);
    let b = Campus::new(&lb, "South", &place);
    let top = {
        let mut ix = a.ix.lock_ok();
        let ids: Vec<String> = ["Old", "Older", "Pinned", "Held"]
            .iter()
            .map(|n| id_of(&ix, &format!("{n}.mp4")))
            .collect();
        let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        make_set(&mut ix, "All", &refs)
    };
    a.sync
        .link_with(&a.ix.lock_ok(), &top, Some(Mode::Publish), Some(false))
        .unwrap();
    b.sync
        .link_with(&b.ix.lock_ok(), &top, Some(Mode::Take), Some(false))
        .unwrap();
    a.round();
    b.round();
    b.sync.set_options(None, None, None, Some(true)).unwrap();
    let mut ix = b.ix.lock_ok();
    let id = |n: &str| id_of(&ix, &format!("All/{n}.mp4"));
    let (old, older, pinned, held) = (id("Old"), id("Older"), id("Pinned"), id("Held"));
    b.sync
        .pins(
            &ix,
            "show",
            "set",
            std::slice::from_ref(&pinned),
            &[],
            &BTreeMap::new(),
        )
        .unwrap();
    ix.mark("player", "add", std::slice::from_ref(&held))
        .unwrap();
    let long_ago = idn_common::epoch::secs() - 90 * 86_400;
    for (i, at) in [
        (&old, long_ago + 10),
        (&older, long_ago),
        (&pinned, 0),
        (&held, 0),
    ] {
        let e = ix.items.get_mut(i).unwrap();
        (e.used, e.added) = (at, at);
    }
    // Room for one: the least recently used goes.
    let gone = std::cell::Cell::new(0);
    let st = b.sync.state.lock_ok().clone();
    let enough = || gone.get() >= 1;
    let n = let_go(&mut ix, &st, &|| {
        let e = enough();
        gone.set(gone.get() + 1);
        e
    });
    assert_eq!(n, 1);
    assert!(ix.get(&older).unwrap().away && !lb.join("All/Older.mp4").exists());
    assert!(!ix.get(&old).unwrap().away);
    // As much as it takes: never the pinned or the held one.
    assert_eq!(let_go(&mut ix, &st, &|| false), 1);
    assert!(ix.get(&old).unwrap().away);
    assert!(!ix.get(&pinned).unwrap().away && !ix.get(&held).unwrap().away);
}

/// On-demand, files let go of when asked: used lately or not, never a pinned or held
/// one, nor one the place hasn't got (each counted as kept); a set asked for must be
/// synced; a library keeping a full copy refuses. One let go of comes back when asked
/// for.
#[test]
fn files_are_let_go_of_on_request() {
    let (la, lb, place) = (dir("ask-a"), dir("ask-b"), dir("ask-place"));
    for n in ["Fresh", "Pinned", "Held"] {
        std::fs::write(la.join(format!("{n}.mp4")), n.as_bytes()).unwrap();
    }
    let a = Campus::new(&la, "North", &place);
    let b = Campus::new(&lb, "South", &place);
    let top = {
        let mut ix = a.ix.lock_ok();
        let ids: Vec<String> = ["Fresh", "Pinned", "Held"]
            .iter()
            .map(|n| id_of(&ix, &format!("{n}.mp4")))
            .collect();
        let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        make_set(&mut ix, "All", &refs)
    };
    a.sync
        .link_with(&a.ix.lock_ok(), &top, Some(Mode::Publish), Some(false))
        .unwrap();
    b.sync
        .link_with(&b.ix.lock_ok(), &top, Some(Mode::Take), Some(false))
        .unwrap();
    a.round();
    b.round();
    // Not on demand: a full copy, nothing let go of.
    let e = b
        .sync
        .let_go_here(&mut b.ix.lock_ok(), &[], None)
        .unwrap_err();
    assert_eq!(e, "the library keeps a full copy");
    b.sync.set_options(None, None, None, Some(true)).unwrap();
    // One more here, in the set but never in the place.
    std::fs::write(lb.join("All/Local.mp4"), b"local").unwrap();
    b.look();
    let mut ix = b.ix.lock_ok();
    let id = |n: &str| id_of(&ix, &format!("All/{n}.mp4"));
    let (fresh, pinned, held, local) = (id("Fresh"), id("Pinned"), id("Held"), id("Local"));
    ix.sets.get_mut(&top).unwrap().items.push(local.clone());
    b.sync
        .pins(
            &ix,
            "show",
            "set",
            std::slice::from_ref(&pinned),
            &[],
            &BTreeMap::new(),
        )
        .unwrap();
    ix.mark("player", "add", std::slice::from_ref(&held))
        .unwrap();
    // Used just now: let go of all the same.
    let now = idn_common::epoch::secs();
    for i in [&fresh, &pinned, &held, &local] {
        let e = ix.items.get_mut(i).unwrap();
        (e.used, e.added) = (now, now);
    }
    assert!(b.sync.let_go_here(&mut ix, &[], Some("nope")).is_err());
    let r = b.sync.let_go_here(&mut ix, &[], Some(&top)).unwrap();
    assert_eq!(
        r,
        json!({"files": 1, "bytes": "Fresh".len(), "kept": 3}),
        "{r}"
    );
    assert!(ix.get(&fresh).unwrap().away && !lb.join("All/Fresh.mp4").exists());
    for i in [&pinned, &held, &local] {
        assert!(!ix.get(i).unwrap().away, "{i}");
    }
    // Asked again: nothing more to let go of.
    let r = b
        .sync
        .let_go_here(&mut ix, std::slice::from_ref(&fresh), None)
        .unwrap();
    assert_eq!(r, json!({"files": 0, "bytes": 0, "kept": 0}));
    // Asked for: it comes back.
    assert_eq!(b.sync.fetch(&ix, std::slice::from_ref(&fresh)), 1);
    drop(ix);
    b.round();
    assert!(!b.ix.lock_ok().get(&fresh).unwrap().away);
    assert_eq!(std::fs::read(lb.join("All/Fresh.mp4")).unwrap(), b"Fresh");
}

/// Each synced set says when this campus last finished a pass of it, and each other
/// campus when it was last at the place (its own clock) and when something new of it
/// was last read here. Only that last is kept through a restart; a pass with nothing
/// new writes nothing to the state.
#[test]
fn last_pass_seen_and_news_are_said() {
    let (la, lb, place) = (dir("times-a"), dir("times-b"), dir("times-place"));
    std::fs::write(la.join("A.mp4"), b"a").unwrap();
    let a = Campus::new(&la, "North", &place);
    let b = Campus::new(&lb, "South", &place);
    let top = {
        let mut ix = a.ix.lock_ok();
        let i = id_of(&ix, "A.mp4");
        make_set(&mut ix, "Shared", &[&i])
    };
    a.sync
        .link_with(&a.ix.lock_ok(), &top, Some(Mode::Both), Some(false))
        .unwrap();
    assert!(a.sync.status()["sets"][0]["last_pass"].is_null());
    b.sync
        .link_with(&b.ix.lock_ok(), &top, Some(Mode::Both), Some(false))
        .unwrap();
    let start = now_ms();
    both(&a, &b);
    let near_now = |v: &Value| v.as_u64().is_some_and(|t| t >= start && t <= now_ms());
    for (c, other) in [(&a, "South"), (&b, "North")] {
        let st = c.sync.status();
        let set = &st["sets"][0];
        assert!(near_now(&set["last_pass"]), "{set}");
        let far = &set["campuses"][0];
        assert_eq!(far["name"], other);
        assert!(near_now(&far["last_news"]), "{far}");
        assert!(near_now(&far["last_seen"]), "{far}");
    }
    assert!(place.join(&top).join("c").read_dir().unwrap().all(|c| {
        let c = c.unwrap().path();
        std::fs::read_to_string(c.join("seen"))
            .unwrap()
            .parse::<u64>()
            .is_ok()
    }));
    // Nothing new: the state file stays as it was.
    let file = lb.join(META_DIR).join(STATE_FILE);
    let before = std::fs::read(&file).unwrap();
    b.sync.step(&b.ix, &|_| {}).unwrap();
    assert_eq!(std::fs::read(&file).unwrap(), before);
    // Started again: when news last came is kept, the rest said again once known.
    let news = b.sync.status()["sets"][0]["campuses"][0]["last_news"].clone();
    drop(b);
    let again = SetSync::open(&lb, "South");
    let st = again.status();
    let set = &st["sets"][0];
    assert!(set["last_pass"].is_null(), "{set}");
    assert_eq!(set["campuses"][0]["last_news"], news);
    assert!(set["campuses"][0]["last_seen"].is_null(), "{set}");
    // A state kept before these were: loads, nothing known yet.
    let mut links = Map::new();
    links.insert(
        top.clone(),
        json!({"mode": "both", "next": 3, "far": {"c2": {"name": "West"}}}),
    );
    let old = json!({"campus": "c1", "name": "East", "links": links});
    let st = State::from_json(&old);
    let l = &st.links[&top];
    assert!(l.news.is_empty() && l.seen.is_empty() && l.last_pass.is_none());
    assert_eq!((l.next, l.far["c2"]["name"].as_str()), (3, Some("West")));
}

/// A file over the size limit travels as an entry only: not copied to the place nor to
/// the other campus on its own; asked for there, the campus that has it sends it. A
/// campus without a limit asks for every file it waits for.
#[test]
fn files_over_the_size_limit_travel_as_entries() {
    let (la, lb, place) = (dir("big-a"), dir("big-b"), dir("big-place"));
    std::fs::write(la.join("Small.mp4"), b"small").unwrap();
    std::fs::write(la.join("Big.mp4"), vec![1u8; 3 << 19]).unwrap();
    let a = Campus::new(&la, "North", &place);
    let b = Campus::new(&lb, "South", &place);
    for c in [&a, &b] {
        c.ix.lock_ok().set_sync_max_mb(1).unwrap();
    }
    let (small, big, top) = {
        let mut ix = a.ix.lock_ok();
        let (small, big) = (id_of(&ix, "Small.mp4"), id_of(&ix, "Big.mp4"));
        let top = make_set(&mut ix, "Shared", &[&small, &big]);
        (small, big, top)
    };
    let sha = a.ix.lock_ok().get(&big).unwrap().sha256.clone().unwrap();
    let in_place = |sha: &str| place.join(&top).join("f").join(sha).is_file();
    a.sync
        .link_with(&a.ix.lock_ok(), &top, Some(Mode::Publish), Some(false))
        .unwrap();
    b.sync
        .link_with(&b.ix.lock_ok(), &top, Some(Mode::Take), Some(false))
        .unwrap();
    for _ in 0..2 {
        a.round();
        b.round();
    }
    {
        let ix = b.ix.lock_ok();
        assert!(!ix.get(&small).unwrap().away);
        let e = ix.get(&big).unwrap();
        assert!(e.away && ix.too_big_to_sync(e.size));
        assert_eq!(e.size, 3 << 19);
        assert!(b.sync.item_state(&big).is_none(), "fetched on its own");
        assert_eq!(b.sync.space(&ix)["not_local"], 1);
    }
    assert!(!in_place(&sha) && !lb.join("Shared/Big.mp4").exists());

    // Asked for: the campus that has it sends it, then it comes.
    assert_eq!(b.sync.fetch(&b.ix.lock_ok(), std::slice::from_ref(&big)), 1);
    b.round();
    assert!(!in_place(&sha));
    a.round();
    assert!(in_place(&sha));
    b.round();
    assert!(!b.ix.lock_ok().get(&big).unwrap().away);
    assert_eq!(
        std::fs::read(lb.join("Shared/Big.mp4")).unwrap().len(),
        3 << 19
    );
    assert!(b.sync.state.lock_ok().links[&top].missing.is_empty());

    // No limit at the campus that takes: it waits for the file, asks, and it comes.
    b.ix.lock_ok().set_sync_max_mb(0).unwrap();
    std::fs::write(la.join("Later.mp4"), vec![2u8; 3 << 19]).unwrap();
    a.look();
    let later = id_of(&a.ix.lock_ok(), "Later.mp4");
    a.ix.lock_ok()
        .sets
        .get_mut(&top)
        .unwrap()
        .items
        .push(later.clone());
    a.round();
    b.round();
    assert_eq!(b.sync.item_state(&later).unwrap()["state"], "fetching");
    a.round();
    b.round();
    assert!(!b.ix.lock_ok().get(&later).unwrap().away);
}

/// The limit is the taking campus's own: raised, the next pass copies what it now
/// allows; lowered, copies already made stay; 0 is none.
#[test]
fn the_size_limit_raised_lowered_and_none() {
    let (la, lb, place) = (dir("lim-a"), dir("lim-b"), dir("lim-place"));
    std::fs::write(la.join("Mid.mp4"), vec![1u8; 3 << 19]).unwrap();
    std::fs::write(la.join("Large.mp4"), vec![2u8; 3 << 20]).unwrap();
    let a = Campus::new(&la, "North", &place);
    let b = Campus::new(&lb, "South", &place);
    b.ix.lock_ok().set_sync_max_mb(1).unwrap();
    let (mid, large, top) = {
        let mut ix = a.ix.lock_ok();
        let (mid, large) = (id_of(&ix, "Mid.mp4"), id_of(&ix, "Large.mp4"));
        let top = make_set(&mut ix, "Shared", &[&mid, &large]);
        (mid, large, top)
    };
    a.sync
        .link_with(&a.ix.lock_ok(), &top, Some(Mode::Publish), Some(false))
        .unwrap();
    b.sync
        .link_with(&b.ix.lock_ok(), &top, Some(Mode::Take), Some(false))
        .unwrap();
    a.round();
    b.round();
    let away = |id: &str| b.ix.lock_ok().get(id).unwrap().away;
    assert!(away(&mid) && away(&large));

    b.ix.lock_ok().set_sync_max_mb(2).unwrap();
    b.round();
    assert!(!away(&mid) && away(&large));

    b.ix.lock_ok().set_sync_max_mb(1).unwrap();
    b.round();
    assert!(!away(&mid) && lb.join("Shared/Mid.mp4").is_file());
    assert!(b.sync.item_state(&mid).is_none());

    b.ix.lock_ok().set_sync_max_mb(0).unwrap();
    b.round();
    assert!(!away(&mid) && !away(&large));
}

/// The state lasts through a restart; a set only taken that isn't here yet comes.
#[test]
fn state_is_kept_and_a_taken_set_comes() {
    let (la, lb, place) = (dir("keep-a"), dir("keep-b"), dir("keep-place"));
    std::fs::write(la.join("A.mp4"), b"a").unwrap();
    let a = Campus::new(&la, "North", &place);
    let top = {
        let mut ix = a.ix.lock_ok();
        let i = id_of(&ix, "A.mp4");
        make_set(&mut ix, "Shared", &[&i])
    };
    a.sync
        .link_with(&a.ix.lock_ok(), &top, Some(Mode::Publish), Some(false))
        .unwrap();
    a.round();
    let b = Campus::new(&lb, "South", &place);
    let a_campus = a.sync.status()["campus"].clone();
    let p = b.sync.in_place().unwrap();
    assert_eq!(p[0]["name"], "Shared");
    // The campuses by name, read from the place for a set not synced here.
    assert_eq!(
        p[0]["campuses"],
        json!([{"id": a_campus.clone(), "name": "North"}])
    );
    assert!(
        b.sync
            .link(&b.ix.lock_ok(), "nope", Some(Mode::Take))
            .is_err()
    );
    b.sync
        .link_with(&b.ix.lock_ok(), &top, Some(Mode::Take), Some(false))
        .unwrap();
    b.round();
    assert_eq!(b.ix.lock_ok().top_sets, vec![top.clone()]);
    let campus = b.sync.status()["campus"].clone();
    // Synced here: the other campus as this one knows it, and this one here.
    let p = b.sync.in_place().unwrap();
    let campuses = p[0]["campuses"].as_array().unwrap();
    assert_eq!(campuses.len(), 2, "{campuses:?}");
    assert!(campuses.contains(&json!({"id": a_campus, "name": "North"})));
    assert!(campuses.contains(&json!({"id": campus.clone(), "name": "South", "here": true})));
    drop(b);
    let again = SetSync::open(&lb, "x");
    let st = again.status();
    assert_eq!(st["campus"], campus);
    assert_eq!(st["name"], "South");
    assert_eq!(st["sets"][0]["mode"], "take");
    assert_eq!(st["sets"][0]["campuses"][0]["name"], "North");
}

const E1: &str = "00000000000000e1";
const E2: &str = "00000000000000e2";
const E3: &str = "00000000000000e3";
const F1: &str = "00000000000000f1";
const F2: &str = "00000000000000f2";
const M1: &str = "0000000000000a01";

fn entry(id: &str, name: &str) -> Value {
    json!({"id": id, "kind": "playlist", "name": name})
}

/// A set as sync carries it: entries, folders and a layout.
fn rich(entries: &[Value], folders: &[(&str, &str)], layout: Value, at: u64) -> Value {
    let e: Map<String, Value> = entries
        .iter()
        .map(|e| (e["id"].as_str().unwrap().to_owned(), e.clone()))
        .collect();
    let f: Map<String, Value> = folders
        .iter()
        .map(|(id, name)| {
            (
                (*id).to_owned(),
                json!({"id": id, "name": name, "parent": null}),
            )
        })
        .collect();
    json!({"name": "Sunday", "parent": null, "holder": null, "items": [M1],
            "children": [], "rights": null, "entries": e, "folders": f, "layout": layout,
            "layout_at": at})
}

/// An entry only one campus changed is as that campus has it; one both changed is
/// kept twice, the second right after the first and saying whose second it is, the
/// same whichever campus merges; one a campus took away that the other changed stays.
#[test]
fn entries_changed_at_two_campuses_are_both_kept() {
    let base = rich(
        &[entry(E1, "One"), entry(E2, "Two"), entry(E3, "Three")],
        &[],
        json!({"": [E1, M1, E2, E3]}),
        10,
    );
    let mine = rich(
        &[
            entry(E1, "One here"),
            entry(E2, "Two here"),
            entry(E3, "Three"),
        ],
        &[],
        json!({"": [E1, M1, E2, E3]}),
        10,
    );
    let theirs = rich(
        &[entry(E1, "One"), entry(E2, "Two there")],
        &[],
        json!({"": [E1, M1, E2]}),
        10,
    );
    let got = merge_sets(&base, &mine, &theirs);
    // Changed here only: as here. Taken away there, untouched here: gone.
    assert_eq!(got["entries"][E1]["name"], "One here");
    assert!(got["entries"].get(E3).is_none());
    // Changed at both: theirs under its id, this one's as its second.
    assert_eq!(got["entries"][E2]["name"], "Two there");
    let second = got["entries"]
        .as_object()
        .unwrap()
        .iter()
        .find(|(_, e)| e["conflict_of"] == E2)
        .map(|(id, e)| (id.clone(), e.clone()))
        .expect("the second");
    assert_eq!(second.1["name"], "Two here");
    assert_eq!(second.1["id"], second.0.as_str());
    assert!(index::is_id(&second.0));
    assert_eq!(got["layout"][""], json!([E1, M1, E2, second.0]));
    // The same second at the campus that merges the other way round, and taken a
    // second time nothing more is made.
    let (again, _) = merge_entries(&base, &mine, &theirs);
    assert!(again.contains_key(&second.0));
    assert_eq!(merge_sets(&got, &got, &got)["entries"], got["entries"]);
    // Taken away here, changed there: stays as changed.
    let gone_here = rich(&[entry(E1, "One")], &[], json!({"": [E1, M1]}), 10);
    let got = merge_sets(&base, &gone_here, &theirs);
    assert_eq!(got["entries"][E2]["name"], "Two there");
    assert!(
        got["entries"]
            .as_object()
            .unwrap()
            .values()
            .all(|e| e["conflict_of"].is_null())
    );
}

/// [`rich`] with when each thing was put where it is and each list's order given:
/// `at` for all but those in `placed` and `ordered`.
fn timed(
    entries: &[Value],
    folders: &[(&str, &str)],
    layout: Value,
    at: u64,
    placed: Value,
    ordered: Value,
) -> Value {
    let mut v = rich(entries, folders, layout, at);
    let lists = lists(&v);
    let mut p: Map<String, Value> = lists
        .values()
        .flatten()
        .map(|id| (id.clone(), json!(at)))
        .collect();
    let mut o: Map<String, Value> = lists.keys().map(|l| (l.clone(), json!(at))).collect();
    p.extend(placed.as_object().cloned().unwrap_or_default());
    o.extend(ordered.as_object().cloned().unwrap_or_default());
    let newest = p.values().chain(o.values()).filter_map(Value::as_u64).max();
    v["layout_at"] = json!(newest.unwrap_or(at).max(at));
    v["placed"] = Value::Object(p);
    v["ordered"] = Value::Object(o);
    v
}

/// Where a thing is merges by the thing: a move into a folder at one campus holds
/// through a newer order from the other; the same thing moved at both goes where it
/// was put last; each list's order is the one given last; a folder taken away stays
/// away unless the other side gave it something since; two moves that would put a
/// folder under itself: the older undone. The same whichever campus merges.
#[test]
fn where_a_thing_is_merges_by_the_thing() {
    let es = [entry(E1, "One"), entry(E2, "Two")];
    let fs = [(F1, "Songs")];
    let none = || json!({});
    let base = timed(
        &es,
        &fs,
        json!({"": [F1, M1, E1, E2], F1: []}),
        10,
        none(),
        none(),
    );
    // Here: an entry moved into the folder. There, later: the top's order given.
    let mine = timed(
        &es,
        &fs,
        json!({"": [F1, M1, E2], F1: [E1]}),
        10,
        json!({E1: 20}),
        none(),
    );
    let theirs = timed(
        &es,
        &fs,
        json!({"": [E2, E1, M1, F1], F1: []}),
        10,
        none(),
        json!({"": 30}),
    );
    for got in [
        merge_sets(&base, &mine, &theirs),
        merge_sets(&base, &theirs, &mine),
    ] {
        assert_eq!(got["layout"], json!({"": [E2, M1, F1], F1: [E1]}));
        assert_eq!(got["placed"][E1], 20);
        assert_eq!(got["ordered"][""], 30);
        assert_eq!(got["layout_at"], 30);
        assert_eq!(got["folders"][F1]["name"], "Songs");
    }
    // The same entry moved at both: where it was put last.
    let fs2 = [(F1, "Songs"), (F2, "Readings")];
    let base2 = timed(
        &es,
        &fs2,
        json!({"": [F1, F2, M1, E1, E2], F1: [], F2: []}),
        10,
        none(),
        none(),
    );
    let a = timed(
        &es,
        &fs2,
        json!({"": [F1, F2, M1, E2], F1: [E1], F2: []}),
        10,
        json!({E1: 20}),
        none(),
    );
    let b = timed(
        &es,
        &fs2,
        json!({"": [F1, F2, M1, E2], F1: [], F2: [E1]}),
        10,
        json!({E1: 25}),
        none(),
    );
    for got in [merge_sets(&base2, &a, &b), merge_sets(&base2, &b, &a)] {
        assert_eq!(got["layout"][F2], json!([E1]));
        assert_eq!(got["layout"][F1], json!([]));
    }
    // A folder taken away there (what it held moved up), while here it was given an
    // entry: kept, with that entry; what the other side moved up stays up.
    let held = timed(
        &es,
        &fs,
        json!({"": [F1, M1, E2], F1: [E1]}),
        10,
        none(),
        none(),
    );
    let given = timed(
        &es,
        &fs,
        json!({"": [F1, M1], F1: [E1, E2]}),
        10,
        json!({E2: 20}),
        none(),
    );
    let away = timed(
        &es,
        &[],
        json!({"": [E1, M1, E2]}),
        10,
        json!({E1: 30}),
        json!({"": 30}),
    );
    for got in [
        merge_sets(&held, &given, &away),
        merge_sets(&held, &away, &given),
    ] {
        assert_eq!(got["layout"], json!({"": [E1, M1, F1], F1: [E2]}));
    }
    // Untouched here: it stays away, and what it held is where the other side put it.
    let got = merge_sets(&held, &held, &away);
    assert_eq!(got["folders"], json!({}));
    assert_eq!(got["layout"], json!({"": [E1, M1, E2]}));
    // Each folder put under the other: the older move undone.
    let under = |f: &str, into: &str, at: u64| {
        let mut l = json!({"": [M1, E1, E2], F1: [], F2: []});
        l[into] = json!([f]);
        let top = if f == F1 { F2 } else { F1 };
        l[""] = json!([top, M1, E1, E2]);
        timed(&es, &fs2, l, 10, json!({f: at}), none())
    };
    let flat = timed(
        &es,
        &fs2,
        json!({"": [F1, F2, M1, E1, E2], F1: [], F2: []}),
        10,
        none(),
        none(),
    );
    let (a, b) = (under(F1, F2, 20), under(F2, F1, 30));
    for got in [merge_sets(&flat, &a, &b), merge_sets(&flat, &b, &a)] {
        assert_eq!(got["layout"][F1], json!([F2]));
        assert_eq!(got["layout"][F2], json!([]));
        assert!(strs(&got["layout"][""]).contains(&F1.to_owned()));
        assert_eq!(got["folders"][F2]["parent"], F1);
    }
    // What one side made while the other gave an order: kept, after what was ordered.
    let more = [entry(E1, "One"), entry(E2, "Two"), entry(E3, "Three")];
    let made = timed(
        &more,
        &fs,
        json!({"": [F1, M1, E1, E2, E3], F1: []}),
        10,
        json!({E3: 20}),
        none(),
    );
    let turned = timed(
        &es,
        &fs,
        json!({"": [E2, E1, M1, F1], F1: []}),
        10,
        none(),
        json!({"": 30}),
    );
    for got in [
        merge_sets(&base, &made, &turned),
        merge_sets(&base, &turned, &made),
    ] {
        assert_eq!(got["layout"][""], json!([E2, E1, M1, F1, E3]));
    }
    // A set of media items alone merges as it always did: no layout made for it.
    let plain = |items: Value| {
        json!({"name": "P", "parent": null, "holder": null,
            "items": items, "children": [], "rights": null})
    };
    let got = merge_sets(
        &plain(json!([M1])),
        &plain(json!([M1, E1])),
        &plain(json!([M1])),
    );
    assert_eq!(got, plain(json!([M1, E1])));
}

/// A choice between an entry kept twice travels: the entry as chosen, its second
/// gone; of two choices the newer holds.
#[test]
fn a_choice_for_an_entry_kept_twice_travels() {
    let second = "00000000000000e9";
    let mut s = entry(second, "Two here");
    s["conflict_of"] = json!(E2);
    let base = rich(
        &[entry(E2, "Two there"), s],
        &[],
        json!({"": [E2, second, M1]}),
        10,
    );
    let chose = |name: &str, at: u64| {
        let mut e = entry(E2, name);
        e["chosen_at"] = json!(at);
        rich(&[e], &[], json!({"": [E2, M1]}), 10)
    };
    // Chosen at one campus only: as chosen, at both.
    let got = merge_sets(&base, &chose("Two here", 20), &base);
    assert_eq!(got["entries"][E2]["name"], "Two here");
    assert!(got["entries"].get(second).is_none());
    assert_eq!(got["layout"][""], json!([E2, M1]));
    // Chosen at both, each its way: the newer choice, and no second again.
    let (a, b) = (chose("Two here", 20), chose("Two there", 30));
    for got in [merge_sets(&base, &a, &b), merge_sets(&base, &b, &a)] {
        assert_eq!(got["entries"][E2]["name"], "Two there");
        assert_eq!(got["entries"].as_object().unwrap().len(), 1);
    }
}

/// A set's entries, folders and layout travel with it, an entry's item as an item
/// of the set does; an entry changed at both campuses is kept twice at both, the
/// same; a folder's newest order holds at both, what the other campus made put at
/// its end, and the campus whose order was dropped is told.
#[test]
fn entries_folders_and_layout_between_campuses() {
    let (la, lb, place) = (dir("rich-a"), dir("rich-b"), dir("rich-place"));
    std::fs::write(la.join("Loop.mp4"), b"loop").unwrap();
    std::fs::write(la.join("Deck.bin"), b"a presentation").unwrap();
    let a = Campus::new(&la, "North", &place);
    let b = Campus::new(&lb, "South", &place);
    let entry = |id: &str, name: &str, item: Option<&str>| index::SetEntry {
        id: id.to_owned(),
        kind: "presentation".to_owned(),
        name: name.to_owned(),
        item: item.map(str::to_owned),
        rev: 1,
        ..Default::default()
    };
    let (l, deck, top) = {
        let mut ix = a.ix.lock_ok();
        let l = id_of(&ix, "Loop.mp4");
        let deck = id_of(&ix, "Deck.bin");
        let top = make_set(&mut ix, "Sunday", &[&l]);
        let s = ix.sets.get_mut(&top).unwrap();
        s.entries
            .insert(E1.into(), entry(E1, "Welcome", Some(&deck)));
        s.entries.insert(E2.into(), entry(E2, "Songs", None));
        s.folders.insert(
            F1.into(),
            index::SetFolder {
                id: F1.into(),
                name: "First half".into(),
                parent: None,
                ..Default::default()
            },
        );
        s.layout = [
            (String::new(), vec![F1.to_owned(), l.clone()]),
            (F1.to_owned(), vec![E1.to_owned(), E2.to_owned()]),
        ]
        .into();
        s.layout_at = 100;
        s.settle();
        (l, deck, top)
    };
    for c in [&a, &b] {
        c.sync
            .link_with(&c.ix.lock_ok(), &top, Some(Mode::Both), Some(false))
            .unwrap();
    }
    let rounds = || {
        for _ in 0..3 {
            a.round();
            b.round();
        }
    };
    rounds();
    {
        let ix = b.ix.lock_ok();
        let s = &ix.sets[&top];
        assert_eq!(s.entries[E1].name, "Welcome");
        assert_eq!(s.entries[E1].item.as_deref(), Some(deck.as_str()));
        assert_eq!(s.folders[F1].name, "First half");
        assert_eq!(s.layout[""], [F1.to_owned(), l.clone()]);
        assert_eq!(s.layout[F1], [E1, E2]);
        assert_eq!(s.items, std::slice::from_ref(&l));
        // The entry's content came as an item of the set does.
        assert!(ix.get(&deck).is_some());
    }
    assert_eq!(
        std::fs::read(lb.join("Sunday/Deck.bin")).unwrap(),
        b"a presentation"
    );
    // Nothing more to say on either side: the sets are agreed.
    let agreed = |c: &Campus| set_json(&c.ix.lock_ok().sets[&top]);
    assert_eq!(agreed(&a), agreed(&b));

    // The same entry renamed at both, each its own way.
    a.ix.lock_ok()
        .sets
        .get_mut(&top)
        .unwrap()
        .entries
        .get_mut(E1)
        .unwrap()
        .name = "Welcome (north)".into();
    b.ix.lock_ok()
        .sets
        .get_mut(&top)
        .unwrap()
        .entries
        .get_mut(E1)
        .unwrap()
        .name = "Welcome (south)".into();
    rounds();
    assert_eq!(agreed(&a), agreed(&b));
    let second = {
        let ix = a.ix.lock_ok();
        let s = &ix.sets[&top];
        let second = s
            .entries
            .values()
            .find(|e| e.conflict_of.as_deref() == Some(E1))
            .expect("kept twice")
            .clone();
        let names = [s.entries[E1].name.as_str(), second.name.as_str()];
        assert!(names.contains(&"Welcome (north)") && names.contains(&"Welcome (south)"));
        // Right after the first, in its folder.
        assert_eq!(s.layout[F1], [E1, second.id.as_str(), E2]);
        second.id
    };
    // Said at each campus, for whoever picks.
    for c in [&a, &b] {
        let (changes, _, _) = c.ix.lock_ok().changes(0);
        assert!(
            changes.iter().any(
                |x| x
                    .detail
                    .as_ref()
                    .is_some_and(|d| d["conflicts"][0]["id"] == json!(second)
                        && d["conflicts"][0]["conflict_of"].is_string()
                        && d["added"][0]["id"] == json!(second)
                        && d["added"][0]["rev"].is_u64())
            ),
            "no conflict said"
        );
    }
    // The second holds the change of the campus with the higher id, and says so, by
    // name, at each campus.
    let campus = |c: &Campus| c.sync.state.lock_ok().campus.clone();
    let (hi, hi_name) = if campus(&a) > campus(&b) {
        (campus(&a), "North")
    } else {
        (campus(&b), "South")
    };
    for c in [&a, &b] {
        let ix = c.ix.lock_ok();
        let e = &ix.sets[&top].entries[&second];
        assert_eq!(e.name, format!("Welcome ({})", hi_name.to_lowercase()));
        assert_eq!(
            ix.entry_json(e)["conflict_by"],
            // (`at` null: entries made without a time of change.)
            json!({"campus": hi, "name": hi_name, "at": null})
        );
        assert!(
            ix.entry_json(&ix.sets[&top].entries[E1])
                .get("conflict_by")
                .is_none()
        );
    }

    // South turns the folder's order round; North, earlier, adds an entry to it
    // and gives its order too.
    {
        let mut ix = a.ix.lock_ok();
        let s = ix.sets.get_mut(&top).unwrap();
        s.entries.insert(E3.into(), entry(E3, "Reading", None));
        s.layout.get_mut(F1).unwrap().insert(0, E3.to_owned());
        s.settle();
        s.set_placed(E3, 200);
        s.set_ordered(F1, 200);
    }
    {
        let mut ix = b.ix.lock_ok();
        let s = ix.sets.get_mut(&top).unwrap();
        s.layout.get_mut(F1).unwrap().reverse();
        s.settle();
        s.set_ordered(F1, 300);
    }
    rounds();
    assert_eq!(agreed(&a), agreed(&b));
    {
        let ix = a.ix.lock_ok();
        let s = &ix.sets[&top];
        // South's order of the folder, North's new entry at its end.
        assert_eq!(s.layout[F1], [E2, second.as_str(), E1, E3]);
        assert_eq!(s.layout_at, 300);
        // North, whose order of that folder was dropped, is told whose holds.
        let (changes, _, _) = ix.changes(0);
        let told = changes
            .iter()
            .filter_map(|x| x.detail.as_ref())
            .find(|d| d["what"] == "layout" && !d["replaced"].is_null())
            .expect("the dropped layout said");
        assert_eq!(
            told["replaced"],
            json!({"at": 200, "by": {"campus": campus(&b), "name": "South"}, "folder": F1})
        );
    }
    // South's own layout held: nothing dropped there.
    let (changes, _, _) = b.ix.lock_ok().changes(0);
    assert!(
        !changes
            .iter()
            .filter_map(|x| x.detail.as_ref())
            .any(|d| !d["replaced"].is_null())
    );
}
/// A set another campus changed tells what changed, as a change made here does:
/// the entries added, removed and changed, the things put in another list, the lists
/// ordered anew and the folders changed, each before the set's `synced`. A pass that
/// changes nothing here tells nothing.
#[test]
fn a_set_changed_elsewhere_tells_what_changed() {
    const E4: &str = "00000000000000e4";
    let (_la, _lb, _p, a, b, top) = folder_pair("told", [false, false]);
    let entry = |id: &str, name: &str| index::SetEntry {
        id: id.to_owned(),
        kind: "song".to_owned(),
        name: name.to_owned(),
        rev: 1,
        ..Default::default()
    };
    let l = {
        let mut ix = a.ix.lock_ok();
        let l = id_of(&ix, "Loop.mp4");
        // (A third entry in the folder first.)
        let s = ix.sets.get_mut(&top).unwrap();
        let was = s.layout.clone();
        s.entries.insert(E3.into(), entry(E3, "Reading"));
        s.layout.get_mut(F1).unwrap().push(E3.to_owned());
        let t = s.time_now();
        s.stamp_since(&was, t);
        s.settle();
        l
    };
    both(&a, &b);
    assert_eq!(b.ix.lock_ok().sets[&top].layout[F1], [E1, E2, E3]);
    assert_eq!(
        b.ix.lock_ok().sets[&top].layout[""],
        [F1.to_owned(), l.clone()]
    );

    // North renames E2, adds E4, deletes E1, moves E3 to the top, turns the top's
    // order round and renames the folder.
    let mark = |c: &Campus| c.ix.lock_ok().seq();
    let from_b = mark(&b);
    {
        let mut ix = a.ix.lock_ok();
        let s = ix.sets.get_mut(&top).unwrap();
        let was = s.layout.clone();
        s.entries.get_mut(E2).unwrap().name = "Songs (new)".into();
        s.entries.insert(E4.into(), entry(E4, "Prayer"));
        s.entries.remove(E1);
        s.layout.insert(F1.to_owned(), vec![E2.to_owned()]);
        s.layout.insert(
            String::new(),
            vec![l.clone(), F1.to_owned(), E4.to_owned(), E3.to_owned()],
        );
        let t = s.time_now();
        let f = s.folders.get_mut(F1).unwrap();
        f.name = "Opening".into();
        f.changed = t;
        s.stamp_since(&was, t);
        s.settle();
    }
    both(&a, &b);
    {
        let ix = b.ix.lock_ok();
        let s = &ix.sets[&top];
        assert_eq!(
            s.layout[""],
            [l.clone(), F1.to_owned(), E4.to_owned(), E3.to_owned()]
        );
        assert_eq!(s.folders[F1].name, "Opening");
    }
    let told = |c: &Campus, since: u64| -> Vec<Value> {
        let (changes, _, _) = c.ix.lock_ok().changes(since);
        changes
            .into_iter()
            .filter(|x| x.kind == "set_changed" && x.id == top)
            .filter_map(|x| x.detail)
            .collect()
    };
    let ev = told(&b, from_b);
    let whats: Vec<&str> = ev.iter().filter_map(|d| d["what"].as_str()).collect();
    assert_eq!(whats.last(), Some(&"synced"), "{ev:?}");
    // Each told before a `synced`.
    let last_synced = whats.iter().rposition(|w| *w == "synced").unwrap();
    assert!(
        whats
            .iter()
            .enumerate()
            .all(|(i, w)| !matches!(*w, "entries" | "layout") || i < last_synced),
        "{ev:?}"
    );
    let ids = |what: &str, k: &str, sub: Option<&str>| -> BTreeSet<String> {
        ev.iter()
            .filter(|d| d["what"] == what)
            .flat_map(|d| {
                let v = match sub {
                    Some(f) => &d[f][k],
                    None => &d[k],
                };
                v.as_array().cloned().unwrap_or_default()
            })
            .filter_map(|x| x.as_str().or(x["id"].as_str()).map(str::to_owned))
            .collect()
    };
    let set = |ids: &[&str]| -> BTreeSet<String> { ids.iter().map(|i| (*i).to_owned()).collect() };
    assert_eq!(ids("entries", "added", None), set(&[E4]), "{ev:?}");
    assert_eq!(ids("entries", "removed", None), set(&[E1]), "{ev:?}");
    assert_eq!(ids("entries", "changed", None), set(&[E2]), "{ev:?}");
    assert_eq!(ids("layout", "moved", None), set(&[E3]), "{ev:?}");
    assert_eq!(ids("layout", "ordered", None), set(&[""]), "{ev:?}");
    assert_eq!(
        ids("layout", "changed", Some("folders")),
        set(&[F1]),
        "{ev:?}"
    );
    assert!(ids("layout", "added", Some("folders")).is_empty(), "{ev:?}");
    assert!(
        ids("layout", "removed", Some("folders")).is_empty(),
        "{ev:?}"
    );
    // An entry changed says its new `rev`.
    let changed = ev
        .iter()
        .find(|d| d["what"] == "entries")
        .map(|d| d["changed"][0]["rev"].clone());
    assert_eq!(
        changed,
        Some(json!(b.ix.lock_ok().sets[&top].entries[E2].rev))
    );

    // Nothing changed: nothing told.
    let (from_a, from_b) = (mark(&a), mark(&b));
    both(&a, &b);
    assert!(told(&a, from_a).is_empty() && told(&b, from_b).is_empty());
}

/// Two campuses syncing `Easter` with `Welcome.mp4` and `Outro.mp4`, deletes as
/// `local` says at each: the campuses, the items' ids, the set's.
fn pair(t: &str, local: [bool; 2]) -> (TempDir, TempDir, TempDir, Campus, Campus, [String; 3]) {
    let (la, lb, place) = (
        dir(&format!("{t}-a")),
        dir(&format!("{t}-b")),
        dir(&format!("{t}-place")),
    );
    std::fs::write(la.join("Welcome.mp4"), b"welcome").unwrap();
    std::fs::write(la.join("Outro.mp4"), b"outro").unwrap();
    let a = Campus::new(&la, "North", &place);
    let b = Campus::new(&lb, "South", &place);
    let (w, o, top) = {
        let mut ix = a.ix.lock_ok();
        let (w, o) = (id_of(&ix, "Welcome.mp4"), id_of(&ix, "Outro.mp4"));
        let top = make_set(&mut ix, "Easter", &[&w, &o]);
        (w, o, top)
    };
    for (c, local) in [(&a, local[0]), (&b, local[1])] {
        c.sync
            .link_with(&c.ix.lock_ok(), &top, Some(Mode::Both), Some(local))
            .unwrap();
    }
    both(&a, &b);
    (la, lb, place, a, b, [w, o, top])
}

fn both(a: &Campus, b: &Campus) {
    for _ in 0..3 {
        a.round();
        b.round();
    }
}

/// Deletes staying local at both campuses: an item deleted at one stays at the
/// other, which is told; the other's later change does not bring it back; put back
/// from the trash, it comes as the other has it now.
#[test]
fn a_delete_stays_at_its_campus() {
    let (_la, lb, _p, a, b, [w, o, top]) = pair("local", [true, true]);
    assert_eq!(a.sync.status()["sets"][0]["deletes"], "local");
    a.ix.lock_ok().delete(&o, "x").unwrap();
    both(&a, &b);
    {
        let ix = b.ix.lock_ok();
        assert!(ix.get(&o).is_some() && ix.trash().is_empty());
        assert_eq!(ix.sets[&top].items, vec![w.clone(), o.clone()]);
        assert!(lb.join("Easter/Outro.mp4").exists());
    }
    let g = b.sync.gone_at(&o).expect("told");
    assert_eq!(g[0]["name"], "North");
    assert!(
        b.sync.item_state(&o).is_none(),
        "neither failed nor a choice"
    );
    assert_eq!(b.sync.status()["sets"][0]["gone_elsewhere"], 1);
    let left = a.sync.left(&top).unwrap();
    assert_eq!(
        (left.len(), &left[0]["id"], &left[0]["what"]),
        (1, &json!(o), &json!("item"))
    );
    assert_eq!(left[0]["name"], "Outro.mp4");

    // Changed where it stayed: not back where it was deleted.
    b.ix.lock_ok().items.get_mut(&o).unwrap().title = "The end".into();
    both(&a, &b);
    assert!(a.ix.lock_ok().get(&o).is_none());
    assert!(b.sync.item_state(&o).is_none());

    // Put back from the trash: as the other campus has it now, and said there.
    a.ix.lock_ok().restore(&o).unwrap();
    both(&a, &b);
    assert_eq!(a.ix.lock_ok().get(&o).unwrap().title, "The end");
    assert!(a.sync.left(&top).unwrap().is_empty());
    assert!(b.sync.gone_at(&o).is_none());
    // And synced again from then on.
    a.ix.lock_ok().items.get_mut(&o).unwrap().title = "Goodbye".into();
    both(&a, &b);
    assert_eq!(b.ix.lock_ok().get(&o).unwrap().title, "Goodbye");
    assert!(b.sync.item_state(&o).is_none());
}

/// Deletes staying local: a media item taken out of a set at one campus stays in
/// the set at the other, and is shared as an item as before; taken again, it is in
/// the set again where the other has it; taken out for every campus, it leaves the
/// set at both.
#[test]
fn an_item_taken_out_of_a_set_is_out_at_its_campus_only() {
    let (_la, _lb, _p, a, b, [w, o, top]) = pair("out-here", [true, true]);
    let take_out = |c: &Campus| {
        let mut ix = c.ix.lock_ok();
        ix.sets.get_mut(&top).unwrap().items.retain(|i| *i != o);
    };
    let items = |c: &Campus| c.ix.lock_ok().sets[&top].items.clone();
    take_out(&a);
    both(&a, &b);
    assert_eq!(items(&a), vec![w.clone()]);
    assert_eq!(items(&b), vec![w.clone(), o.clone()]);
    assert!(b.sync.gone_at(&o).is_none(), "the item itself is at both");
    let left = a.sync.left(&top).unwrap();
    assert_eq!(left.len(), 1, "{left:?}");
    assert_eq!(left[0]["what"], "set_item");
    assert_eq!(left[0]["name"], "Outro.mp4");
    let key = left[0]["id"].as_str().unwrap().to_owned();

    // The other campus's change of the set does not bring it back; the item's own
    // changes still travel, both ways.
    {
        let mut ix = b.ix.lock_ok();
        ix.sets.get_mut(&top).unwrap().items.reverse();
        ix.items.get_mut(&o).unwrap().title = "The end".into();
    }
    both(&a, &b);
    assert_eq!(items(&a), vec![w.clone()]);
    assert_eq!(items(&b), vec![o.clone(), w.clone()]);
    assert_eq!(a.ix.lock_ok().get(&o).unwrap().title, "The end");
    a.ix.lock_ok().items.get_mut(&o).unwrap().title = "Goodbye".into();
    both(&a, &b);
    assert_eq!(b.ix.lock_ok().get(&o).unwrap().title, "Goodbye");
    assert!(a.sync.item_state(&o).is_none() && b.sync.item_state(&o).is_none());
    assert_eq!(a.sync.left(&top).unwrap().len(), 1);

    // Taken again: in the set where the other campus has it now.
    let n = a.sync.rejoin(&mut a.ix.lock_ok(), &top, &[key]).unwrap();
    assert_eq!(n, 1);
    both(&a, &b);
    assert_eq!(items(&a), vec![o.clone(), w.clone()]);
    assert_eq!(items(&b), vec![o.clone(), w.clone()]);
    assert!(a.sync.left(&top).unwrap().is_empty());

    // Taken out for every campus: out of the set at both.
    a.sync.everywhere(&[out_key(&top, &o)]);
    take_out(&a);
    both(&a, &b);
    assert_eq!(items(&a), vec![w.clone()]);
    assert_eq!(items(&b), vec![w.clone()]);
    assert!(a.sync.left(&top).unwrap().is_empty());
    assert!(b.ix.lock_ok().get(&o).is_some(), "only out of the set");
}

/// The same in a set with folders and entries: the item keeps its place in the
/// other campus's layout, that campus's later changes come without it, and putting
/// it into the set again by hand ends it.
#[test]
fn an_item_taken_out_of_a_laid_out_set_keeps_its_place_elsewhere() {
    let (_la, _lb, _p, a, b, top) = folder_pair("out-layout", [true, true]);
    let l = id_of(&a.ix.lock_ok(), "Loop.mp4");
    let top_list = |c: &Campus| c.ix.lock_ok().sets[&top].layout[""].clone();
    {
        let mut ix = a.ix.lock_ok();
        let s = ix.sets.get_mut(&top).unwrap();
        s.items.clear();
        s.settle();
    }
    both(&a, &b);
    assert_eq!(top_list(&a), vec![F1.to_owned()]);
    assert_eq!(top_list(&b), vec![F1.to_owned(), l.clone()]);
    assert_eq!(b.ix.lock_ok().sets[&top].items, vec![l.clone()]);
    assert_eq!(a.sync.left(&top).unwrap().len(), 1);

    // A change made where it stayed comes without it.
    {
        let mut ix = b.ix.lock_ok();
        let e = ix.sets.get_mut(&top).unwrap().entries.get_mut(E1).unwrap();
        e.name = "Hello".into();
        e.rev += 1;
    }
    both(&a, &b);
    assert_eq!(a.ix.lock_ok().sets[&top].entries[E1].name, "Hello");
    assert!(a.ix.lock_ok().sets[&top].items.is_empty());
    assert_eq!(top_list(&a), vec![F1.to_owned()]);
    assert_eq!(top_list(&b), vec![F1.to_owned(), l.clone()]);

    // Put into the set again by hand: nothing kept of it, and shared as it is.
    {
        let mut ix = a.ix.lock_ok();
        let s = ix.sets.get_mut(&top).unwrap();
        s.items.push(l.clone());
        s.layout
            .entry(String::new())
            .or_default()
            .insert(0, l.clone());
        s.settle();
    }
    both(&a, &b);
    assert!(a.sync.left(&top).unwrap().is_empty());
    assert_eq!(top_list(&a), vec![l.clone(), F1.to_owned()]);
    assert_eq!(top_list(&b), top_list(&a));
}

/// Two campuses with a set of two entries in a folder and one media item beside
/// it, synced with deletes as `local` says at each.
fn folder_pair(t: &str, local: [bool; 2]) -> (TempDir, TempDir, TempDir, Campus, Campus, String) {
    let (la, lb, place) = (
        dir(&format!("{t}-a")),
        dir(&format!("{t}-b")),
        dir(&format!("{t}-place")),
    );
    std::fs::write(la.join("Loop.mp4"), b"loop").unwrap();
    let a = Campus::new(&la, "North", &place);
    let b = Campus::new(&lb, "South", &place);
    let entry = |id: &str, name: &str| index::SetEntry {
        id: id.to_owned(),
        kind: "song".to_owned(),
        name: name.to_owned(),
        rev: 1,
        ..Default::default()
    };
    let top = {
        let mut ix = a.ix.lock_ok();
        let l = id_of(&ix, "Loop.mp4");
        let top = make_set(&mut ix, "Sunday", &[&l]);
        let s = ix.sets.get_mut(&top).unwrap();
        s.entries.insert(E1.into(), entry(E1, "Welcome"));
        s.entries.insert(E2.into(), entry(E2, "Songs"));
        s.folders.insert(
            F1.into(),
            index::SetFolder {
                id: F1.into(),
                name: "First half".into(),
                ..Default::default()
            },
        );
        s.layout = [
            (String::new(), vec![F1.to_owned(), l]),
            (F1.to_owned(), vec![E1.to_owned(), E2.to_owned()]),
        ]
        .into();
        s.layout_at = 100;
        s.settle();
        top
    };
    for (c, local) in [(&a, local[0]), (&b, local[1])] {
        c.sync
            .link_with(&c.ix.lock_ok(), &top, Some(Mode::Both), Some(local))
            .unwrap();
    }
    both(&a, &b);
    assert_eq!(b.ix.lock_ok().sets[&top].layout[F1], [E1, E2]);
    (la, lb, place, a, b, top)
}

/// Folder `f` of set `top` deleted as the library deletes one: what it holds a level
/// up, in its place.
fn delete_folder(c: &Campus, top: &str, f: &str) {
    let mut ix = c.ix.lock_ok();
    let s = ix.sets.get_mut(top).unwrap();
    let was = s.layout.clone();
    let held = s.layout.remove(f).unwrap_or_default();
    s.folders.remove(f);
    let root = s.layout.entry(String::new()).or_default();
    let at = root.iter().position(|x| x == f).unwrap();
    root.splice(at..=at, held);
    let t = s.time_now();
    s.stamp_since(&was, t);
    s.settle();
}

/// An entry changed at both campuses and kept twice is settled by a choice made at
/// either, whichever content it takes: one entry at both, the second gone, also
/// where deletes stay at their campus.
#[test]
fn a_choice_made_by_request_settles_the_pair_at_both() {
    for n in 0..32 {
        let take = if n % 2 == 0 { "theirs" } else { "mine" };
        let at_b = n % 4 < 2;
        // (Settled by two rounds first, or chosen as soon as the pair is there;
        // the name changed, or the program's data.)
        let (rounds, data) = (1 + (n / 4) % 2, n % 16 >= 8);
        // (With something deleted at one campus before, and kept at the other.)
        let before = n >= 16;
        let (_la, _lb, _p, a, b, top) = folder_pair(&format!("choose-{n}"), [true, true]);
        if before {
            {
                let mut ix = a.ix.lock_ok();
                let s = ix.sets.get_mut(&top).unwrap();
                s.entries.remove(E2);
                s.settle();
            }
            both(&a, &b);
            assert!(b.ix.lock_ok().sets[&top].entries.contains_key(E2));
        }
        for (c, name) in [(&a, "North's"), (&b, "South's")] {
            let mut ix = c.ix.lock_ok();
            let e = ix.sets.get_mut(&top).unwrap().entries.get_mut(E1).unwrap();
            if data {
                e.data = Some(json!({ "key": name }));
            } else {
                e.name = name.into();
            }
            e.rev += 1;
        }
        for _ in 0..rounds {
            both(&a, &b);
        }
        let seconds = |c: &Campus| -> Vec<String> {
            c.ix.lock_ok().sets[&top]
                .entries
                .values()
                .filter(|e| e.conflict_of.is_some())
                .map(|e| e.id.clone())
                .collect()
        };
        assert_eq!(seconds(&a).len(), 1, "{n}");
        assert_eq!(seconds(&a), seconds(&b), "{n}");
        let c = if at_b { &b } else { &a };
        let who = crate::server::Caller::local(&json!({}));
        c.ix.lock_ok()
            .set_entry_choose(&who, &json!({"set": top, "id": E1, "take": take}))
            .unwrap();
        let chosen = c.ix.lock_ok().sets[&top].entries[E1].to_json();
        for _ in 0..3 {
            both(&a, &b);
        }
        for c in [&a, &b] {
            assert!(seconds(c).is_empty(), "{n}: {:?}", seconds(c));
            let now = c.ix.lock_ok().sets[&top].entries[E1].to_json();
            for k in ["name", "data"] {
                assert_eq!(now[k], chosen[k], "{n}");
            }
        }
    }
}

/// Entry `e` of set `top` deleted as the library deletes one.
fn remove_entry(c: &Campus, top: &str, e: &str) {
    let mut ix = c.ix.lock_ok();
    let s = ix.sets.get_mut(top).unwrap();
    s.entries.remove(e);
    s.settle();
}

/// A new folder `f` made first at the top of set `top`, entry `e` moved into it.
fn new_folder_with(c: &Campus, top: &str, f: &str, e: &str) {
    let mut ix = c.ix.lock_ok();
    let s = ix.sets.get_mut(top).unwrap();
    let was = s.layout.clone();
    s.folders.insert(
        f.into(),
        index::SetFolder {
            id: f.into(),
            name: "Second half".into(),
            ..Default::default()
        },
    );
    for l in s.layout.values_mut() {
        l.retain(|x| x != e);
    }
    s.layout
        .entry(String::new())
        .or_default()
        .insert(0, f.to_owned());
    s.layout.insert(f.to_owned(), vec![e.to_owned()]);
    let t = s.time_now();
    s.set_folder_changed(f, t);
    s.stamp_since(&was, t);
    s.settle();
}

/// The order of set `top`'s top list turned round.
fn turn_top(c: &Campus, top: &str) {
    let mut ix = c.ix.lock_ok();
    let s = ix.sets.get_mut(top).unwrap();
    let was = s.layout.clone();
    s.layout.entry(String::new()).or_default().reverse();
    let t = s.time_now();
    s.stamp_since(&was, t);
    s.settle();
}

/// The seconds of entries kept twice in set `top` at campus `c`.
fn seconds_in(c: &Campus, top: &str) -> Vec<String> {
    c.ix.lock_ok().sets[top]
        .entries
        .values()
        .filter(|e| e.conflict_of.is_some())
        .map(|e| e.id.clone())
        .collect()
}

/// A choice for an entry kept twice settles the pair at both campuses, deletes staying
/// local, whatever came before in the set: a campus that left the sync and came back,
/// an entry deleted at one campus (and taken again), the folder the pair is in deleted
/// at one, an item deleted at both, a new folder the entry was moved into (then
/// deleted at the other campus), the layout changed just before the choice, all of
/// those at once; the choice made once the pair is agreed, or at once, before the
/// campus where the pair was just made has sent it. The first holds the change of the
/// campus with the lower id, the second the other's.
#[test]
fn a_choice_settles_the_pair_whatever_came_before() {
    const HISTORIES: [&str; 9] = [
        "none",
        "relink",
        "rejoin",
        "entry_left",
        "folder_left",
        "deleted_both",
        "new_folder",
        "layout_late",
        "all",
    ];
    for (h, history) in HISTORIES.into_iter().enumerate() {
        for n in 0..8 {
            let take = if n % 2 == 0 { "first" } else { "second" };
            let at_b = n % 4 < 2;
            let at_once = n >= 4;
            let what = format!(
                "{history}: {take} at {}{}",
                if at_b { "South" } else { "North" },
                if at_once { " at once" } else { "" }
            );
            let (_la, _lb, _p, a, b, top) = folder_pair(&format!("history-{h}-{n}"), [true, true]);
            let has = |x: &str| history == x || history == "all";
            if has("entry_left") || history == "rejoin" {
                remove_entry(&a, &top, E2);
                both(&a, &b);
                assert!(b.ix.lock_ok().sets[&top].entries.contains_key(E2), "{what}");
            }
            if history == "rejoin" {
                a.sync
                    .rejoin(&mut a.ix.lock_ok(), &top, &[E2.to_owned()])
                    .unwrap();
                both(&a, &b);
                assert!(a.ix.lock_ok().sets[&top].entries.contains_key(E2), "{what}");
            }
            if has("relink") {
                b.sync.link(&b.ix.lock_ok(), &top, None).unwrap();
                b.sync
                    .link_with(&b.ix.lock_ok(), &top, Some(Mode::Both), Some(true))
                    .unwrap();
                both(&a, &b);
            }
            if has("deleted_both") {
                let l = id_of(&a.ix.lock_ok(), "Loop.mp4");
                for c in [&a, &b] {
                    c.ix.lock_ok().delete(&l, "x").unwrap();
                }
                both(&a, &b);
            }
            if has("new_folder") {
                new_folder_with(&a, &top, F2, E1);
                both(&a, &b);
                assert_eq!(b.ix.lock_ok().sets[&top].layout[F2], [E1], "{what}");
            }
            // (The folder the pair's first is in, deleted at one campus.)
            if history == "folder_left" {
                delete_folder(&a, &top, F1);
                both(&a, &b);
            }
            if history == "all" {
                delete_folder(&b, &top, F2);
                both(&a, &b);
            }
            // The pair: the entry changed at both.
            for (c, name) in [(&a, "North's"), (&b, "South's")] {
                let mut ix = c.ix.lock_ok();
                let e = ix.sets.get_mut(&top).unwrap().entries.get_mut(E1).unwrap();
                e.name = name.into();
                e.rev += 1;
            }
            let c = if at_b { &b } else { &a };
            if at_once {
                // (North sends; South sends and makes the pair; North makes it.)
                a.step();
                b.step();
                if !at_b {
                    a.step();
                }
                assert_eq!(seconds_in(c, &top).len(), 1, "{what}");
            } else {
                both(&a, &b);
                both(&a, &b);
                assert_eq!(seconds_in(&a, &top).len(), 1, "{what}");
                assert_eq!(seconds_in(&a, &top), seconds_in(&b, &top), "{what}");
            }
            if has("layout_late") {
                turn_top(&a, &top);
            }
            let who = crate::server::Caller::local(&json!({}));
            c.ix.lock_ok()
                .set_entry_choose(&who, &json!({"set": top, "id": E1, "take": take}))
                .unwrap();
            let chosen = c.ix.lock_ok().sets[&top].entries[E1].name.clone();
            let campus = |c: &Campus| c.sync.state.lock_ok().campus.clone();
            let north_first = campus(&a) < campus(&b);
            let want = if (take == "first") == north_first {
                "North's"
            } else {
                "South's"
            };
            assert_eq!(chosen, want, "{what}");
            for _ in 0..3 {
                both(&a, &b);
            }
            for c in [&a, &b] {
                let s = seconds_in(c, &top);
                assert!(s.is_empty(), "{what}: {s:?}");
                assert_eq!(c.ix.lock_ok().sets[&top].entries[E1].name, chosen, "{what}");
            }
        }
    }
}

/// An item another campus changed while this one did too, its choice made at both
/// campuses at once, each otherwise (each keeping its own, or each taking the
/// other's): the choice of the campus with the lower id holds at both, nothing is
/// left to choose, and a later change travels as ever.
#[test]
fn choices_made_at_both_at_once_end_the_same() {
    for theirs in [false, true] {
        let t = if theirs { "both-theirs" } else { "both-mine" };
        let (_la, _lb, _p, a, b, [w, _o, _top]) = pair(t, [true, true]);
        a.ix.lock_ok().items.get_mut(&w).unwrap().title = "North's".into();
        b.ix.lock_ok().items.get_mut(&w).unwrap().title = "South's".into();
        both(&a, &b);
        for c in [&a, &b] {
            assert_eq!(
                c.sync.item_state(&w).unwrap()["state"],
                "needs_choice",
                "{t}"
            );
        }
        a.sync.choose(&mut a.ix.lock_ok(), &w, theirs).unwrap();
        b.sync.choose(&mut b.ix.lock_ok(), &w, theirs).unwrap();
        both(&a, &b);
        let title = |c: &Campus| c.ix.lock_ok().get(&w).unwrap().title.clone();
        let campus = |c: &Campus| c.sync.state.lock_ok().campus.clone();
        // (The lower id's choice: its own kept, or the other's taken.)
        let want = if (campus(&a) < campus(&b)) != theirs {
            "North's"
        } else {
            "South's"
        };
        for c in [&a, &b] {
            assert_eq!(title(c), want, "{t}");
            assert!(c.sync.item_state(&w).is_none(), "{t}");
        }
        // Where the other campus's choice held, it is told.
        let loser = if campus(&a) < campus(&b) { &b } else { &a };
        let (changes, _, _) = loser.ix.lock_ok().changes(0);
        assert!(
            changes.iter().any(|x| x.kind == "chosen"
                && x.detail
                    .as_ref()
                    .is_some_and(|d| d["by"]["campus"].is_string())),
            "{t}"
        );
        // Settled: a later change travels as ever, from either side.
        a.ix.lock_ok().items.get_mut(&w).unwrap().title = "Welcome".into();
        both(&a, &b);
        assert_eq!(title(&b), "Welcome", "{t}");
        b.ix.lock_ok().items.get_mut(&w).unwrap().title = "Hello".into();
        both(&a, &b);
        assert_eq!(title(&a), "Hello", "{t}");
        assert!(
            a.sync.item_state(&w).is_none() && b.sync.item_state(&w).is_none(),
            "{t}"
        );
    }
}

/// The same, the choice made at one campus only, keeping its own: the other campus
/// takes it and has nothing left to choose.
#[test]
fn a_choice_kept_at_one_campus_settles_the_other() {
    let (_la, _lb, _p, a, b, [w, _o, _top]) = pair("one-mine", [true, true]);
    a.ix.lock_ok().items.get_mut(&w).unwrap().title = "North's".into();
    b.ix.lock_ok().items.get_mut(&w).unwrap().title = "South's".into();
    both(&a, &b);
    assert_eq!(b.sync.item_state(&w).unwrap()["state"], "needs_choice");
    a.sync.choose(&mut a.ix.lock_ok(), &w, false).unwrap();
    both(&a, &b);
    for c in [&a, &b] {
        assert_eq!(c.ix.lock_ok().get(&w).unwrap().title, "North's");
        assert!(c.sync.item_state(&w).is_none());
    }
}

/// An item merged into a copy of it the synced set never held (a look found the copy)
/// arrives as a merge: at the other campus too the item goes into the trash, its id
/// answers as the copy's, the set's entry and its media items follow, and the copy's
/// file comes.
#[test]
fn a_merge_into_a_copy_new_to_the_set_arrives_as_a_merge() {
    let (la, _lb, _p, a, b, [w, _o, top]) = pair("merge-copy", [true, true]);
    {
        let mut ix = a.ix.lock_ok();
        let s = ix.sets.get_mut(&top).unwrap();
        s.entries.insert(
            E1.into(),
            index::SetEntry {
                id: E1.into(),
                kind: "song".into(),
                name: "Welcome".into(),
                item: Some(w.clone()),
                rev: 1,
                ..Default::default()
            },
        );
        s.settle();
    }
    both(&a, &b);
    assert_eq!(
        b.ix.lock_ok().sets[&top].entries[E1].item.as_deref(),
        Some(w.as_str())
    );
    std::fs::write(la.join("Welcome copy.mp4"), b"welcome").unwrap();
    a.look();
    let y = id_of(&a.ix.lock_ok(), "Welcome copy.mp4");
    let who = crate::server::Caller::local(&json!({}));
    let (merged, refused) =
        a.ix.lock_ok()
            .merge(&who, &y, std::slice::from_ref(&w), "x", None, true)
            .unwrap();
    assert_eq!(merged, std::slice::from_ref(&w), "{refused:?}");
    both(&a, &b);
    {
        let ix = b.ix.lock_ok();
        assert!(!ix.items.contains_key(&w), "still an item");
        assert!(ix.trash.contains_key(&w), "not in the trash");
        assert_eq!(ix.aliases.get(&w), Some(&y));
        assert_eq!(ix.get(&w).map(|e| e.id.clone()), Some(y.clone()));
        let s = &ix.sets[&top];
        assert_eq!(s.entries[E1].item.as_deref(), Some(y.as_str()));
        assert!(
            s.items.contains(&y) && !s.items.contains(&w),
            "{:?}",
            s.items
        );
        assert!(!ix.get(&y).unwrap().away, "the copy's file");
    }
    // Nothing goes back: the merge holds at both.
    both(&a, &b);
    for c in [&a, &b] {
        let ix = c.ix.lock_ok();
        assert_eq!(ix.aliases.get(&w), Some(&y));
        assert!(ix.items.contains_key(&y) && !ix.items.contains_key(&w));
    }
}

/// Deletes staying local: a folder deleted at one campus stays at the other with
/// what it holds; what it held is a level up where it was deleted, also what the
/// other campus puts into it later; the folder is not seen there again until it is
/// taken again. A thing put elsewhere by hand after the delete travels.
#[test]
fn a_folder_deleted_stays_at_the_other_campus() {
    let (_la, _lb, _p, a, b, top) = folder_pair("folder-local", [true, true]);
    delete_folder(&a, &top, F1);
    both(&a, &b);
    {
        let ix = b.ix.lock_ok();
        let s = &ix.sets[&top];
        assert_eq!(s.folders[F1].name, "First half");
        assert_eq!(s.layout[F1], [E1, E2]);
        assert_eq!(s.layout[""].len(), 2);
        // (Said of it there: deleted at the other campus.)
        let said = ix.folder_json(&s.folders[F1]);
        assert!(said["gone_at"].is_array(), "{said}");
    }
    {
        let ix = a.ix.lock_ok();
        let s = &ix.sets[&top];
        assert!(s.folders.is_empty());
        assert_eq!(s.layout[""][..2], [E1.to_owned(), E2.to_owned()]);
    }
    let left = a.sync.left(&top).unwrap();
    assert_eq!(left.len(), 1, "{left:?}");
    assert_eq!(
        (&left[0]["id"], &left[0]["what"]),
        (&json!(F1), &json!("folder"))
    );
    assert_eq!(left[0]["name"], "First half");
    // Renamed there, an entry made in it there, an entry changed here: the folder
    // is not seen here, the new entry is a level up here, the change arrives there
    // in the folder.
    {
        let mut ix = b.ix.lock_ok();
        let s = ix.sets.get_mut(&top).unwrap();
        let was = s.layout.clone();
        s.folders.get_mut(F1).unwrap().name = "Opening".into();
        let t = s.time_now();
        s.set_folder_changed(F1, t);
        s.entries.insert(
            E3.into(),
            index::SetEntry {
                id: E3.into(),
                kind: "song".into(),
                name: "Sermon".into(),
                rev: 1,
                ..Default::default()
            },
        );
        s.layout.get_mut(F1).unwrap().push(E3.into());
        s.stamp_since(&was, t);
        s.settle();
    }
    a.ix.lock_ok()
        .sets
        .get_mut(&top)
        .unwrap()
        .entries
        .get_mut(E1)
        .unwrap()
        .name = "Hello".into();
    both(&a, &b);
    {
        let ix = a.ix.lock_ok();
        let s = &ix.sets[&top];
        assert!(s.folders.is_empty(), "{:?}", s.folders);
        assert!(s.layout[""].contains(&E3.to_owned()), "{:?}", s.layout);
        assert_eq!(s.entries[E3].name, "Sermon");
    }
    {
        let ix = b.ix.lock_ok();
        let s = &ix.sets[&top];
        assert_eq!(s.layout[F1], [E1, E2, E3]);
        assert_eq!(s.entries[E1].name, "Hello");
        assert_eq!(s.folders[F1].name, "Opening");
    }
    // Nothing goes back and forth once both have what the other said.
    both(&a, &b);
    assert_eq!(b.ix.lock_ok().sets[&top].layout[F1], [E1, E2, E3]);
    // Taken again: as the other campus has it now, with what it holds.
    assert_eq!(
        a.sync
            .rejoin(&mut a.ix.lock_ok(), &top, &[F1.to_owned()])
            .unwrap(),
        1
    );
    {
        let ix = a.ix.lock_ok();
        let s = &ix.sets[&top];
        assert_eq!(s.folders[F1].name, "Opening");
        assert_eq!(s.layout[F1], [E1, E2, E3]);
    }
    both(&a, &b);
    assert!(a.sync.left(&top).unwrap().is_empty());
    assert_eq!(b.ix.lock_ok().sets[&top].layout[F1], [E1, E2, E3]);
    assert_eq!(a.ix.lock_ok().sets[&top].layout[F1], [E1, E2, E3]);
}

/// A folder deleted where deletes travel stays where they stay local, as that
/// campus's own; a delete made for every campus crosses whatever the campuses' own
/// deletes do, unless the campus it arrives at refuses those.
#[test]
fn a_delete_for_every_campus_crosses_unless_refused() {
    // Travelling there, local here: kept here.
    let (_la, _lb, _p, a, b, top) = folder_pair("folder-far", [false, true]);
    delete_folder(&a, &top, F1);
    both(&a, &b);
    assert_eq!(b.ix.lock_ok().sets[&top].layout[F1], [E1, E2]);
    both(&a, &b);
    assert!(a.ix.lock_ok().sets[&top].folders.is_empty(), "not back");
    assert_eq!(b.ix.lock_ok().sets[&top].layout[F1], [E1, E2]);

    // Local at both, the delete made for every campus: gone at both, and said.
    let (_la, _lb, _p, a, b, top) = folder_pair("everywhere", [true, true]);
    assert_eq!(b.sync.status()["sets"][0]["everywhere"], "accept");
    delete_folder(&a, &top, F1);
    a.ix.lock_ok()
        .sets
        .get_mut(&top)
        .unwrap()
        .entries
        .remove(E2);
    a.ix.lock_ok().sets.get_mut(&top).unwrap().settle();
    a.sync.everywhere(&[F1.to_owned(), E2.to_owned()]);
    both(&a, &b);
    {
        let ix = b.ix.lock_ok();
        let s = &ix.sets[&top];
        assert!(s.folders.is_empty(), "{:?}", s.folders);
        assert!(!s.entries.contains_key(E2));
        assert!(s.entries.contains_key(E1));
    }
    assert!(a.sync.left(&top).unwrap().is_empty());
    // The item too: into the trash there; put back, it is back there only.
    let l = id_of(&a.ix.lock_ok(), "Loop.mp4");
    a.ix.lock_ok().delete(&l, "x").unwrap();
    a.sync.everywhere(std::slice::from_ref(&l));
    both(&a, &b);
    assert!(b.ix.lock_ok().get(&l).is_none());
    assert!(b.ix.lock_ok().trash().iter().any(|t| t.entry.id == l));
    b.ix.lock_ok().restore(&l).unwrap();
    both(&a, &b);
    assert!(b.ix.lock_ok().get(&l).is_some());
    assert!(a.ix.lock_ok().get(&l).is_none(), "back there only");
    assert_eq!(b.sync.gone_at(&l).expect("told")[0]["name"], "North");

    // Refused where it arrives: kept there as that campus's own.
    let (_la, _lb, _p, a, b, top) = folder_pair("everywhere-no", [true, true]);
    b.sync.take_everywhere(&top, false).unwrap();
    assert_eq!(b.sync.status()["sets"][0]["everywhere"], "refuse");
    delete_folder(&a, &top, F1);
    let l = id_of(&a.ix.lock_ok(), "Loop.mp4");
    a.ix.lock_ok().delete(&l, "x").unwrap();
    a.sync.everywhere(&[F1.to_owned(), l.clone()]);
    both(&a, &b);
    assert_eq!(b.ix.lock_ok().sets[&top].layout[F1], [E1, E2]);
    assert!(b.ix.lock_ok().get(&l).is_some());
    assert_eq!(b.sync.gone_at(&l).expect("told")[0]["name"], "North");
    both(&a, &b);
    assert!(a.ix.lock_ok().sets[&top].folders.is_empty());
    assert!(a.ix.lock_ok().get(&l).is_none());
}

/// An entry whose item is held in use where a delete for every campus arrives
/// stays there, with the folder it is in; the rest of what was deleted goes.
#[test]
fn an_entry_in_use_stays_through_a_delete_for_every_campus() {
    for local in [true, false] {
        let (_la, _lb, _p, a, b, top) = folder_pair(
            if local { "ev-used" } else { "ev-used-travel" },
            [local, local],
        );
        let l = id_of(&a.ix.lock_ok(), "Loop.mp4");
        {
            let mut ix = a.ix.lock_ok();
            let e = ix.sets.get_mut(&top).unwrap().entries.get_mut(E2).unwrap();
            e.item = Some(l.clone());
            e.rev += 1;
        }
        both(&a, &b);
        assert_eq!(
            b.ix.lock_ok().mark("show", "add", std::slice::from_ref(&l)),
            Ok(1)
        );
        delete_folder(&a, &top, F1);
        {
            let mut ix = a.ix.lock_ok();
            let s = ix.sets.get_mut(&top).unwrap();
            s.entries.remove(E1);
            s.entries.remove(E2);
            s.settle();
        }
        a.sync
            .everywhere(&[F1.to_owned(), E1.to_owned(), E2.to_owned()]);
        both(&a, &b);
        both(&a, &b);
        {
            let ix = b.ix.lock_ok();
            let s = &ix.sets[&top];
            assert!(!s.entries.contains_key(E1), "local {local}");
            assert!(s.entries.contains_key(E2), "local {local}");
            assert_eq!(s.layout[F1], [E2], "local {local}");
            assert!(ix.far_gone.contains_key(E2));
        }
        let ix = a.ix.lock_ok();
        let s = &ix.sets[&top];
        assert!(
            s.folders.is_empty() && s.entries.is_empty(),
            "local {local}"
        );
    }
}

/// Either campus having deletes local is enough: the delete does not cross, either
/// way round, and what stayed is not brought back where it was deleted.
#[test]
fn one_campus_with_deletes_local_is_enough() {
    // Deleted where they travel; kept where they stay local.
    let (_la, _lb, _p, a, b, [_w, o, top]) = pair("local-far", [false, true]);
    a.ix.lock_ok().delete(&o, "x").unwrap();
    both(&a, &b);
    assert!(b.ix.lock_ok().get(&o).is_some());
    assert!(b.ix.lock_ok().sets[&top].items.contains(&o));
    assert_eq!(b.sync.gone_at(&o).expect("told")[0]["name"], "North");
    b.ix.lock_ok().items.get_mut(&o).unwrap().title = "Kept".into();
    both(&a, &b);
    assert!(a.ix.lock_ok().get(&o).is_none(), "not back");
    assert!(b.sync.item_state(&o).is_none());

    // Deleted where they stay local; kept where they travel.
    let (_la, _lb, _p, a, b, [_w, o, _top]) = pair("local-near", [true, false]);
    a.ix.lock_ok().delete(&o, "x").unwrap();
    both(&a, &b);
    assert!(b.ix.lock_ok().get(&o).is_some() && b.ix.lock_ok().trash().is_empty());
    // A delete where they travel still reaches a campus that has the item.
    let (_la, _lb, _p, a, b, [w, _o, _top]) = pair("travel", [false, false]);
    a.ix.lock_ok().delete(&w, "x").unwrap();
    both(&a, &b);
    assert!(b.ix.lock_ok().get(&w).is_none());
}

/// A set under the synced one, and an entry, deleted at one campus stay at the
/// other; taken again, they are as the other has them now.
#[test]
fn a_deleted_set_and_entry_stay_elsewhere_and_can_be_taken_again() {
    let (_la, _lb, _p, a, b, [w, o, top]) = pair("local-set", [true, true]);
    let child = index::new_id();
    {
        let mut ix = a.ix.lock_ok();
        ix.sets.insert(
            child.clone(),
            Set {
                id: child.clone(),
                name: "Songs".into(),
                parent: Some(top.clone()),
                items: vec![o.clone()],
                ..Default::default()
            },
        );
        let s = ix.sets.get_mut(&top).unwrap();
        s.children.push(child.clone());
        s.entries.insert(
            E1.into(),
            index::SetEntry {
                id: E1.into(),
                kind: "presentation".into(),
                name: "Welcome".into(),
                rev: 1,
                ..Default::default()
            },
        );
        s.layout = [(String::new(), vec![w.clone(), E1.to_owned(), o.clone()])].into();
        s.layout_at = 100;
        s.settle();
    }
    both(&a, &b);
    assert_eq!(b.ix.lock_ok().sets[&child].name, "Songs");
    assert!(b.ix.lock_ok().sets[&top].entries.contains_key(E1));

    // Deleted at one campus: both stay at the other.
    {
        let mut ix = a.ix.lock_ok();
        ix.sets.remove(&child);
        let s = ix.sets.get_mut(&top).unwrap();
        s.children.clear();
        s.entries.remove(E1);
        for l in s.layout.values_mut() {
            l.retain(|x| x != E1);
        }
        s.rev += 1;
    }
    both(&a, &b);
    {
        let ix = b.ix.lock_ok();
        assert_eq!(ix.sets[&child].items, vec![o.clone()]);
        assert_eq!(ix.sets[&top].children, vec![child.clone()]);
        assert_eq!(
            ix.sets[&top].layout[""],
            [w.clone(), E1.to_owned(), o.clone()]
        );
    }
    assert!(b.sync.gone_at(&child).is_some() && b.sync.gone_at(E1).is_some());
    assert_eq!(a.sync.left(&top).unwrap().len(), 2);

    // Changed where they stayed: nothing comes back where they were deleted.
    {
        let mut ix = b.ix.lock_ok();
        ix.sets.get_mut(&child).unwrap().name = "Hymns".into();
        let s = ix.sets.get_mut(&top).unwrap();
        let e = s.entries.get_mut(E1).unwrap();
        e.name = "Welcome all".into();
        e.rev += 1;
    }
    both(&a, &b);
    {
        let ix = a.ix.lock_ok();
        assert!(!ix.sets.contains_key(&child));
        assert!(ix.sets[&top].entries.is_empty() && ix.sets[&top].children.is_empty());
    }
    assert_eq!(b.ix.lock_ok().sets[&top].entries[E1].name, "Welcome all");

    // Taken again: as the other campus has them now.
    let n = a
        .sync
        .rejoin(&mut a.ix.lock_ok(), &top, &[child.clone(), E1.to_owned()])
        .unwrap();
    assert_eq!(n, 2);
    {
        let ix = a.ix.lock_ok();
        assert_eq!(ix.sets[&child].name, "Hymns");
        assert_eq!(ix.sets[&top].children, vec![child.clone()]);
        assert_eq!(ix.sets[&top].entries[E1].name, "Welcome all");
        assert_eq!(
            ix.sets[&top].layout[""],
            [w.clone(), E1.to_owned(), o.clone()]
        );
    }
    both(&a, &b);
    assert!(a.sync.left(&top).unwrap().is_empty());
    assert!(b.sync.gone_at(&child).is_none() && b.sync.gone_at(E1).is_none());
    assert!(b.ix.lock_ok().sets[&top].entries[E1].conflict_of.is_none());
    assert_eq!(b.ix.lock_ok().sets[&top].entries.len(), 1);
}

/// A set under the synced one left out at a campus: nothing of it is sent or taken;
/// taken along again, it comes with what was made meanwhile.
#[test]
fn a_set_left_out_is_neither_sent_nor_taken() {
    let (la, _lb, _p, a, b, [_w, _o, top]) = pair("out", [true, true]);
    std::fs::write(la.join("Song.mp4"), b"song").unwrap();
    a.look();
    let child = index::new_id();
    let song = {
        let mut ix = a.ix.lock_ok();
        let song = id_of(&ix, "Song.mp4");
        ix.sets.insert(
            child.clone(),
            Set {
                id: child.clone(),
                name: "Playlists".into(),
                parent: Some(top.clone()),
                items: vec![song.clone()],
                ..Default::default()
            },
        );
        ix.sets.get_mut(&top).unwrap().children.push(child.clone());
        song
    };
    a.sync.child(&mut a.ix.lock_ok(), &child, false).unwrap();
    assert!(a.sync.child(&mut a.ix.lock_ok(), &top, false).is_err());
    both(&a, &b);
    {
        let ix = b.ix.lock_ok();
        assert!(!ix.sets.contains_key(&child) && ix.get(&song).is_none());
        assert!(ix.sets[&top].children.is_empty());
    }
    assert_eq!(a.sync.status()["sets"][0]["out"], json!([child]));
    assert_eq!(a.ix.lock_ok().sets[&top].children, vec![child.clone()]);

    // Taken along again: it comes, with its item.
    a.sync.child(&mut a.ix.lock_ok(), &child, true).unwrap();
    both(&a, &b);
    {
        let ix = b.ix.lock_ok();
        assert_eq!(ix.sets[&child].items, vec![song.clone()]);
        assert!(ix.get(&song).is_some());
    }

    // Left out at the other campus now: what either changes stays where it is made.
    b.sync.child(&mut b.ix.lock_ok(), &child, false).unwrap();
    a.ix.lock_ok().sets.get_mut(&child).unwrap().name = "Lists".into();
    b.ix.lock_ok().sets.get_mut(&child).unwrap().items.clear();
    both(&a, &b);
    assert_eq!(b.ix.lock_ok().sets[&child].name, "Playlists");
    assert_eq!(a.ix.lock_ok().sets[&child].items, vec![song.clone()]);
    assert!(a.ix.lock_ok().get(&song).is_some());
    // With it again: the name holds at both; the item taken out of the set there
    // (deletes staying local) is out there only.
    b.sync.child(&mut b.ix.lock_ok(), &child, true).unwrap();
    both(&a, &b);
    for c in [&a, &b] {
        assert_eq!(c.ix.lock_ok().sets[&child].name, "Lists");
    }
    assert!(b.ix.lock_ok().sets[&child].items.is_empty());
    assert_eq!(a.ix.lock_ok().sets[&child].items, vec![song.clone()]);
    assert_eq!(b.sync.left(&top).unwrap()[0]["what"], "set_item");
}

/// Bytes that were only at the campus that deleted the item: said plainly, not as a
/// failure.
#[test]
fn bytes_only_at_the_campus_that_deleted_are_unavailable() {
    let (la, lb, place) = (dir("unav-a"), dir("unav-b"), dir("unav-place"));
    std::fs::write(la.join("Big.mp4"), b"a big file").unwrap();
    let a = Campus::new(&la, "North", &place);
    let b = Campus::new(&lb, "South", &place);
    let (big, top) = {
        let mut ix = a.ix.lock_ok();
        let big = id_of(&ix, "Big.mp4");
        let top = make_set(&mut ix, "Easter", &[&big]);
        // (Over the size limit: only its entry travels by itself.)
        ix.set_sync_max_mb(1).unwrap();
        ix.items.get_mut(&big).unwrap().size = 5 << 20;
        (big, top)
    };
    for c in [&a, &b] {
        c.sync
            .link(&c.ix.lock_ok(), &top, Some(Mode::Both))
            .unwrap();
    }
    a.sync.step(&a.ix, &|_| {}).unwrap();
    b.sync.step(&b.ix, &|_| {}).unwrap();
    assert!(b.ix.lock_ok().get(&big).is_some_and(|e| e.away));
    a.ix.lock_ok().delete(&big, "x").unwrap();
    a.sync.step(&a.ix, &|_| {}).unwrap();
    b.sync.step(&b.ix, &|_| {}).unwrap();
    let ix = b.ix.lock_ok();
    let e = ix.get(&big).expect("still listed");
    assert!(b.sync.unavailable(&big, e.sha256.as_deref().unwrap()));
    assert_ne!(
        b.sync.item_state(&big).map(|s| s["state"].clone()),
        Some(json!("failed"))
    );
}

/// A large set's change goes as what changed, a small record, and makes the same
/// set at the other campus; a campus that no longer has the state the change was
/// made from asks for the set whole and gets it.
#[test]
fn earlier_states_of_a_large_set_are_kept_as_what_differs() {
    let state = |n: usize, name: &str| {
        let entries: Map<String, Value> = (0..n)
            .map(|i| {
                (
                    format!("{i:04}"),
                    json!({"name": format!("Song {i}"), "rev": 1}),
                )
            })
            .collect();
        let order: Vec<String> = entries.keys().cloned().collect();
        json!({"name": name, "items": [], "entries": entries, "layout": {"": order},
                "layout_at": 5})
    };
    let mut l = Link::default();
    let (old, mid, now) = (state(300, "Old"), state(301, "Mid"), state(302, "Now"));
    let small = [state(3, "A"), state(4, "B")];
    l.sets.insert("big".into(), now.clone());
    l.hist.insert("big".into(), [old, mid, now.clone()].into());
    l.sets.insert("small".into(), small[1].clone());
    l.hist.insert("small".into(), small.clone().into());
    // (One never agreed: whole.)
    l.hist.insert("alone".into(), [state(300, "Alone")].into());
    let mut st = State::default();
    st.links.insert("big".into(), l);
    let v = st.to_json();
    let kept = &v["links"]["big"]["hist"];
    assert_eq!(kept["big"][2], json!({HIST_AS_CHANGE: true}));
    assert!(encode(&kept["big"]).len() < encode(&now).len() / 2);
    assert_eq!(kept["small"][0], small[0]);
    assert_eq!(kept["alone"][0]["name"], "Alone");
    let back = State::from_json(&serde_json::from_slice(&serde_json::to_vec(&v).unwrap()).unwrap());
    assert_eq!(back.links["big"].hist, st.links["big"].hist);
    assert_eq!(back.links["big"].sets, st.links["big"].sets);
    // (A file of before, the states whole: read as they are.)
    let mut before = v.clone();
    before["links"]["big"]["hist"] = json!(st.links["big"].hist);
    assert_eq!(
        State::from_json(&before).links["big"].hist,
        st.links["big"].hist
    );
}

#[test]
fn a_large_set_as_agreed_is_not_looked_through_again() {
    let (la, lb, place) = (dir("same-a"), dir("same-b"), dir("same-place"));
    std::fs::write(la.join("Loop.mp4"), b"loop").unwrap();
    let ca = Campus::new(&la, "North", &place);
    let cb = Campus::new(&lb, "South", &place);
    let top = {
        let mut ix = ca.ix.lock_ok();
        let l = id_of(&ix, "Loop.mp4");
        let top = make_set(&mut ix, "Sunday", &[&l]);
        let s = ix.sets.get_mut(&top).unwrap();
        let mut order = vec![l];
        for i in 0..SAME_FROM {
            let id = format!("{i:016x}");
            s.entries.insert(
                id.clone(),
                index::SetEntry {
                    id: id.clone(),
                    kind: "song".into(),
                    name: format!("Song {i}"),
                    rev: 1,
                    ..Default::default()
                },
            );
            order.push(id);
        }
        s.layout = [(String::new(), order)].into();
        s.layout_at = 100;
        s.settle();
        top
    };
    for c in [&ca, &cb] {
        c.sync
            .link_with(&c.ix.lock_ok(), &top, Some(Mode::Both), Some(true))
            .unwrap();
    }
    both(&ca, &cb);
    both(&ca, &cb);
    let known = |c: &Campus| {
        let st = c.sync.state.lock_ok();
        let l = &st.links[&top];
        l.same.borrow().get(&top).is_some_and(|(t, _)| *t == l.turn)
    };
    assert!(known(&ca) && known(&cb));
    // A change here is still sent; one taken in is not sent back, and a change
    // made after it goes.
    let one = format!("{:016x}", 7);
    let rename = |c: &Campus, to: &str| {
        let mut ix = c.ix.lock_ok();
        let e = ix
            .sets
            .get_mut(&top)
            .unwrap()
            .entries
            .get_mut(&one)
            .unwrap();
        e.name = to.into();
        e.rev += 1;
    };
    rename(&ca, "First");
    both(&ca, &cb);
    assert_eq!(cb.ix.lock_ok().sets[&top].entries[&one].name, "First");
    both(&ca, &cb);
    assert!(known(&ca) && known(&cb));
    rename(&cb, "Second");
    both(&ca, &cb);
    assert_eq!(ca.ix.lock_ok().sets[&top].entries[&one].name, "Second");
    // An entry deleted here, deletes staying local: said once, kept there.
    let two = format!("{:016x}", 9);
    {
        let mut ix = ca.ix.lock_ok();
        let s = ix.sets.get_mut(&top).unwrap();
        s.entries.remove(&two);
        s.settle();
    }
    both(&ca, &cb);
    both(&ca, &cb);
    assert!(known(&ca) && known(&cb));
    assert!(cb.ix.lock_ok().sets[&top].entries.contains_key(&two));
    assert!(!ca.ix.lock_ok().sets[&top].entries.contains_key(&two));
    // Taken again: back here.
    ca.sync
        .rejoin(&mut ca.ix.lock_ok(), &top, std::slice::from_ref(&two))
        .unwrap();
    both(&ca, &cb);
    both(&ca, &cb);
    assert!(ca.ix.lock_ok().sets[&top].entries.contains_key(&two));
}

#[test]
fn a_large_sets_change_goes_as_what_changed() {
    // (What changed, and back.)
    let a = json!({"name": "A", "items": ["x"], "entries": {"1": {"n": 1}, "2": {"n": 2}},
            "layout": {"": ["1", "2"]}, "old": true});
    let b = json!({"name": "B", "items": ["x"], "entries": {"2": {"n": 3}, "3": {"n": 4}},
            "layout": {"": ["2", "3"], "f": []}});
    assert_eq!(changed(&a, &changes(&a, &b)), b);
    assert_eq!(changed(&b, &changes(&b, &a)), a);
    assert_eq!(changes(&a, &a)["top"], json!({}));

    let (la, lb, place) = (dir("delta-a"), dir("delta-b"), dir("delta-place"));
    std::fs::write(la.join("Loop.mp4"), b"loop").unwrap();
    let ca = Campus::new(&la, "North", &place);
    let cb = Campus::new(&lb, "South", &place);
    let top = {
        let mut ix = ca.ix.lock_ok();
        let l = id_of(&ix, "Loop.mp4");
        let top = make_set(&mut ix, "Sunday", &[&l]);
        let s = ix.sets.get_mut(&top).unwrap();
        let mut order = vec![l];
        for i in 0..600 {
            let id = format!("{i:016x}");
            s.entries.insert(
                id.clone(),
                index::SetEntry {
                    id: id.clone(),
                    kind: "song".into(),
                    name: format!("Song {i}"),
                    rev: 1,
                    ..Default::default()
                },
            );
            order.push(id);
        }
        s.layout = [(String::new(), order)].into();
        s.layout_at = 100;
        s.settle();
        top
    };
    for c in [&ca, &cb] {
        c.sync
            .link_with(&c.ix.lock_ok(), &top, Some(Mode::Both), Some(true))
            .unwrap();
    }
    both(&ca, &cb);
    assert_eq!(cb.ix.lock_ok().sets[&top].entries.len(), 600);
    let in_place = || -> u64 {
        let d = place.join(&top).join("c");
        let mut n = 0;
        for c in std::fs::read_dir(&d).unwrap().flatten() {
            for f in std::fs::read_dir(c.path()).unwrap().flatten() {
                n += f.metadata().unwrap().len();
            }
        }
        n
    };
    let before = in_place();
    assert!(before > WHOLE_UNDER as u64, "{before}");
    let one = format!("{:016x}", 7);
    let rename = |c: &Campus, to: &str| {
        let mut ix = c.ix.lock_ok();
        let e = ix
            .sets
            .get_mut(&top)
            .unwrap()
            .entries
            .get_mut(&one)
            .unwrap();
        e.name = to.into();
        e.rev += 1;
    };
    rename(&ca, "Changed");
    both(&ca, &cb);
    assert_eq!(cb.ix.lock_ok().sets[&top].entries[&one].name, "Changed");
    let sent = in_place() - before;
    assert!(sent < 2000, "{sent} bytes for one entry's change");
    // A change made from a state the other campus doesn't keep: the set is asked
    // for whole, and taken.
    {
        let mut st = ca.sync.state.lock_ok();
        let l = st.links.get_mut(&top).unwrap();
        l.sets.get_mut(&top).unwrap()["entries"][format!("{:016x}", 8)]["name"] =
            json!("Never agreed");
    }
    rename(&ca, "Changed again");
    both(&ca, &cb);
    both(&ca, &cb);
    assert_eq!(
        cb.ix.lock_ok().sets[&top].entries[&one].name,
        "Changed again"
    );
    assert!(cb.sync.state.lock_ok().links[&top].need.is_empty());
    assert_eq!(cb.ix.lock_ok().sets[&top].entries.len(), 600);
    // And on as before.
    rename(&ca, "Third");
    both(&ca, &cb);
    assert_eq!(cb.ix.lock_ok().sets[&top].entries[&one].name, "Third");
}

/// A record larger than a batch goes as parts and is the same record where it is
/// read; batches count as read only once the record is whole, and one never
/// finished is passed over when another record follows.
#[test]
fn a_record_larger_than_a_batch_goes_in_parts() {
    let big = json!({"t": "set", "id": "S1", "set": {"text": "x".repeat(3 * BATCH_BYTES)}});
    let small = json!({"t": "item", "id": "A"});
    let out = batches(&[small.clone(), big.clone(), small.clone()]);
    assert!(out.len() >= 4, "{}", out.len());
    for b in &out {
        assert!(encode(&Value::from(b.clone())).len() <= BATCH_BYTES + 4096);
    }
    // Read all at once.
    let mut w = Whole::default();
    let all: Vec<bool> = out.iter().map(|b| w.batch(b.clone())).collect();
    assert_eq!(all.last(), Some(&true));
    assert!(all.contains(&false));
    assert_eq!(w.recs, [small.clone(), big.clone(), small.clone()]);
    // Read when only the first batches are in the place: nothing of the big one,
    // and the batches it began in don't count as read.
    let mut w = Whole::default();
    let read: Vec<bool> = out[..2].iter().map(|b| w.batch(b.clone())).collect();
    assert_eq!(read.last(), Some(&false));
    assert!(w.recs.iter().all(|r| r["t"] != "set"));
    // One never finished, another record after it: passed over.
    let mut w = Whole::default();
    w.batch(out[1].clone());
    assert!(w.batch(vec![small.clone()]));
    assert_eq!(w.recs.back(), Some(&small));
    assert!(w.recs.iter().all(|r| r["t"] != "set" && r["t"] != "part"));
}

/// Figures for the docs: one set at its limits (as many entries as a set holds, as
/// many folders, two levels deep) through the sets' requests, the index's saving and
/// the sync. Each figure on a line of its own, starting `figures:`; run by hand with
/// the output shown. The set is put together in memory (one request an entry would
/// save the index after each); its last few entries are made by request, to time a
/// make at the limit.
#[test]
#[ignore = "measures; run by hand"]
fn figures_at_the_set_limits() {
    use crate::kinds;
    use crate::server::{Caller, LibraryServer};
    use std::time::Instant;

    const ENTRIES: usize = 50_000;
    const FOLDERS: usize = 2_000;
    // 40 folders at the set's top, 49 in each of them: 2,000; 25 entries in each.
    const FOLDERS_TOP: usize = 40;
    const FOLDERS_UNDER: usize = 49;
    const PER_FOLDER: usize = 25;
    // The entries made by request at the end, one each in the last folders.
    const BY_REQUEST: usize = 10;
    const FOLDER_IDS: u64 = 0xf0f0_0000_0000_0000;
    const ENTRY_IDS: u64 = 0xe0e0_0000_0000_0000;
    const KINDS: [&str; 3] = ["presentation", "playlist", "media-cue"];

    /// The process's resident memory (kB), where the system says it.
    fn rss_kb() -> Option<u64> {
        if !cfg!(target_os = "linux") {
            return None;
        }
        let s = std::fs::read_to_string("/proc/self/status").ok()?;
        s.lines()
            .find_map(|l| l.strip_prefix("VmRSS:"))
            .and_then(|r| r.trim().trim_end_matches("kB").trim().parse().ok())
    }
    fn rss(at: &str) {
        match rss_kb() {
            Some(k) => eprintln!(
                "figures: resident memory {at}: {:.1} MiB",
                k as f64 / 1024.0
            ),
            None => eprintln!("figures: resident memory {at}: not known on this system"),
        }
    }
    fn ms(d: Duration) -> f64 {
        d.as_secs_f64() * 1000.0
    }
    /// The median, the shortest and the longest of `v`, in ms.
    fn spread(mut v: Vec<Duration>) -> (f64, f64, f64) {
        v.sort();
        (ms(v[v.len() / 2]), ms(v[0]), ms(v[v.len() - 1]))
    }
    /// The bytes of every file under `p`.
    fn bytes_in(p: &Path) -> u64 {
        std::fs::read_dir(p)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| {
                let t = e.file_type().unwrap();
                if t.is_dir() {
                    bytes_in(&e.path())
                } else {
                    e.metadata().map_or(0, |m| m.len())
                }
            })
            .sum()
    }
    /// Each file in the library's own folder, with its size.
    fn files_in(p: &Path) -> String {
        let mut out: Vec<String> = std::fs::read_dir(p)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
            .map(|e| {
                let n = e.metadata().map_or(0, |m| m.len());
                format!("{} {n} bytes", e.file_name().to_string_lossy())
            })
            .collect();
        out.sort();
        out.join(", ")
    }
    let entry_id = |n: usize| format!("{:016x}", ENTRY_IDS + n as u64);

    eprintln!(
        "figures: a {} build",
        if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        }
    );
    let base = dir("figures");
    let lib_dir = base.join("library");
    std::fs::create_dir_all(&lib_dir).unwrap();
    let lib = LibraryServer::open(&lib_dir, "Figures").unwrap();
    let op = Caller {
        machine: String::new(),
        user: "op".into(),
        role: "operator".into(),
    };
    let ask =
        |kind: &str, v: Value| crate::sets::request(&lib, &op, kind, &v).expect("a sets request");
    let sid = ask(kinds::SET_MAKE, json!({"name": "At the limits"})).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    rss("before the set");

    // The set put together in memory: its folders, its entries (opaque: a kind, a
    // name and a little data), its layout, settled once.
    let started = Instant::now();
    let short: Vec<String> = {
        let mut ix = lib.index.lock_ok();
        let s = ix.sets.get_mut(&sid).unwrap();
        let mut layout: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut lists: Vec<String> = Vec::new();
        for t in 0..FOLDERS_TOP {
            let top = format!("{:016x}", FOLDER_IDS + (t * 100) as u64);
            s.folders.insert(
                top.clone(),
                index::SetFolder {
                    id: top.clone(),
                    name: format!("Part {}", t + 1),
                    ..Default::default()
                },
            );
            layout.entry(String::new()).or_default().push(top.clone());
            lists.push(top.clone());
            for u in 0..FOLDERS_UNDER {
                let f = format!("{:016x}", FOLDER_IDS + (t * 100 + u + 1) as u64);
                s.folders.insert(
                    f.clone(),
                    index::SetFolder {
                        id: f.clone(),
                        name: format!("Part {}.{}", t + 1, u + 1),
                        parent: Some(top.clone()),
                        ..Default::default()
                    },
                );
                layout.entry(top.clone()).or_default().push(f.clone());
                lists.push(f);
            }
        }
        let short = lists[lists.len() - BY_REQUEST..].to_vec();
        let mut n = 0;
        for f in &lists {
            let here = if short.contains(f) {
                PER_FOLDER - 1
            } else {
                PER_FOLDER
            };
            for _ in 0..here {
                let id = entry_id(n);
                s.entries.insert(
                    id.clone(),
                    index::SetEntry {
                        id: id.clone(),
                        kind: KINDS[n % KINDS.len()].into(),
                        name: format!("Entry {}", n + 1),
                        data: Some(json!({"slides": n % 40, "look": "plain"})),
                        rev: 1,
                        ..Default::default()
                    },
                );
                layout.entry(f.clone()).or_default().push(id);
                n += 1;
            }
        }
        s.layout = layout;
        s.layout_at = idn_common::epoch::millis();
        s.settle();
        s.rev += 1;
        short
    };
    eprintln!(
        "figures: the set put together in memory (not a figure): {:.1} ms",
        ms(started.elapsed())
    );
    rss("after the set, before the first save");
    {
        let ix = lib.index.lock_ok();
        let t = Instant::now();
        lib.saved(&ix);
        eprintln!(
            "figures: the first save after it (as the server saves): {:.1} ms",
            ms(t.elapsed())
        );
        let t = Instant::now();
        ix.save_whole().unwrap();
        eprintln!(
            "figures: the whole index serialized and written once: {:.1} ms",
            ms(t.elapsed())
        );
    }
    let meta = lib_dir.join(META_DIR);
    eprintln!(
        "figures: the saved index on disk ({}): {} bytes",
        index::INDEX_FILE,
        std::fs::metadata(meta.join(index::INDEX_FILE)).map_or(0, |m| m.len())
    );
    rss("after the set, saved");

    // The last entries made by request, at the limit (the index saved after each).
    let mut times = Vec::new();
    for f in &short {
        let t = Instant::now();
        ask(
            kinds::SET_ENTRY_MAKE,
            json!({"set": sid, "kind": "presentation", "name": "Made by request",
                    "folder": f}),
        )
        .unwrap();
        times.push(t.elapsed());
    }
    let (m, lo, hi) = spread(times);
    eprintln!(
        "figures: set_entry_make by request at the limit, index saved: median {m:.1} ms \
             (shortest {lo:.1}, longest {hi:.1}; {BY_REQUEST} calls)"
    );
    let more = ask(
        kinds::SET_ENTRY_MAKE,
        json!({"set": sid, "kind": "presentation", "name": "One too many"}),
    );
    eprintln!(
        "figures: one more entry refused: {}",
        more.err().unwrap_or_else(|| "NOT refused".into())
    );
    let brief = ask(kinds::SETS, json!({"id": sid, "brief": true})).unwrap();
    assert_eq!(brief["counts"]["entries"], ENTRIES);
    assert_eq!(brief["counts"]["folders"], FOLDERS);

    // `set_entries {ids}`: as many ids as one call may ask for, spread over the set.
    let ids: Vec<String> = (0..index::MAX_SET_ENTRIES_ASKED)
        .map(|k| entry_id(k * 49))
        .collect();
    // (Once first, not timed.)
    let mut answer = ask(kinds::SET_ENTRIES, json!({ "ids": ids })).unwrap();
    let mut times = Vec::new();
    for _ in 0..20 {
        let t = Instant::now();
        answer = ask(kinds::SET_ENTRIES, json!({ "ids": ids })).unwrap();
        times.push(t.elapsed());
    }
    let (m, lo, hi) = spread(times);
    eprintln!(
        "figures: set_entries for {} ids: median {m:.1} ms (shortest {lo:.1}, longest \
             {hi:.1}; 20 calls); {} entries answered, {} bytes",
        ids.len(),
        answer["entries"].as_array().map_or(0, Vec::len),
        answer.to_string().len()
    );

    // `set_entries {set}`: every entry of the set in layout order.
    let mut times = Vec::new();
    for _ in 0..5 {
        let t = Instant::now();
        answer = ask(kinds::SET_ENTRIES, json!({ "set": sid })).unwrap();
        times.push(t.elapsed());
    }
    let (m, _, hi) = spread(times);
    eprintln!(
        "figures: set_entries for the whole set: median {m:.1} ms (longest {hi:.1}; 5 \
             calls); {} entries, {} bytes",
        answer["entries"].as_array().map_or(0, Vec::len),
        answer.to_string().len()
    );

    // The set's full answer.
    let mut times = Vec::new();
    for _ in 0..5 {
        let t = Instant::now();
        answer = ask(kinds::SETS, json!({ "id": sid })).unwrap();
        times.push(t.elapsed());
    }
    let (m, _, hi) = spread(times);
    eprintln!(
        "figures: the set's full answer (sets {{id}}): median {m:.1} ms (longest {hi:.1}; \
             5 calls); {} bytes as JSON",
        answer.to_string().len()
    );

    // The brief listing of the library's sets.
    let mut times = Vec::new();
    for _ in 0..20 {
        let t = Instant::now();
        answer = ask(kinds::SETS, json!({ "brief": true })).unwrap();
        times.push(t.elapsed());
    }
    let (m, lo, hi) = spread(times);
    eprintln!(
        "figures: sets {{brief}} over the library: median {m:.2} ms (shortest {lo:.2}, \
             longest {hi:.2}; 20 calls); {} bytes",
        answer.to_string().len()
    );

    // One entry changed by request: the change and the index saved as the server
    // saves it.
    let mut times = Vec::new();
    for k in 0..50 {
        let id = entry_id((k * 997) % (ENTRIES - BY_REQUEST));
        let t = Instant::now();
        ask(
            kinds::SET_ENTRY_CHANGE,
            json!({"set": sid, "id": id, "name": format!("Renamed {k}")}),
        )
        .unwrap();
        times.push(t.elapsed());
    }
    let (m, lo, hi) = spread(times);
    eprintln!(
        "figures: set_entry_change by request, index saved: median {m:.1} ms (shortest \
             {lo:.1}, longest {hi:.1}; 50 calls)"
    );
    eprintln!(
        "figures: the library's own files after them: {}",
        files_in(&meta)
    );

    // The same apart: the change in memory alone, then the save alone.
    let (mut changes, mut saves) = (Vec::new(), Vec::new());
    for k in 0..50 {
        let id = entry_id((k * 991 + 7) % (ENTRIES - BY_REQUEST));
        let mut held = lib.index.lock_ok();
        let ix = &mut *held;
        let t = Instant::now();
        ix.set_entry_change_with(
            &op,
            &json!({"set": sid, "id": id, "name": format!("Changed {k}")}),
            false,
        )
        .unwrap();
        changes.push(t.elapsed());
        if k < 10 {
            let t = Instant::now();
            lib.saved(ix);
            saves.push(t.elapsed());
        }
    }
    lib.saved(&lib.index.lock_ok());
    let (m, lo, hi) = spread(changes);
    eprintln!(
        "figures: set_entry_change in memory alone: median {m:.2} ms (shortest {lo:.2}, \
             longest {hi:.2}; 50 changes)"
    );
    let (m, lo, hi) = spread(saves);
    eprintln!(
        "figures: the save after one change alone: median {m:.1} ms (shortest {lo:.1}, \
             longest {hi:.1}; 10 saves; a journal record or the whole index by turns)"
    );
    let set = lib.index.lock_ok().sets[&sid].clone();
    lib.close().unwrap();

    // The sync between two campuses: the set at one, nothing at the other.
    let (la, lb, place) = (base.join("north"), base.join("south"), base.join("place"));
    for d in [&la, &lb] {
        std::fs::create_dir_all(d.join(META_DIR)).unwrap();
    }
    std::fs::create_dir_all(&place).unwrap();
    let a = Campus::new(&la, "North", &place);
    let b = Campus::new(&lb, "South", &place);
    {
        let mut ix = a.ix.lock_ok();
        ix.sets.insert(sid.clone(), set);
        ix.top_sets.push(sid.clone());
    }
    for c in [&a, &b] {
        c.sync
            .link_with(&c.ix.lock_ok(), &sid, Some(Mode::Both), Some(false))
            .unwrap();
    }
    let record = encode(&json!({"k": "set", "id": sid, "was": null,
            "now": set_json(&a.ix.lock_ok().sets[&sid])}))
    .len();
    eprintln!(
        "figures: the set's sync record: {record} bytes, about {} an entry (one batch \
             holds at most {BATCH_BYTES}; a larger record goes in parts)",
        record / ENTRIES
    );
    let pass = |what: &str| {
        let t = Instant::now();
        a.sync.step(&a.ix, &|_| {}).unwrap();
        let sent = t.elapsed();
        let t = Instant::now();
        b.sync.step(&b.ix, &|_| {}).unwrap();
        let took = t.elapsed();
        let there = match b.ix.lock_ok().sets.get(&sid) {
            Some(s) => format!("the set with {} entries", s.entries.len()),
            None => "no such set".into(),
        };
        eprintln!(
            "figures: sync, {what}: sending campus {:.1} ms, taking campus {:.1} ms; the \
                 place holds {} bytes; the other campus has {there}",
            ms(sent),
            ms(took),
            bytes_in(&place)
        );
    };
    pass("first pass");
    let first = entry_id(0);
    a.ix.lock_ok()
        .set_entry_change_with(
            &op,
            &json!({"set": sid, "id": first, "name": "Changed for the sync"}),
            false,
        )
        .unwrap();
    pass("after one entry changed");
    let name =
        b.ix.lock_ok()
            .sets
            .get(&sid)
            .and_then(|s| s.entries.get(&first))
            .map(|e| e.name.clone());
    eprintln!("figures: sync, the changed entry at the other campus: {name:?}");
    eprintln!(
        "figures: sync, the sending campus's own state file: {} bytes",
        std::fs::metadata(la.join(META_DIR).join(STATE_FILE)).map_or(0, |m| m.len())
    );
    rss("at the end");
}

/// The same change made to an entry at two campuses, at two times, is one change, at
/// the later time; two changes each its own way are kept twice, each with its own
/// time, the second's id made of its content only. An entry kept before times were
/// has none, and loads.
#[test]
fn an_entry_says_when_it_changed() {
    let timed = |name: &str, at: u64| {
        let mut e = entry(E1, name);
        e["changed"] = json!(at);
        e
    };
    let set = |e: Value| rich(&[e], &[], json!({"": [E1, M1]}), 10);
    let base = set(timed("One", 100));
    // The same change at both, at two times: one entry, the later time, no second.
    let (mine, theirs) = (set(timed("One again", 300)), set(timed("One again", 200)));
    for (m, t) in [(&mine, &theirs), (&theirs, &mine)] {
        let (got, seconds) = merge_entries(&base, m, t);
        assert!(seconds.is_empty(), "{got:?}");
        assert_eq!(got.len(), 1);
        assert_eq!(got[E1]["changed"], 300);
        assert_eq!(got[E1]["name"], "One again");
    }
    // Each its own way: kept twice, each with its own time; the second's id the
    // same as for the same content without a time.
    let (mine, theirs) = (set(timed("North's", 300)), set(timed("South's", 200)));
    let (got, seconds) = merge_entries(&base, &mine, &theirs);
    assert_eq!(seconds.len(), 1);
    let (second, first) = &seconds[0];
    assert_eq!(first, E1);
    assert_eq!(
        (&got[E1]["name"], &got[E1]["changed"]),
        (&json!("South's"), &json!(200))
    );
    assert_eq!(
        (&got[second]["name"], &got[second]["changed"]),
        (&json!("North's"), &json!(300))
    );
    let (_, plain) = merge_entries(&base, &set(entry(E1, "North's")), &theirs);
    assert_eq!(&plain[0].0, second);
    // Kept before times were: none, and loads.
    let old = index::SetEntry::from_json(&entry(E1, "One")).unwrap();
    assert_eq!(old.changed, 0);
    assert!(old.to_json().get("changed").is_none());
}

/// Through two campuses: an entry changed the same way at both is one change at
/// both, at the later of the two times; changed each its own way, it is kept twice
/// at both, the second under the same id at both, each saying when it changed and
/// the second when the campus whose change it holds made it.
#[test]
fn an_entry_changed_at_two_campuses_keeps_its_times() {
    use sha2::{Digest, Sha256};
    let (_la, _lb, _p, a, b, top) = folder_pair("entry-times", [true, true]);
    let who = crate::server::Caller::local(&json!({}));
    let change = |c: &Campus, name: &str, at: u64| {
        let mut ix = c.ix.lock_ok();
        let v = ix
            .set_entry_change_with(&who, &json!({"set": top, "id": E1, "name": name}), false)
            .unwrap();
        assert!(v["changed"].as_u64().is_some_and(|t| t > 0), "{v}");
        // (A known time, as that campus's clock said it.)
        let s = ix.sets.get_mut(&top).unwrap();
        s.entries.get_mut(E1).unwrap().changed = at;
    };
    change(&a, "Hello", 1_000);
    change(&b, "Hello", 2_000);
    both(&a, &b);
    for c in [&a, &b] {
        let ix = c.ix.lock_ok();
        let s = &ix.sets[&top];
        assert!(s.entries.values().all(|e| e.conflict_of.is_none()));
        let e = &s.entries[E1];
        assert_eq!((e.name.as_str(), e.changed), ("Hello", 2_000));
    }

    change(&a, "North's", 3_000);
    change(&b, "South's", 4_000);
    both(&a, &b);
    let campus = |c: &Campus| c.sync.state.lock_ok().campus.clone();
    let (hi, hi_name, hi_at, lo_name, lo_at) = if campus(&a) > campus(&b) {
        (campus(&a), "North's", 3_000, "South's", 4_000)
    } else {
        (campus(&b), "South's", 4_000, "North's", 3_000)
    };
    let mut ids = Vec::new();
    for c in [&a, &b] {
        let ix = c.ix.lock_ok();
        let s = &ix.sets[&top];
        let second = s
            .entries
            .values()
            .find(|e| e.conflict_of.as_deref() == Some(E1))
            .expect("kept twice");
        let first = ix.entry_json(&s.entries[E1]);
        let sj = ix.entry_json(second);
        assert_eq!(
            (&first["name"], &first["changed"]),
            (&json!(lo_name), &json!(lo_at))
        );
        assert!(first.get("conflict_by").is_none());
        assert_eq!(
            (&sj["name"], &sj["changed"]),
            (&json!(hi_name), &json!(hi_at))
        );
        assert_eq!(sj["conflict_by"]["campus"], hi.as_str());
        assert_eq!(sj["conflict_by"]["at"], hi_at);
        ids.push(second.id.clone());
    }
    assert_eq!(ids[0], ids[1]);
    // (Made of the content alone: the time is not in it.)
    let plain = json!({"id": E1, "kind": "song", "name": hi_name});
    let made =
        idn_common::hex::hex(&Sha256::digest(format!("{E1}{}", canonical(&plain)).as_bytes())[..8]);
    assert_eq!(ids[0], made);
}

/// A delete taken in from another campus is listed among what sync deleted here,
/// with who made it, when, at which campus, and whether for every campus, through a
/// restart; one kept here says who made it and why it is kept; one left at its own
/// campus says who made it there, and that it was not for every campus.
#[test]
fn deletes_say_who_and_whether_for_every_campus() {
    // For every campus, deletes local at both: gone at the other, and listed there.
    let (_la, lb, _p, a, b, top) = folder_pair("deleted-ev", [true, true]);
    let l = id_of(&a.ix.lock_ok(), "Loop.mp4");
    delete_folder(&a, &top, F1);
    remove_entry(&a, &top, E2);
    a.ix.lock_ok().delete(&l, "DESK (ann)").unwrap();
    a.sync.deleted_by(
        &[F1.to_owned(), E2.to_owned(), l.clone()],
        "DESK (ann)",
        true,
    );
    both(&a, &b);
    assert!(b.ix.lock_ok().get(&l).is_none());
    let d = b.sync.deleted_here(&top).unwrap();
    let find = |id: &str| {
        d.iter()
            .find(|x| x["id"] == id)
            .cloned()
            .unwrap_or_else(|| panic!("{id}: {d:?}"))
    };
    let north = a.sync.state.lock_ok().campus.clone();
    for (id, what) in [(F1, "folder"), (E2, "entry"), (l.as_str(), "item")] {
        let x = find(id);
        assert_eq!(
            (&x["what"], &x["by"], &x["everywhere"], &x["campus"]),
            (
                &json!(what),
                &json!("DESK (ann)"),
                &json!(true),
                &json!(north)
            ),
            "{x}"
        );
        assert!(x["at"].as_u64().is_some_and(|t| t > 0), "{x}");
    }
    assert_eq!(find(E2)["name"], "Songs");
    assert_eq!(find(F1)["name"], "First half");
    assert_eq!(find(l.as_str())["name"], "Loop.mp4");
    // Kept through a restart.
    assert_eq!(SetSync::open(&lb, "South").deleted_here(&top).unwrap(), d);
    // A thing no synced set holds: nothing kept to say.
    a.sync
        .deleted_by(&["0000000000000bad".to_owned()], "DESK (ann)", true);
    {
        let st = a.sync.state.lock_ok();
        let k = &st.links[&top];
        assert!(
            k.ev.is_empty() && k.del.is_empty(),
            "{:?} {:?}",
            k.ev,
            k.del
        );
    }

    // Deletes travelling at both, not for every campus: listed so at the other.
    let (_la, _lb, _p, a, b, top) = folder_pair("deleted-travel", [false, false]);
    remove_entry(&a, &top, E1);
    a.sync.deleted_by(&[E1.to_owned()], "DESK (bob)", false);
    both(&a, &b);
    assert!(!b.ix.lock_ok().sets[&top].entries.contains_key(E1));
    let d = b.sync.deleted_here(&top).unwrap();
    assert_eq!(d.len(), 1, "{d:?}");
    assert_eq!(
        (&d[0]["id"], &d[0]["what"], &d[0]["by"], &d[0]["everywhere"]),
        (
            &json!(E1),
            &json!("entry"),
            &json!("DESK (bob)"),
            &json!(false)
        )
    );

    // Local at both, not for every campus: left here, let go of there, with who.
    let (_la, _lb, _p, a, b, [_w, o, top]) = pair("deleted-let-go", [true, true]);
    a.ix.lock_ok().delete(&o, "DESK (dee)").unwrap();
    both(&a, &b);
    let left = a.sync.left(&top).unwrap();
    let trashed = a.ix.lock_ok().trash().into_iter().find(|t| t.entry.id == o);
    assert_eq!(
        (&left[0]["by"], &left[0]["everywhere"], &left[0]["at"]),
        (
            &json!("DESK (dee)"),
            &json!(false),
            &json!(trashed.unwrap().at * 1000)
        )
    );
    let g = b.sync.gone_at(&o).expect("told");
    assert_eq!(
        (&g[0]["by"], &g[0]["everywhere"], &g[0]["kept"]),
        (&json!("DESK (dee)"), &json!(false), &json!("let_go"))
    );
    assert!(b.sync.deleted_here(&top).unwrap().is_empty());

    // Travelling there, local here: kept here as deletes stay local.
    let (_la, _lb, _p, a, b, [_w, o, _top]) = pair("deleted-kept", [false, true]);
    a.ix.lock_ok().delete(&o, "DESK (cy)").unwrap();
    both(&a, &b);
    let g = b.sync.gone_at(&o).expect("told");
    assert_eq!(
        (&g[0]["by"], &g[0]["everywhere"], &g[0]["kept"]),
        (&json!("DESK (cy)"), &json!(false), &json!("local"))
    );

    // For every campus, refused here: kept, and said so.
    let (_la, _lb, _p, a, b, top) = folder_pair("deleted-refused", [true, true]);
    b.sync.take_everywhere(&top, false).unwrap();
    let l = id_of(&a.ix.lock_ok(), "Loop.mp4");
    a.ix.lock_ok().delete(&l, "DESK (eve)").unwrap();
    a.sync
        .deleted_by(std::slice::from_ref(&l), "DESK (eve)", true);
    both(&a, &b);
    let g = b.sync.gone_at(&l).expect("told");
    assert_eq!(
        (&g[0]["by"], &g[0]["everywhere"], &g[0]["kept"]),
        (&json!("DESK (eve)"), &json!(true), &json!("refused"))
    );
}

/// The state kept before who deleted a thing and why it is kept were: each campus's
/// plain time loads, who and why not known; as kept now, all of it reads back.
#[test]
fn gone_kept_before_and_now_loads() {
    let top = "00000000000000aa";
    let mut links = Map::new();
    links.insert(
        top.to_owned(),
        json!({"mode": "both", "gone": {E1: {"c2": 123}}}),
    );
    let mut st = State::from_json(&json!({"campus": "c1", "name": "East", "links": links}));
    let l = st.links.get_mut(top).unwrap();
    assert_eq!(
        l.gone[E1]["c2"],
        Gone {
            at: 123,
            ..Gone::default()
        }
    );
    assert_eq!(
        l.gone_at(E1).unwrap()[0],
        json!({"campus": "c2", "name": null, "at": 123, "by": null, "everywhere": false,
                "kept": null})
    );
    assert!(l.del.is_empty() && l.deleted.is_empty());
    l.mark_gone(
        E2,
        "c2",
        Gone {
            at: 5,
            by: Some("DESK (ann)".into()),
            everywhere: true,
            kept: kept::REFUSED.into(),
        },
    );
    l.del
        .insert(E3.to_owned(), json!({"by": "DESK (ann)", "at": 7}));
    l.note_deleted(json!({"id": F1, "what": "folder", "name": "Music", "at": 9,
            "by": null, "campus": "c2", "everywhere": true}));
    let back = State::from_json(&st.to_json());
    let (was, now) = (&st.links[top], &back.links[top]);
    assert_eq!(was.gone, now.gone);
    assert_eq!(was.del, now.del);
    assert_eq!(was.deleted, now.deleted);
}

/// A place that runs its hook once, as the first file is written to it (a pass under
/// way, sending what it worked out).
struct HookPlace {
    inner: FolderPlace,
    hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl Place for HookPlace {
    fn put(&self, path: &str, data: &[u8]) -> io::Result<()> {
        let hook = self.hook.lock_ok().take();
        if let Some(h) = hook {
            h();
        }
        self.inner.put(path, data)
    }
    fn get(&self, path: &str) -> io::Result<Option<Vec<u8>>> {
        self.inner.get(path)
    }
    fn list(&self, dir: &str) -> io::Result<Vec<String>> {
        self.inner.list(dir)
    }
    fn exists(&self, path: &str) -> io::Result<bool> {
        self.inner.exists(path)
    }
    fn upload(&self, local: &Path, path: &str) -> io::Result<()> {
        self.inner.upload(local, path)
    }
    fn download(&self, path: &str, local: &Path) -> io::Result<()> {
        self.inner.download(path, local)
    }
}

/// A delete for every campus made while a pass sends what it worked out before: its
/// mark stays for the next pass, which sends it as a delete that travels (not as one
/// let go of here only).
#[test]
fn a_delete_made_while_a_pass_sends_keeps_its_mark() {
    let (la, lb, place) = (dir("mark-a"), dir("mark-b"), dir("mark-place"));
    std::fs::write(la.join("Welcome.mp4"), b"welcome").unwrap();
    std::fs::write(la.join("Outro.mp4"), b"outro").unwrap();
    let mut ix = Index::open(&la);
    ix.rescan();
    hash_all(&mut ix);
    let (w, o) = (id_of(&ix, "Welcome.mp4"), id_of(&ix, "Outro.mp4"));
    let top = make_set(&mut ix, "Easter", &[&w, &o]);
    let ix = Arc::new(Mutex::new(ix));
    let sync = Arc::new(SetSync::open(&la, "North"));
    let hooked = Arc::new(HookPlace {
        inner: FolderPlace::new(&*place),
        hook: Mutex::new(None),
    });
    sync.set_place(Some(hooked.clone() as Arc<dyn Place>));
    let b = Campus::new(&lb, "South", &place);
    sync.link_with(&ix.lock_ok(), &top, Some(Mode::Both), Some(true))
        .unwrap();
    b.sync
        .link_with(&b.ix.lock_ok(), &top, Some(Mode::Both), Some(true))
        .unwrap();
    let round = || {
        for _ in 0..3 {
            sync.step(&ix, &|_| {}).unwrap();
            sync.files_step(&ix, &|_| {}).unwrap();
            sync.step(&ix, &|_| {}).unwrap();
            b.round();
        }
    };
    round();
    assert!(b.ix.lock_ok().get(&o).is_some());
    // Something to send; while it is sent, the item deleted for every campus as a
    // request deletes it (the index held).
    ix.lock_ok().items.get_mut(&w).unwrap().title = "Hello".into();
    let (i2, s2, o2) = (ix.clone(), sync.clone(), o.clone());
    *hooked.hook.lock_ok() = Some(Box::new(move || {
        let mut ix = i2.lock_ok();
        ix.delete(&o2, "DESK (ann)").unwrap();
        s2.deleted_by(std::slice::from_ref(&o2), "DESK (ann)", true);
    }));
    sync.step(&ix, &|_| {}).unwrap();
    assert!(hooked.hook.lock_ok().is_none(), "nothing was sent");
    round();
    assert!(b.ix.lock_ok().get(&o).is_none(), "the delete stayed here");
    assert!(b.ix.lock_ok().trash().iter().any(|t| t.entry.id == o));
    assert!(sync.left(&top).unwrap().is_empty());
    let d = b.sync.deleted_here(&top).unwrap();
    assert_eq!(
        (&d[0]["id"], &d[0]["by"], &d[0]["everywhere"]),
        (&json!(o), &json!("DESK (ann)"), &json!(true))
    );
}
