use super::*;
use crate::Item;

fn ids(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

fn set(v: &[&str]) -> BTreeSet<String> {
    v.iter().map(|s| s.to_string()).collect()
}

fn item(id: &str, kind: &str, size: u64) -> Item {
    Item {
        id: id.into(),
        path: format!("{id}.bin"),
        kind: kind.into(),
        size,
        ..Item::default()
    }
}

/// A catalog of `items`, in id order as the library sends it.
fn catalog(mut items: Vec<Item>) -> Catalog {
    items.sort_by(|a, b| a.id.cmp(&b.id));
    Catalog {
        version: 1,
        items,
        ..Catalog::default()
    }
}

/// A copy of `size` bytes in `dir` as file `file`, last used at `used`.
fn copy(dir: &Path, file: &str, size: u64, used: u64) -> Copy {
    std::fs::write(dir.join(file), vec![0u8; size as usize]).unwrap();
    Copy {
        file: file.into(),
        size,
        sha256: None,
        used,
        unchecked: false,
    }
}

/// A list that can't be read (a folder in its place) is not saved over: the copies here are
/// taken up, none is removed and no pin changed until it can be; then its pins are back.
#[test]
fn a_list_that_cant_be_read_is_not_saved_over() {
    use idn_common::code::Code;
    let dir = idn_common::testing::TempDir::new("cache-unread");
    let id = "000000000000000a";
    let mut had = State::default();
    let one = copy(&dir, &format!("{id}.mp4"), 3, 7);
    had.copies.insert(id.into(), one);
    had.set_pins("show", "set", &ids(&[id])).unwrap();
    let file = dir.join(CACHE_FILE);
    std::fs::create_dir(&file).unwrap();

    let mut st = State::open(&dir).unwrap();
    assert!(st.unread.is() && st.copies.contains_key(id));
    assert_eq!(st.list_known(&dir).unwrap_err().code, Code::Busy);
    st.save(&dir);
    make_room(&dir, 0, &mut st);
    assert!(file.is_dir() && st.copies.contains_key(id));

    std::fs::remove_dir(&file).unwrap();
    had.save(&dir);
    st.unread.look_now();
    st.look_again(&dir);
    assert!(!st.unread.is() && st.pinned.contains(id));
    assert!(!st.copies[id].unchecked, "known from the list");
}

/// While many items change the whole catalog is read again after a rest, longer where it takes
/// long to come.
#[test]
fn a_catalog_that_takes_long_is_read_less_often() {
    assert_eq!(whole_rest(Duration::from_millis(200)), CATALOG_EVERY);
    assert_eq!(whole_rest(Duration::from_secs(8)), Duration::from_secs(80));
}

/// Pins by holder: pinned while any holder pins it; set, add and remove; the same set
/// again changes nothing; the bounds refused; an emptied holder frees its place.
#[test]
fn pins_are_kept_per_holder() {
    let mut st = State::default();
    let ch = st.set_pins("show", "set", &ids(&["a", "b"])).unwrap();
    assert_eq!((ch.count, ch.changed), (2, true));
    assert_eq!(ch.new, ids(&["a", "b"]));
    let ch = st.set_pins("titles", "add", &ids(&["b", "c"])).unwrap();
    assert_eq!(ch.new, ids(&["c"]), "b was pinned already");
    assert_eq!(st.pinned, set(&["a", "b", "c"]));
    // Removed by one holder, still pinned by the other.
    st.set_pins("show", "remove", &ids(&["b"])).unwrap();
    assert!(st.pinned.contains("b"));
    st.set_pins("titles", "remove", &ids(&["b"])).unwrap();
    assert!(!st.pinned.contains("b"));
    // The same list again: nothing changed.
    let ch = st.set_pins("show", "set", &ids(&["a"])).unwrap();
    assert_eq!((ch.count, ch.changed), (1, false));
    assert!(st.set_pins("show", "replace", &[]).is_err());
    // Too many for one holder.
    let many: Vec<String> = (0..=MAX_PINS).map(|i| format!("{i:016x}")).collect();
    assert!(st.set_pins("show", "set", &many).is_err());
    assert_eq!(st.pins["show"].len(), 1, "a refusal changes nothing");
    assert!(
        st.set_pins("show", "set", &many[..MAX_PINS])
            .is_ok_and(|c| c.count == MAX_PINS)
    );
    // Too many holders; one emptied makes room.
    st.set_pins("titles", "set", &[]).unwrap();
    assert!(!st.pins.contains_key("titles"));
    for h in 1..MAX_HOLDERS {
        st.set_pins(&format!("h{h}"), "set", &ids(&["z"])).unwrap();
    }
    assert!(st.set_pins("one more", "set", &ids(&["z"])).is_err());
    assert!(st.set_kinds("one more", &ids(&["font"])).is_err());
    // (Emptying an unknown holder needs no place.)
    assert!(st.set_pins("one more", "set", &[]).is_ok());
    st.set_pins("h1", "set", &[]).unwrap();
    assert!(st.set_pins("one more", "set", &ids(&["z"])).is_ok());
    assert!(st.set_pins(&"x".repeat(200), "set", &ids(&["z"])).is_err());
}

/// `cache.json`: pins and kinds by holder read back; a file with the one list from
/// before reads as holder "".
#[test]
fn the_file_keeps_pins_by_holder_and_reads_the_old_list() {
    let dir = idn_common::testing::TempDir::new("lib-cache-file");
    let old = json!({"pinned": ["a", "b"], "copies": [
        {"id": "a", "file": "a.mp4", "size": 3, "used": 9},
        {"id": "gone", "file": "gone.mp4", "size": 3},
    ]});
    std::fs::write(dir.join("a.mp4"), b"abc").unwrap();
    let st = State::from_json(&old, &dir);
    assert_eq!(st.pins[""], set(&["a", "b"]));
    assert_eq!(st.pinned.len(), 2);
    assert_eq!(st.copies.keys().collect::<Vec<_>>(), ["a"], "its file gone");
    let mut st = st;
    st.set_pins("titles", "set", &ids(&["c"])).unwrap();
    st.set_kinds("titles", &ids(&["font"])).unwrap();
    let back = State::from_json(&st.to_json(), &dir);
    assert_eq!(back.pins, st.pins);
    assert_eq!(back.kinds, st.kinds);
    assert_eq!(back.pinned, set(&["a", "b", "c"]));
    assert_eq!(back.copies["a"].used, 9);
}

/// Kinds pinned: every item of the kind, and new ones as the catalog shows them.
#[test]
fn kinds_pin_their_items_as_they_appear() {
    let dir = idn_common::testing::TempDir::new("lib-cache-kinds");
    let mut st = State::default();
    st.set_kinds("titles", &ids(&["font"])).unwrap();
    assert!(st.pinned.is_empty(), "no catalog yet");
    st.catalog = Some(catalog(vec![
        item("00000000000000f1", "font", 10),
        item("00000000000000a1", "video", 10),
    ]));
    st.catalog_changed(&dir);
    assert_eq!(st.pinned, set(&["00000000000000f1"]));
    if let Some(cat) = st.catalog.as_mut() {
        apply_changes(
            cat,
            vec![(
                "00000000000000f2".into(),
                Some(item("00000000000000f2", "font", 5)),
            )],
        );
    }
    st.catalog_changed(&dir);
    assert!(st.pinned.contains("00000000000000f2"));
    assert!(!st.pinned.contains("00000000000000a1"));
    let sp = st.space(Some("titles"), 100);
    assert_eq!((sp.pinned, sp.local, sp.not_local), (2, 0, 2));
    assert!(
        st.set_kinds("titles", &ids(&["k".repeat(40).as_str()]))
            .is_err()
    );
    assert!(st.set_kinds("titles", &[]).unwrap());
    assert!(st.pinned.is_empty());
}

/// An id merged into another answers as the kept item: its pin, its want and its
/// state; its copy moved to the kept item when it is the same file, else removed.
#[test]
fn aliases_answer_as_the_kept_item() {
    let dir = idn_common::testing::TempDir::new("lib-cache-aliases");
    let (keep, gone, other, odd) = (
        "000000000000000a",
        "000000000000000b",
        "000000000000000c",
        "000000000000000d",
    );
    let mut st = State::default();
    st.copies.insert(gone.into(), copy(&dir, "b.mp4", 4, 1));
    st.copies.insert(odd.into(), copy(&dir, "d.mp4", 9, 1));
    st.set_pins("show", "set", &ids(&[gone])).unwrap();
    st.wanted.push_back(gone.into());
    let mut k = item(keep, "video", 4);
    k.aliases = ids(&[gone, odd]);
    st.catalog = Some(catalog(vec![k, item(other, "video", 4)]));
    st.catalog_changed(&dir);
    assert_eq!(st.kept(gone), keep);
    assert_eq!(st.kept(other), other);
    assert_eq!(st.pinned, set(&[keep]));
    assert_eq!(st.wanted, [keep.to_owned()]);
    // The same file: moved, not fetched again. Another size: removed.
    assert_eq!(st.copies.keys().collect::<Vec<_>>(), [keep]);
    assert!(dir.join("b.mp4").is_file());
    assert!(!dir.join("d.mp4").exists());
    assert!(matches!(
        state_of(&dir, &st, &st.kept(gone)),
        ItemState::Local(p) if p == dir.join("b.mp4")
    ));
    // An alias that is an item again (unmerged) answers as itself.
    if let Some(cat) = st.catalog.as_mut() {
        apply_changes(cat, vec![(odd.into(), Some(item(odd, "video", 9)))]);
    }
    st.catalog_changed(&dir);
    assert_eq!(st.kept(odd), odd);
}

/// A merge told on the changes feed (the dropped id asked for answers with the kept
/// item): the dropped entry goes, the kept one is updated, the order kept.
#[test]
fn a_merge_on_the_feed_leaves_one_entry() {
    let (keep, gone) = ("000000000000000a", "000000000000000b");
    let mut cat = catalog(vec![
        item(keep, "video", 4),
        item(gone, "video", 4),
        item("000000000000000c", "video", 1),
    ]);
    let mut k = item(keep, "video", 4);
    k.aliases = ids(&[gone]);
    k.rev = 2;
    apply_changes(&mut cat, vec![(gone.into(), Some(k))]);
    let got: Vec<&str> = cat.items.iter().map(|i| i.id.as_str()).collect();
    assert_eq!(got, [keep, "000000000000000c"]);
    assert_eq!(cat.item(keep).map(|i| i.rev), Some(2));
    apply_changes(&mut cat, vec![("000000000000000c".into(), None)]);
    assert_eq!(cat.items.len(), 1);
}

/// States under the library's names; an id the cache knows nothing of is `not_local`
/// at once; pinned and not in the library: `missing`.
#[test]
fn states_say_the_librarys_names() {
    let dir = idn_common::testing::TempDir::new("lib-cache-states");
    let mut st = State::default();
    assert_eq!(state_of(&dir, &st, "ffffffffffffffff"), ItemState::NotLocal);
    st.set_pins("show", "set", &ids(&["ffffffffffffffff"]))
        .unwrap();
    assert_eq!(state_of(&dir, &st, "ffffffffffffffff"), ItemState::Waiting);
    st.catalog = Some(catalog(Vec::new()));
    assert_eq!(state_of(&dir, &st, "ffffffffffffffff"), ItemState::Missing);
    assert_eq!(ItemState::NotLocal.to_json(), json!({"state": "not_local"}));
    assert_eq!(
        ItemState::Fetching { done: 1, total: 2 }.to_json(),
        json!({"state": "fetching", "done": 1, "total": 2})
    );
    assert_eq!(
        ItemState::Failed("away".into()).to_json(),
        json!({"state": "failed", "why": "away"})
    );
    assert_eq!(ItemState::Local(PathBuf::new()).name(), "local");
    assert_eq!(ItemState::Waiting.name(), "waiting");
}

/// Over the cap: unpinned copies go, least recently used first; a pinned one never,
/// even when it alone is over. The space counts what is pinned and here.
#[test]
fn room_is_made_from_unpinned_copies_only() {
    let dir = idn_common::testing::TempDir::new("lib-cache-room");
    let mut st = State::default();
    st.copies.insert("p".into(), copy(&dir, "p.bin", 50, 1));
    st.copies.insert("old".into(), copy(&dir, "old.bin", 30, 2));
    st.copies.insert("new".into(), copy(&dir, "new.bin", 30, 3));
    st.set_pins("show", "set", &ids(&["p", "q"])).unwrap();
    let sp = st.space(None, 90);
    assert_eq!(
        sp,
        Space {
            pinned: 2,
            local: 1,
            not_local: 1,
            copies: 3,
            bytes_used: 110,
            cap: 90,
        }
    );
    make_room(&dir, 90, &mut st);
    assert!(!st.copies.contains_key("old") && !dir.join("old.bin").exists());
    assert!(st.copies.contains_key("new") && st.copies.contains_key("p"));
    make_room(&dir, 10, &mut st);
    assert_eq!(st.copies.keys().collect::<Vec<_>>(), ["p"]);
    assert!(dir.join("p.bin").is_file());
    assert_eq!(st.space(Some("nobody"), 10).pinned, 0);
}

/// A list that can't be read, or is gone: the copies there are taken up in a new one, and
/// known at the open after that too. Partial copies go, and of two copies of one item the
/// older. With a list, a copy it doesn't have goes.
#[test]
fn copies_outlive_their_list() {
    let dir = idn_common::testing::TempDir::new("lib-cache-list-lost");
    let (a, b) = ("000000000000000a", "000000000000000b");
    let at = |file: &str, t: u64| {
        std::fs::File::options()
            .write(true)
            .open(dir.join(file))
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(t))
            .unwrap();
    };
    std::fs::write(dir.join(format!("{a}.mp4")), b"one").unwrap();
    std::fs::write(dir.join(format!("{b}.mp4")), b"old").unwrap();
    std::fs::write(dir.join(format!("{b}-new.mp4")), b"newer").unwrap();
    std::fs::write(dir.join(format!("{b}.mp4.part")), b"p").unwrap();
    std::fs::write(dir.join("notes.txt"), b"not a copy").unwrap();
    at(&format!("{a}.mp4"), 1_000);
    at(&format!("{b}.mp4"), 2_000);
    at(&format!("{b}-new.mp4"), 3_000);
    let here = |st: &State| -> Vec<(String, u64, u64)> {
        let c = st.copies.iter();
        c.map(|(id, c)| (id.clone(), c.size, c.used)).collect()
    };
    let want = vec![(a.to_owned(), 3, 1_000), (b.to_owned(), 5, 3_000)];
    std::fs::write(dir.join(CACHE_FILE), b"{\"copies\": [").unwrap();
    for _ in 0..2 {
        assert_eq!(here(&State::open(&dir).unwrap()), want);
    }
    std::fs::remove_file(dir.join(CACHE_FILE)).unwrap();
    for _ in 0..2 {
        assert_eq!(here(&State::open(&dir).unwrap()), want);
    }
    assert!(!dir.join(format!("{b}.mp4")).exists());
    assert!(!dir.join(format!("{b}.mp4.part")).exists());
    assert!(dir.join("notes.txt").is_file());
    let extra = dir.join("000000000000000c.mp4");
    std::fs::write(&extra, b"x").unwrap();
    assert_eq!(here(&State::open(&dir).unwrap()), want);
    assert!(!extra.exists());
}

/// What is pinned outlives a list that is lost or damaged: its copies aren't removed to make
/// room. With its own copy damaged too, nothing is pinned until it is said again.
#[test]
fn pins_outlive_the_list() {
    let dir = idn_common::testing::TempDir::new("lib-cache-pins-kept");
    let a = "000000000000000a";
    std::fs::write(dir.join(format!("{a}.mp4")), b"one").unwrap();
    let mut st = State::open(&dir).unwrap();
    st.set_pins("show", "set", &ids(&[a, "000000000000000b"]))
        .unwrap();
    st.set_kinds("titles", &ids(&["font"])).unwrap();
    st.save(&dir);
    let (pins, kinds) = (st.pins.clone(), st.kinds.clone());
    std::fs::write(dir.join(CACHE_FILE), b"{\"pins\": {").unwrap();
    let st = State::open(&dir).unwrap();
    assert_eq!((&st.pins, &st.kinds), (&pins, &kinds));
    assert_eq!(st.pinned, set(&[a, "000000000000000b"]));
    std::fs::remove_file(dir.join(CACHE_FILE)).unwrap();
    let mut st = State::open(&dir).unwrap();
    assert_eq!((&st.pins, &st.kinds), (&pins, &kinds));
    make_room(&dir, 0, &mut st);
    assert!(st.copies.contains_key(a), "pinned");
    // The list, while there is one, is what counts.
    let old = std::fs::read(dir.join(PINS_FILE)).unwrap();
    st.set_pins("show", "set", &[]).unwrap();
    st.save(&dir);
    std::fs::write(dir.join(PINS_FILE), old).unwrap();
    assert!(State::open(&dir).unwrap().pins.is_empty());
    // Both damaged.
    for file in [CACHE_FILE, PINS_FILE] {
        std::fs::write(dir.join(file), b"{").unwrap();
    }
    let st = State::open(&dir).unwrap();
    assert!(st.pins.is_empty() && st.kinds.is_empty() && st.copies.contains_key(a));
}

/// A copy taken up without its list isn't used once its item's SHA-256 is known until it
/// has been read against it: kept when it matches, removed when not (another file of the
/// same size). One that can't be read stays unchecked.
#[test]
fn a_copy_taken_up_is_checked_before_it_is_used() {
    let dir = idn_common::testing::TempDir::new("lib-cache-check");
    let (a, b) = ("000000000000000a", "000000000000000b");
    std::fs::write(dir.join(format!("{a}.mp4")), b"one").unwrap();
    std::fs::write(dir.join(format!("{b}.mp4")), b"old").unwrap();
    State::open(&dir).unwrap();
    // (Still to be checked after the next open.)
    let mut st = State::open(&dir).unwrap();
    let local = |st: &State, id: &str| matches!(state_of(&dir, st, id), ItemState::Local(_));
    // No catalog: the hashes aren't known, the copies serve.
    assert!(local(&st, a) && local(&st, b) && st.next_check().is_none());
    let of = |id: &str, bytes: &[u8]| {
        let mut it = item(id, "video", 3);
        it.sha256 = Some(idn_open_protocol::hash::sha256_hex(bytes));
        it
    };
    st.catalog = Some(catalog(vec![of(a, b"one"), of(b, b"new")]));
    st.catalog_changed(&dir);
    assert_eq!(state_of(&dir, &st, a), ItemState::Waiting);
    assert_eq!(state_of(&dir, &st, b), ItemState::Waiting);
    // One that can't be read is left, and not tried again at once.
    let (id, file, want) = st.next_check().unwrap();
    assert_eq!(id, a);
    st.checked(&dir, &id, &file, &want, Err(io::Error::other("busy")));
    assert!(st.copies[a].unchecked && st.next_check().unwrap().0 == b);
    st.failed.clear();
    while let Some((id, file, want)) = st.next_check() {
        let read = crate::index::sha256_of(&dir.join(&file), 0);
        st.checked(&dir, &id, &file, &want, read);
    }
    assert!(local(&st, a) && !st.copies[a].unchecked);
    assert!(!st.copies.contains_key(b) && !dir.join(format!("{b}.mp4")).exists());
    assert!(!State::from_json(&st.to_json(), &dir).copies[a].unchecked);
}

/// A folder entry that can't be looked at is passed over: the others are taken up.
#[test]
fn a_bad_folder_entry_does_not_stop_the_copies_being_taken_up() {
    let dir = idn_common::testing::TempDir::new("lib-cache-bad-entry");
    let a = "000000000000000a";
    std::fs::write(dir.join(format!("{a}.mp4")), b"one").unwrap();
    let bad = std::iter::once(Err(io::Error::other("unreadable")));
    let got = take_up(&dir, bad.chain(std::fs::read_dir(&*dir).unwrap()));
    assert_eq!(got.keys().collect::<Vec<_>>(), [a]);
}

/// A copy whose file someone removed is no longer here and wanted again; not while the cache's
/// own list isn't there, which is its disk being away.
#[test]
fn a_copy_whose_file_is_gone_is_wanted_again() {
    let dir = idn_common::testing::TempDir::new("cache-gone");
    let id = "000000000000000a";
    let mut st = State::default();
    let one = copy(&dir, &format!("{id}.mp4"), 3, 7);
    st.copies.insert(id.into(), one);
    assert!(!st.gone(&dir, id), "its file is there");
    std::fs::remove_file(dir.join(format!("{id}.mp4"))).unwrap();
    assert!(!st.gone(&dir, id) && st.copies.contains_key(id));
    st.save(&dir);
    assert!(st.gone(&dir, id));
    assert!(!st.copies.contains_key(id));
    assert_eq!(st.wanted.iter().collect::<Vec<_>>(), [id]);
}

/// What is fetched next: the item asked for last, the list to fetch first in its order, the
/// other wanted ones, the pinned. Without a list, the wanted in the order asked for.
#[test]
fn a_list_to_fetch_first_comes_before_the_other_wanted_items() {
    let dir = idn_common::testing::TempDir::new("cache-first-order");
    let mut st = State::default();
    let all = ["a", "b", "c", "d", "e", "f", "g"];
    st.catalog = Some(catalog(all.map(|id| item(id, "video", 10)).to_vec()));
    st.set_pins("show", "set", &ids(&["a"])).unwrap();
    for id in ["b", "c", "d"] {
        st.want(id.into());
    }
    let order = |st: &mut State| {
        let mut got = Vec::new();
        while let Some(id) = st.next_fetch(1_000) {
            st.copies.insert(id.clone(), copy(&dir, &id, 10, 1));
            st.wanted.retain(|w| *w != id);
            got.push(id);
        }
        st.copies.clear();
        got
    };
    assert_eq!(order(&mut st), ["b", "c", "d", "a"], "as asked for");
    for id in ["b", "c", "d"] {
        st.want(id.into());
    }
    let (unknown, changed) = st
        .set_first(&ids(&["g", "nowhere", "e", "", "g", "c"]))
        .unwrap();
    assert_eq!((unknown, changed), (ids(&["nowhere"]), true));
    assert_eq!(st.first, ids(&["g", "nowhere", "e", "c"]));
    assert_eq!(order(&mut st), ["d", "g", "e", "c", "b", "a"]);
    // The same list again changes nothing; an empty one clears it; too long a one is refused.
    assert!(!st.set_first(&ids(&["g", "nowhere", "e", "c"])).unwrap().1);
    let many: Vec<String> = (0..=MAX_FIRST).map(|i| i.to_string()).collect();
    assert!(st.set_first(&many).is_err() && st.first.len() == 4);
    assert!(st.set_first(&[]).unwrap().1);
    assert_eq!(order(&mut st), ["a"]);
}

/// Room short: the list's end isn't fetched, and says why; its copies go after the other
/// unpinned ones, from its end, for the item asked for now.
#[test]
fn the_end_of_the_list_to_fetch_first_gives_way() {
    let dir = idn_common::testing::TempDir::new("cache-first-room");
    let mut st = State::default();
    let all = ["a", "b", "c", "old", "x"];
    st.catalog = Some(catalog(all.map(|id| item(id, "video", 10)).to_vec()));
    st.copies.insert("old".into(), copy(&dir, "old", 10, 1));
    st.set_first(&ids(&["a", "b", "c"])).unwrap();
    for id in ["a", "b", "c"] {
        assert_eq!(st.next_fetch(30).as_deref(), Some(id));
        st.copies.insert(id.into(), copy(&dir, id, 10, 2));
        make_room(&dir, 30, &mut st);
    }
    assert_eq!(st.copies.keys().collect::<Vec<_>>(), ["a", "b", "c"]);
    assert_eq!(st.next_fetch(30), None);
    // The item asked for now takes the place of the list's last, which isn't fetched again.
    st.want("x".into());
    assert_eq!(st.next_fetch(30).as_deref(), Some("x"));
    st.copies.insert("x".into(), copy(&dir, "x", 10, 3));
    st.wanted.clear();
    make_room(&dir, 30, &mut st);
    assert_eq!(st.copies.keys().collect::<Vec<_>>(), ["a", "b", "x"]);
    assert_eq!(st.next_fetch(30), None);
    assert_eq!(
        state_of(&dir, &st, "c"),
        ItemState::Failed(NO_ROOM_FIRST.into())
    );
    assert!(matches!(state_of(&dir, &st, "a"), ItemState::Local(_)));
    // One wanted after the list, no longer the last asked for, doesn't push it out.
    st.want("old".into());
    st.want("x".into());
    assert_eq!(st.next_fetch(30), None);
    assert_eq!(st.failed["old"].0, NO_ROOM_FIRST);
    // Asked for now, it is fetched at once.
    st.want("old".into());
    assert_eq!(st.next_fetch(30).as_deref(), Some("old"));
}

/// The list to fetch first is kept as the pins are: in the cache's list, and beside it.
#[test]
fn the_list_to_fetch_first_is_kept() {
    let dir = idn_common::testing::TempDir::new("cache-first-kept");
    let mut st = State::open(&dir).unwrap();
    st.set_first(&ids(&["b", "a"])).unwrap();
    st.want("c".into());
    st.save(&dir);
    let back = State::open(&dir).unwrap();
    assert_eq!(back.first, ids(&["b", "a"]));
    assert_eq!(back.first_kept, ids(&["b", "a"]));
    assert!(back.wanted.is_empty(), "wanted items are asked for anew");
    std::fs::remove_file(dir.join(CACHE_FILE)).unwrap();
    assert_eq!(State::open(&dir).unwrap().first, ids(&["b", "a"]));
}
