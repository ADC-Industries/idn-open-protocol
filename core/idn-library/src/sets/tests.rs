use super::*;
use std::path::PathBuf;
use std::sync::Arc;

fn who(role: &str, user: &str) -> Caller {
    Caller {
        machine: String::new(),
        fingerprint: String::new(),
        user: user.into(),
        role: role.into(),
    }
}

/// A role's name in a set's rights is the role only: a user of that name with another
/// role isn't named by it.
#[test]
fn a_role_in_rights_is_never_a_user_of_that_name() {
    let list = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
    assert!(listed(&list(&["admin"]), &who("admin", "")));
    assert!(!listed(&list(&["admin"]), &who("viewer", "admin")));
    assert!(!listed(&list(&["operator"]), &who("viewer", "operator")));
    assert!(listed(&list(&["alice"]), &who("viewer", "alice")));
    assert!(!listed(&list(&["alice"]), &who("alice", "")));
}

/// A library with four small media files `a` to `d`: the server, their ids in that
/// order, and its folder.
fn library(base: &idn_common::testing::TempDir) -> (Arc<LibraryServer>, Vec<String>, PathBuf) {
    let dir = base.join("library");
    std::fs::create_dir_all(&dir).unwrap();
    for n in ["a", "b", "c", "d"] {
        std::fs::write(dir.join(format!("{n}.mp4")), format!("the bytes of {n}")).unwrap();
    }
    let lib = LibraryServer::open(&dir, "Sets").unwrap();
    lib.rescan();
    let ids = {
        let ix = lib.index.lock_ok();
        ["a", "b", "c", "d"]
            .iter()
            .map(|n| ix.by_path(&format!("{n}.mp4")).unwrap().id.clone())
            .collect()
    };
    (lib, ids, dir)
}

fn ask(lib: &LibraryServer, w: &Caller, kind: &str, v: Value) -> Result<Value, String> {
    request(lib, w, kind, &v).expect("a sets request")
}

fn make(lib: &LibraryServer, w: &Caller, v: Value) -> String {
    ask(lib, w, kinds::SET_MAKE, v).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn one(lib: &LibraryServer, w: &Caller, id: &str) -> Value {
    ask(lib, w, kinds::SETS, json!({ "id": id })).unwrap()
}

/// The ids of list `v`: its strings, and the `"id"` of each object in it (the feed's
/// `[{"id", "rev"}]`).
fn strs(v: &Value) -> Vec<String> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(|x| x.as_str().or_else(|| x["id"].as_str()).map(str::to_owned))
        .collect()
}

/// The `set_changed` events for set `id` so far, as the feed says them.
fn told(lib: &LibraryServer, id: &str) -> Vec<Value> {
    let ix = lib.index.lock_ok();
    ix.changes(0)
        .0
        .iter()
        .filter(|c| c.kind == "set_changed" && c.id == id)
        .map(crate::server::event_json)
        .collect()
}

#[test]
fn sets_are_made_nested_listed_moved_and_never_inside_themselves() {
    let base = idn_common::testing::TempDir::new("lib-sets-tree");
    let (lib, _, _) = library(&base);
    let op = who("operator", "ann");
    let sunday = make(&lib, &op, json!({"name": "  Sunday "}));
    assert_eq!(one(&lib, &op, &sunday)["name"], "Sunday");
    assert_eq!(one(&lib, &op, &sunday)["rev"], 1);
    let songs = make(&lib, &op, json!({"name": "Songs", "parent": sunday}));
    let intro = make(&lib, &op, json!({"name": "Intro", "parent": songs}));
    let monday = make(&lib, &op, json!({"name": "Monday", "at": 0}));
    let all = ask(&lib, &op, kinds::SETS, json!({})).unwrap();
    assert_eq!(strs(&all["top"]), vec![monday.clone(), sunday.clone()]);
    assert_eq!(all["sets"].as_array().unwrap().len(), 4);
    assert_eq!(
        strs(&one(&lib, &op, &sunday)["children"]),
        vec![songs.clone()]
    );
    assert_eq!(one(&lib, &op, &sunday)["rev"], 2, "a child made changes it");
    // Never into itself or its own sets.
    for p in [&sunday, &songs, &intro] {
        let e = ask(
            &lib,
            &op,
            kinds::SET_CHANGE,
            json!({"id": sunday, "parent": p}),
        );
        assert!(e.unwrap_err().contains("inside itself"));
    }
    // Moved to the top, between the others; then reordered to the end.
    let v = ask(
        &lib,
        &op,
        kinds::SET_CHANGE,
        json!({"id": intro, "parent": null, "at": 1}),
    )
    .unwrap();
    assert_eq!(v["parent"], Value::Null);
    let top = |lib: &LibraryServer| strs(&ask(lib, &op, kinds::SETS, json!({})).unwrap()["top"]);
    assert_eq!(
        top(&lib),
        vec![monday.clone(), intro.clone(), sunday.clone()]
    );
    assert!(strs(&one(&lib, &op, &songs)["children"]).is_empty());
    ask(
        &lib,
        &op,
        kinds::SET_CHANGE,
        json!({"id": monday, "at": 99}),
    )
    .unwrap();
    assert_eq!(
        top(&lib),
        vec![intro.clone(), sunday.clone(), monday.clone()]
    );
    // Renamed; names checked.
    let v = ask(
        &lib,
        &op,
        kinds::SET_CHANGE,
        json!({"id": sunday, "name": "Sunday AM"}),
    )
    .unwrap();
    assert_eq!(v["name"], "Sunday AM");
    assert!(ask(&lib, &op, kinds::SET_MAKE, json!({"name": "  "})).is_err());
    assert!(ask(&lib, &op, kinds::SET_MAKE, json!({"name": "x".repeat(201)})).is_err());
    assert!(
        ask(
            &lib,
            &op,
            kinds::SET_MAKE,
            json!({"name": "x", "parent": "nope"})
        )
        .is_err()
    );
    // At most MAX_SET_DEPTH levels, a moved branch counted whole.
    let mut chain = vec![make(&lib, &op, json!({"name": "level 1"}))];
    for n in 2..=MAX_SET_DEPTH {
        let p = chain.last().unwrap().clone();
        chain.push(make(
            &lib,
            &op,
            json!({"name": format!("level {n}"), "parent": p}),
        ));
    }
    let deepest = chain.last().unwrap().clone();
    let e = ask(
        &lib,
        &op,
        kinds::SET_MAKE,
        json!({"name": "too deep", "parent": deepest}),
    );
    assert!(e.unwrap_err().contains("levels deep"));
    let e = ask(
        &lib,
        &op,
        kinds::SET_CHANGE,
        json!({"id": sunday, "parent": chain[MAX_SET_DEPTH - 2]}),
    );
    assert!(e.unwrap_err().contains("levels deep"), "Sunday has a child");
    ask(
        &lib,
        &op,
        kinds::SET_CHANGE,
        json!({"id": monday, "parent": chain[MAX_SET_DEPTH - 2]}),
    )
    .unwrap();
    // A viewer makes none and changes none, refused as for any other change.
    let no = |kind: &str, v: Value| ask(&lib, &who("viewer", ""), kind, v).unwrap_err();
    for (kind, v) in [
        (kinds::SET_MAKE, json!({"name": "v"})),
        (kinds::SET_MAKE, json!({"name": "v", "parent": sunday})),
        (kinds::SET_CHANGE, json!({"id": sunday, "name": "v"})),
        (kinds::SET_DELETE, json!({"id": sunday})),
        (
            kinds::SET_ITEMS,
            json!({"id": sunday, "how": "add", "ids": []}),
        ),
        (
            kinds::SET_ENTRY_MAKE,
            json!({"set": sunday, "kind": "show", "name": "v"}),
        ),
        (kinds::SET_FOLDER_MAKE, json!({"set": sunday, "name": "v"})),
    ] {
        assert_eq!(no(kind, v), LIBRARY_VIEWER, "{kind}");
    }
    lib.close().unwrap();
}

#[test]
fn owned_sets_and_rights() {
    let base = idn_common::testing::TempDir::new("lib-sets-rights");
    let (lib, _, _) = library(&base);
    let (admin, ann, bob, viewer) = (
        who("admin", ""),
        who("operator", "ann"),
        who("operator", "bob"),
        who("viewer", "val"),
    );
    // Owned: only with its holder, or by an administrator.
    let owned = make(&lib, &ann, json!({"name": "Owned", "holder": "show-app"}));
    let e = ask(
        &lib,
        &ann,
        kinds::SET_CHANGE,
        json!({"id": owned, "name": "Mine"}),
    );
    assert!(e.unwrap_err().contains("owned by show-app"));
    let e = ask(
        &lib,
        &ann,
        kinds::SET_MAKE,
        json!({"name": "In it", "parent": owned}),
    );
    assert!(e.unwrap_err().contains("owned by show-app"));
    ask(
        &lib,
        &ann,
        kinds::SET_CHANGE,
        json!({"id": owned, "holder": "show-app", "name": "Owned 2"}),
    )
    .unwrap();
    ask(
        &lib,
        &admin,
        kinds::SET_CHANGE,
        json!({"id": owned, "name": "Owned 3"}),
    )
    .unwrap();
    let e = ask(&lib, &bob, kinds::SET_DELETE, json!({"id": owned}));
    assert!(e.unwrap_err().contains("owned by"));
    // Handed to another holder: the first no longer changes it.
    let v = ask(
        &lib,
        &ann,
        kinds::SET_CHANGE,
        json!({"id": owned, "holder": "show-app", "new_holder": "other"}),
    )
    .unwrap();
    assert_eq!(v["holder"], "other");
    assert!(
        ask(
            &lib,
            &ann,
            kinds::SET_CHANGE,
            json!({"id": owned, "holder": "show-app", "name": "x"})
        )
        .is_err()
    );
    ask(
        &lib,
        &ann,
        kinds::SET_CHANGE,
        json!({"id": owned, "holder": "other", "name": "x"}),
    )
    .unwrap();

    // Rights on a top-level set hold for the sets under it.
    let staff = make(
        &lib,
        &admin,
        json!({"name": "Staff", "rights": {"see": ["operator"], "edit": ["ann"]}}),
    );
    let private = make(&lib, &admin, json!({"name": "Private", "parent": staff}));
    let seen = |w: &Caller| -> Vec<String> {
        ask(&lib, w, kinds::SETS, json!({})).unwrap()["sets"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["id"].as_str().unwrap().to_owned())
            .collect()
    };
    for s in [&staff, &private] {
        assert!(!seen(&viewer).contains(s));
        assert!(seen(&bob).contains(s));
        assert_eq!(
            ask(&lib, &viewer, kinds::SETS, json!({"id": s})).unwrap_err(),
            NO_SUCH_SET
        );
        let e = ask(
            &lib,
            &viewer,
            kinds::SET_CHANGE,
            json!({"id": s, "name": "v"}),
        );
        assert_eq!(e.unwrap_err(), NO_SUCH_SET);
    }
    assert!(!strs(&ask(&lib, &viewer, kinds::SETS, json!({})).unwrap()["top"]).contains(&staff));
    let e = ask(
        &lib,
        &bob,
        kinds::SET_CHANGE,
        json!({"id": private, "name": "Bob's"}),
    );
    assert!(e.unwrap_err().contains("not allowed"));
    ask(
        &lib,
        &ann,
        kinds::SET_CHANGE,
        json!({"id": private, "name": "Ann's"}),
    )
    .unwrap();
    let e = ask(
        &lib,
        &admin,
        kinds::SET_CHANGE,
        json!({"id": private, "rights": {"see": [], "edit": []}}),
    );
    assert!(e.unwrap_err().contains("top-level"));
    let e = ask(
        &lib,
        &ann,
        kinds::SET_CHANGE,
        json!({"id": staff, "rights": {"see": [], "edit": ["bob"]}}),
    );
    assert!(e.unwrap_err().contains("name yourself"));
    // Without rights: everyone sees, everyone but a viewer changes.
    let open = make(&lib, &bob, json!({"name": "Open"}));
    assert!(seen(&viewer).contains(&open));
    assert!(
        ask(
            &lib,
            &viewer,
            kinds::SET_CHANGE,
            json!({"id": open, "name": "v"})
        )
        .is_err()
    );
    // Moved out to the top level, a set keeps who could see it.
    let v = ask(
        &lib,
        &ann,
        kinds::SET_CHANGE,
        json!({"id": private, "parent": null}),
    )
    .unwrap();
    assert_eq!(v["rights"]["edit"], json!(["ann"]));
    assert!(!seen(&viewer).contains(&private));
    lib.close().unwrap();
}

#[test]
fn items_are_added_moved_removed_and_answered_as_they_are_now() {
    let base = idn_common::testing::TempDir::new("lib-sets-items");
    let (lib, ids, _) = library(&base);
    let (a, b, c, d) = (&ids[0], &ids[1], &ids[2], &ids[3]);
    let op = who("operator", "");
    let s = make(&lib, &op, json!({"name": "Service"}));
    let items = |v: &Value| strs(&v["items"]);
    let it = |v: Value| ask(&lib, &op, kinds::SET_ITEMS, v);
    let v = it(json!({"id": s, "how": "add", "ids": [a, b]})).unwrap();
    assert_eq!(items(&v), vec![a.clone(), b.clone()]);
    let v = it(json!({"id": s, "how": "add", "ids": [c], "at": 0})).unwrap();
    assert_eq!(items(&v), vec![c.clone(), a.clone(), b.clone()]);
    let rev = v["rev"].as_u64().unwrap();
    let v = it(json!({"id": s, "how": "add", "ids": [a]})).unwrap();
    assert_eq!(
        (items(&v).len() as u64, v["rev"].as_u64().unwrap()),
        (3, rev),
        "not twice, no change"
    );
    // Moved together, in the order they have in the set.
    let v = it(json!({"id": s, "how": "move", "ids": [b, c], "at": 0})).unwrap();
    assert_eq!(items(&v), vec![c.clone(), b.clone(), a.clone()]);
    assert!(
        it(json!({"id": s, "how": "move", "ids": [d]}))
            .unwrap_err()
            .contains(d.as_str())
    );
    let v = it(json!({"id": s, "how": "remove", "ids": [b]})).unwrap();
    assert_eq!(items(&v), vec![c.clone(), a.clone()]);
    let v = it(json!({"id": s, "how": "set", "ids": [d, a, b]})).unwrap();
    assert_eq!(items(&v), vec![d.clone(), a.clone(), b.clone()]);
    let e = it(json!({"id": s, "how": "add", "ids": ["00000000000000aa"]})).unwrap_err();
    assert!(e.contains("00000000000000aa"));
    assert!(it(json!({"id": s, "how": "sort", "ids": []})).is_err());

    // An attached item isn't listed on its own, nor added.
    {
        let mut ix = lib.index.lock_ok();
        let mut e = ix.get(b).cloned().unwrap();
        e.attached_to = Some(a.clone());
        e.role = "subtitle".into();
        ix.put(e);
    }
    assert_eq!(items(&one(&lib, &op, &s)), vec![d.clone(), a.clone()]);
    assert!(
        it(json!({"id": s, "how": "add", "ids": [b]}))
            .unwrap_err()
            .contains("attached")
    );

    // Deleted to the trash: gone from the answer, kept; restored: back in its place.
    lib.delete(d, "test", None).unwrap();
    assert_eq!(items(&one(&lib, &op, &s)), vec![a.clone()]);
    assert!(lib.index.lock_ok().sets[&s].items.contains(d));
    // (A whole new list keeps what is hidden.)
    it(json!({"id": s, "how": "set", "ids": [a]})).unwrap();
    lib.restore(d).unwrap();
    assert_eq!(items(&one(&lib, &op, &s)), vec![d.clone(), a.clone()]);

    // An id merged into another answers as the item kept, once.
    it(json!({"id": s, "how": "add", "ids": [c]})).unwrap();
    {
        let mut ix = lib.index.lock_ok();
        ix.take(c);
        ix.put_alias(c, a);
    }
    assert_eq!(items(&one(&lib, &op, &s)), vec![d.clone(), a.clone()]);
    let v = it(json!({"id": s, "how": "set", "ids": [c, d]})).unwrap();
    assert_eq!(items(&v), vec![a.clone(), d.clone()]);
    assert!(
        !lib.index.lock_ok().sets[&s].items.contains(c),
        "kept as the item it is now"
    );

    // A change against an older rev: refused with the set as it is now.
    let now = one(&lib, &op, &s);
    let e = it(json!({"id": s, "how": "remove", "ids": [a], "rev": 1})).unwrap_err();
    let (head, body) = e.split_once(' ').unwrap();
    assert_eq!(head, index::CHANGED_ELSEWHERE);
    assert_eq!(serde_json::from_str::<Value>(body).unwrap(), now);
    let v = it(json!({"id": s, "how": "remove", "ids": [a], "rev": 1, "overwrite": true})).unwrap();
    assert_eq!(items(&v), vec![d.clone()]);
    it(json!({"id": s, "how": "add", "ids": [a], "rev": v["rev"]})).unwrap();

    // The feed.
    let t = told(&lib, &s);
    assert_eq!(
        (t[0]["what"].as_str(), t[0]["rev"].as_u64()),
        (Some("made"), Some(1))
    );
    assert_eq!(t[1]["what"], "items");
    assert_eq!(t[1]["rev"], 2);
    assert_eq!(strs(&t[1]["added"]), vec![a.clone(), b.clone()]);
    assert_eq!(strs(&t[2]["added"]), vec![c.clone()]);
    assert_eq!(t[3]["what"], "order");
    assert_eq!(strs(&t[3]["order"]), vec![c.clone(), b.clone(), a.clone()]);
    assert_eq!(strs(&t[4]["removed"]), vec![b.clone()]);
    for (n, e) in t.iter().enumerate() {
        assert_eq!(e["rev"], n as u64 + 1, "each change raises rev by one: {e}");
    }
    lib.close().unwrap();
}

#[test]
fn deleting_a_set_moves_its_sets_up_or_takes_them_along() {
    let base = idn_common::testing::TempDir::new("lib-sets-delete");
    let (lib, ids, _) = library(&base);
    let op = who("operator", "");
    let top = make(&lib, &op, json!({"name": "Top"}));
    let mid = make(&lib, &op, json!({"name": "Mid", "parent": top}));
    let low = make(&lib, &op, json!({"name": "Low", "parent": mid}));
    let side = make(&lib, &op, json!({"name": "Side", "parent": top}));
    ask(
        &lib,
        &op,
        kinds::SET_ITEMS,
        json!({"id": mid, "how": "add", "ids": [ids[0]]}),
    )
    .unwrap();
    let v = ask(&lib, &op, kinds::SET_DELETE, json!({"id": mid})).unwrap();
    assert_eq!(strs(&v["deleted"]), vec![mid.clone()]);
    assert_eq!(
        strs(&one(&lib, &op, &top)["children"]),
        vec![low.clone(), side.clone()]
    );
    assert_eq!(one(&lib, &op, &low)["parent"], json!(top));
    assert!(lib.index.lock_ok().get(&ids[0]).is_some(), "items stay");
    let t = told(&lib, &mid);
    assert_eq!(t.last().unwrap()["what"], "deleted");
    assert_eq!(told(&lib, &low).last().unwrap()["what"], "moved");
    assert_eq!(told(&lib, &top).last().unwrap()["what"], "order");
    // A top-level set's sets go to the top level, in its place.
    let first = make(&lib, &op, json!({"name": "First", "at": 0}));
    ask(&lib, &op, kinds::SET_DELETE, json!({"id": top})).unwrap();
    let all = ask(&lib, &op, kinds::SETS, json!({})).unwrap();
    assert_eq!(
        strs(&all["top"]),
        vec![first.clone(), low.clone(), side.clone()]
    );
    // With its sets: the whole branch, unless one is another's.
    let x = make(&lib, &op, json!({"name": "X"}));
    let y = make(&lib, &op, json!({"name": "Y", "parent": x}));
    let z = make(
        &lib,
        &op,
        json!({"name": "Z", "parent": y, "holder": "show-app"}),
    );
    let e = ask(
        &lib,
        &op,
        kinds::SET_DELETE,
        json!({"id": x, "with_children": true}),
    );
    assert!(e.unwrap_err().contains("owned by"));
    let v = ask(
        &lib,
        &op,
        kinds::SET_DELETE,
        json!({"id": x, "with_children": true, "holder": "show-app"}),
    )
    .unwrap();
    assert_eq!(strs(&v["deleted"]), vec![x.clone(), y.clone(), z.clone()]);
    let all = ask(&lib, &op, kinds::SETS, json!({})).unwrap();
    assert_eq!(all["sets"].as_array().unwrap().len(), 3);
    assert_eq!(strs(&all["top"]), vec![first, low, side]);
    lib.close().unwrap();
}

#[test]
fn sets_survive_a_close_and_open() {
    let base = idn_common::testing::TempDir::new("lib-sets-reopen");
    let (lib, ids, dir) = library(&base);
    let op = who("operator", "ann");
    let s = make(&lib, &op, json!({"name": "Kept", "holder": "show-app"}));
    let r = make(
        &lib,
        &who("admin", ""),
        json!({"name": "Ruled", "rights": {"see": ["viewer"], "edit": ["ann"]}, "at": 0}),
    );
    make(
        &lib,
        &op,
        json!({"name": "Child", "parent": s, "holder": "show-app"}),
    );
    ask(
        &lib,
        &op,
        kinds::SET_ITEMS,
        json!({"id": s, "holder": "show-app", "how": "set", "ids": [ids[2], ids[0]]}),
    )
    .unwrap();
    let before = ask(&lib, &op, kinds::SETS, json!({})).unwrap();
    lib.close().unwrap();
    let lib = LibraryServer::open(&dir, "Sets").unwrap();
    let after = ask(&lib, &op, kinds::SETS, json!({})).unwrap();
    assert_eq!(after, before);
    assert_eq!(strs(&after["top"])[0], r);
    assert_eq!(
        strs(&one(&lib, &op, &s)["items"]),
        vec![ids[2].clone(), ids[0].clone()]
    );
    lib.close().unwrap();
}

/// An overwrite of a newer revision keeps the set as it was, as a version (seen only by
/// those who may see the set); one over the revision it saw, or that changes nothing,
/// keeps none. Given back (by its owner holder or an administrator, never a viewer),
/// its name, items and rights return, what it replaced kept in turn. The versions
/// survive a close and an open; once the set is gone, giving one back is refused.
#[test]
fn an_overwritten_set_comes_back_from_its_version() {
    let base = idn_common::testing::TempDir::new("lib-sets-replaced");
    let (lib, ids, dir) = library(&base);
    let (a, b, c) = (&ids[0], &ids[1], &ids[2]);
    let (admin, ann, bob, viewer) = (
        who("admin", ""),
        who("operator", "ann"),
        who("operator", "bob"),
        who("viewer", "val"),
    );
    let s = make(
        &lib,
        &admin,
        json!({"name": "Service", "holder": "show-app",
                "rights": {"see": ["operator"], "edit": ["ann", "bob"]}}),
    );
    ask(
        &lib,
        &ann,
        kinds::SET_ITEMS,
        json!({"id": s, "holder": "show-app", "how": "add", "ids": [a, b]}),
    )
    .unwrap();
    let seen = one(&lib, &ann, &s)["rev"].as_u64().unwrap();
    let versions = |lib: &LibraryServer, w: &Caller| -> Vec<Value> {
        lib.replaced(w, Some(s.as_str()))["versions"]
            .as_array()
            .unwrap()
            .clone()
    };
    // Over the revision it saw: nothing kept.
    ask(
        &lib,
        &ann,
        kinds::SET_CHANGE,
        json!({"id": s, "holder": "show-app", "name": "Service 2", "rev": seen,
                "overwrite": true}),
    )
    .unwrap();
    assert!(versions(&lib, &admin).is_empty());
    // Over a newer one: kept, for a rename and for its items.
    ask(
        &lib,
        &bob,
        kinds::SET_CHANGE,
        json!({"id": s, "holder": "show-app", "name": "Changed", "rev": seen,
                "overwrite": true}),
    )
    .unwrap();
    ask(
        &lib,
        &bob,
        kinds::SET_ITEMS,
        json!({"id": s, "holder": "show-app", "how": "set", "ids": [c], "rev": seen,
                "overwrite": true}),
    )
    .unwrap();
    // (One that changes nothing keeps nothing.)
    ask(
        &lib,
        &bob,
        kinds::SET_ITEMS,
        json!({"id": s, "holder": "show-app", "how": "add", "ids": [c], "rev": seen,
                "overwrite": true}),
    )
    .unwrap();
    let v = versions(&lib, &ann);
    assert_eq!(v.len(), 2);
    assert!(
        v.iter()
            .all(|r| r["what"] == "set" && r["of"] == json!(s) && r["by"] == "bob")
    );
    // A set the caller may not see: none of its versions.
    assert!(versions(&lib, &viewer).is_empty());

    // Given back: only with its holder (or by an administrator); never by a viewer;
    // not over a newer revision.
    let first = v.iter().find(|r| r["was"]["name"] == "Service 2").unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let e = lib
        .replaced_restore(&bob, &first, Rev::default(), None)
        .unwrap_err();
    assert!(e.contains("owned by"), "{e}");
    assert!(
        lib.replaced_restore(&viewer, &first, Rev::default(), Some("show-app"))
            .is_err()
    );
    let e = lib
        .replaced_restore(&bob, &first, Rev::seen(seen), Some("show-app"))
        .unwrap_err();
    assert!(e.starts_with(index::CHANGED_ELSEWHERE), "{e}");
    let now = lib
        .replaced_restore(&bob, &first, Rev::default(), Some("show-app"))
        .unwrap();
    assert_eq!(now["name"], "Service 2");
    assert_eq!(strs(&now["items"]), vec![a.clone(), b.clone()]);
    assert_eq!(now["rights"]["edit"], json!(["ann", "bob"]));
    assert_eq!(now["holder"], "show-app");
    assert_eq!(told(&lib, &s).last().unwrap()["what"], "restored");
    // What it replaced kept in turn; the version given back no longer kept.
    let v = versions(&lib, &ann);
    assert_eq!(v.len(), 2);
    assert!(v.iter().all(|r| r["id"] != json!(first)));
    assert!(
        v.iter()
            .any(|r| r["was"]["name"] == "Changed" && strs(&r["was"]["items"]) == [c.clone()])
    );

    // Kept through a close and an open.
    let before = versions(&lib, &admin);
    lib.close().unwrap();
    let lib = LibraryServer::open(&dir, "Sets").unwrap();
    assert_eq!(versions(&lib, &admin), before);
    // The set gone: those shown only to an administrator, and none given back; the deleted set
    // to who could see it.
    ask(&lib, &admin, kinds::SET_DELETE, json!({"id": s})).unwrap();
    let v = versions(&lib, &ann);
    assert_eq!((v.len(), &v[0]["deleted"]), (1, &json!(true)));
    assert_eq!(versions(&lib, &admin).len(), 3);
    let left = before[0]["id"].as_str().unwrap().to_owned();
    let e = lib
        .replaced_restore(&admin, &left, Rev::default(), None)
        .unwrap_err();
    assert!(e.contains("no longer"), "{e}");
    lib.close().unwrap();
}

fn id_of(v: &Value) -> String {
    v["id"].as_str().unwrap().to_owned()
}

/// The ids in list `k` of set answer `v`'s layout.
fn list(v: &Value, k: &str) -> Vec<String> {
    strs(&v["layout"][k])
}

fn folder(lib: &LibraryServer, w: &Caller, set: &str, name: &str, parent: &str) -> String {
    id_of(
        &ask(
            lib,
            w,
            kinds::SET_FOLDER_MAKE,
            json!({"set": set, "name": name, "parent": parent}),
        )
        .unwrap(),
    )
}

fn entry(lib: &LibraryServer, w: &Caller, v: Value) -> String {
    id_of(&ask(lib, w, kinds::SET_ENTRY_MAKE, v).unwrap())
}

/// Set `s` as `w` sees it, checked whole: each id of its entries, folders and media
/// items in exactly one list of its layout, nothing else there, a list for each
/// folder, and its items the layout's media items walked in order.
fn whole(lib: &LibraryServer, w: &Caller, s: &str) -> Value {
    let v = one(lib, w, s);
    let ids = |k: &str| -> Vec<String> {
        v[k].as_array()
            .unwrap()
            .iter()
            .map(|x| x["id"].as_str().unwrap().to_owned())
            .collect()
    };
    let (entries, folders, items) = (ids("entries"), ids("folders"), strs(&v["items"]));
    let mut all: Vec<String> = v["layout"]
        .as_object()
        .unwrap()
        .values()
        .flat_map(strs)
        .collect();
    let n = all.len();
    all.sort();
    all.dedup();
    assert_eq!(all.len(), n, "each id once: {v}");
    let mut want: Vec<String> = entries
        .iter()
        .chain(&folders)
        .chain(&items)
        .cloned()
        .collect();
    want.sort();
    assert_eq!(all, want, "{v}");
    for f in &folders {
        assert!(v["layout"][f.as_str()].is_array(), "a list for {f}: {v}");
    }
    let mut walked = Vec::new();
    let mut todo = vec![list(&v, "")];
    while let Some(l) = todo.last_mut() {
        if l.is_empty() {
            todo.pop();
            continue;
        }
        let x = l.remove(0);
        if folders.contains(&x) {
            todo.push(list(&v, &x));
        } else if items.contains(&x) {
            walked.push(x);
        }
    }
    assert_eq!(walked, items, "items in layout order: {v}");
    v
}

/// Entries: made (at a place, in a folder), answered in layout order, changed (a stale
/// `rev` refused with the entry as it is now; overwritten, the set as it was kept as a
/// version; one that changes nothing raises nothing), deleted (their items stay); the
/// refusals (kind, name, data, item, folder, rights, owner); the feed; `set_entries`
/// and `sets` by kind.
#[test]
fn entries_are_made_changed_and_deleted() {
    let base = idn_common::testing::TempDir::new("lib-sets-entries");
    let (lib, ids, _) = library(&base);
    let (a, b) = (&ids[0], &ids[1]);
    let (op, viewer) = (who("operator", "ann"), who("viewer", "val"));
    let s = make(&lib, &op, json!({"name": "Sunday"}));
    let v = ask(
        &lib,
        &op,
        kinds::SET_ENTRY_MAKE,
        json!({"set": s, "kind": "presentation", "name": " Welcome ", "item": a,
                "data": {"slides": 12}}),
    )
    .unwrap();
    assert_eq!(
        (&v["name"], &v["kind"], &v["item"], &v["data"], &v["rev"]),
        (
            &json!("Welcome"),
            &json!("presentation"),
            &json!(a),
            &json!({"slides": 12}),
            &json!(1)
        )
    );
    assert!(v.get("missing").is_none());
    let p1 = id_of(&v);
    assert!(index::is_id(&p1));
    let p2 = entry(
        &lib,
        &op,
        json!({"set": s, "kind": "playlist", "name": "Songs", "at": 0}),
    );
    let music = folder(&lib, &op, &s, "Music", "");
    let p3 = entry(
        &lib,
        &op,
        json!({"set": s, "kind": "playlist", "name": "Hymns", "folder": music}),
    );
    let set = whole(&lib, &op, &s);
    assert_eq!(list(&set, ""), [p2.clone(), p1.clone(), music.clone()]);
    assert_eq!(list(&set, &music), std::slice::from_ref(&p3));
    assert!(
        strs(&set["items"]).is_empty(),
        "an entry's item isn't one of the set's items"
    );
    let order: Vec<String> = set["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(id_of)
        .collect();
    assert_eq!(order, [p2.clone(), p1.clone(), p3.clone()]);

    // Refused.
    let mut deep = json!(1);
    for _ in 0..=index::MAX_DATA_DEPTH {
        deep = json!([deep]);
    }
    for (bad, why) in [
        (json!({"set": s, "kind": "Show", "name": "x"}), "kind"),
        (json!({"set": s, "kind": "", "name": "x"}), "kind"),
        (
            json!({"set": s, "kind": "k".repeat(33), "name": "x"}),
            "kind",
        ),
        (json!({"set": s, "kind": "show", "name": "  "}), "name"),
        (
            json!({"set": s, "kind": "show", "name": "x".repeat(201)}),
            "name",
        ),
        (
            json!({"set": s, "kind": "show", "name": "x", "data": "x".repeat(index::MAX_DATA)}),
            "data",
        ),
        (
            json!({"set": s, "kind": "show", "name": "x", "data": deep}),
            "data",
        ),
        (
            json!({"set": s, "kind": "show", "name": "x", "item": "00000000000000aa"}),
            "no such item",
        ),
        (
            json!({"set": s, "kind": "show", "name": "x", "folder": "00000000000000aa"}),
            "no such folder",
        ),
        (
            json!({"set": "00000000000000aa", "kind": "show", "name": "x"}),
            NO_SUCH_SET,
        ),
    ] {
        let e = ask(&lib, &op, kinds::SET_ENTRY_MAKE, bad.clone()).unwrap_err();
        assert!(e.contains(why), "{bad}: {e}");
    }
    let e = ask(
        &lib,
        &viewer,
        kinds::SET_ENTRY_MAKE,
        json!({"set": s, "kind": "show", "name": "x"}),
    )
    .unwrap_err();
    assert_eq!(e, LIBRARY_VIEWER);
    let owned = make(&lib, &op, json!({"name": "Owned", "holder": "show-app"}));
    let e = ask(
        &lib,
        &op,
        kinds::SET_ENTRY_MAKE,
        json!({"set": owned, "kind": "show", "name": "x"}),
    )
    .unwrap_err();
    assert!(e.contains("owned by show-app"), "{e}");
    entry(
        &lib,
        &op,
        json!({"set": owned, "holder": "show-app", "kind": "show", "name": "x"}),
    );

    // Changed.
    let change = |v: Value| ask(&lib, &op, kinds::SET_ENTRY_CHANGE, v);
    let v =
        change(json!({"set": s, "id": p1, "rev": 1, "name": "Welcome 2", "data": null})).unwrap();
    assert_eq!((&v["name"], &v["rev"]), (&json!("Welcome 2"), &json!(2)));
    assert!(v.get("data").is_none() && v["item"] == json!(a));
    let v = change(json!({"set": s, "id": p1, "item": b, "kind": "deck"})).unwrap();
    assert_eq!(
        (&v["item"], &v["kind"], &v["rev"]),
        (&json!(b), &json!("deck"), &json!(3))
    );
    let now = v.clone();
    // (Against an older rev: refused with the entry as it is now.)
    let e = change(json!({"set": s, "id": p1, "rev": 1, "name": "Old"})).unwrap_err();
    let (head, body) = e.split_once(' ').unwrap();
    assert_eq!(head, index::CHANGED_ELSEWHERE);
    assert_eq!(serde_json::from_str::<Value>(body).unwrap(), now);
    assert!(
        lib.replaced(&op, Some(s.as_str()))["versions"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    // (Overwritten: the set as it was kept as a version.)
    let v = change(
        json!({"set": s, "id": p1, "rev": 1, "overwrite": true, "name": "Old",
            "item": null}),
    )
    .unwrap();
    assert_eq!((&v["name"], &v["rev"]), (&json!("Old"), &json!(4)));
    assert!(v.get("item").is_none());
    let kept = lib.replaced(&op, Some(s.as_str()))["versions"].clone();
    assert_eq!(kept.as_array().unwrap().len(), 1);
    assert!(
        kept[0]["was"]["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["name"] == "Welcome 2")
    );
    // (Nothing changed: nothing raised.)
    let rev = one(&lib, &op, &s)["rev"].clone();
    let v = change(json!({"set": s, "id": p1, "name": "Old"})).unwrap();
    assert_eq!(v["rev"], 4);
    assert_eq!(one(&lib, &op, &s)["rev"], rev);
    for (bad, why) in [
        (json!({"set": s, "id": p1, "kind": "Bad"}), "kind"),
        (json!({"set": s, "id": p1, "name": ""}), "name"),
        (
            json!({"set": s, "id": p1, "item": "00000000000000aa"}),
            "no such item",
        ),
        (
            json!({"set": s, "id": "00000000000000aa", "name": "x"}),
            "no such entry",
        ),
    ] {
        let e = change(bad.clone()).unwrap_err();
        assert!(e.contains(why), "{bad}: {e}");
    }

    // By kind.
    let only = ask(
        &lib,
        &op,
        kinds::SET_ENTRIES,
        json!({"set": s, "kinds": ["playlist"]}),
    )
    .unwrap();
    let got: Vec<String> = only["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(id_of)
        .collect();
    assert_eq!(got, [p2.clone(), p3.clone()]);
    let top = ask(
        &lib,
        &viewer,
        kinds::SET_ENTRIES,
        json!({"set": s, "folder": ""}),
    )
    .unwrap();
    let got: Vec<String> = top["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(id_of)
        .collect();
    assert_eq!(got, [p2.clone(), p1.clone()]);
    let inside = ask(
        &lib,
        &op,
        kinds::SET_ENTRIES,
        json!({"set": s, "folder": music}),
    )
    .unwrap();
    assert_eq!(inside["entries"][0]["id"], json!(p3));
    assert!(
        ask(
            &lib,
            &op,
            kinds::SET_ENTRIES,
            json!({"set": s, "folder": "00000000000000aa"})
        )
        .is_err()
    );
    let v = ask(&lib, &op, kinds::SETS, json!({"id": s, "kinds": ["deck"]})).unwrap();
    assert_eq!(
        (v["entries"].as_array().unwrap().len(), &v["entries_all"]),
        (1, &json!(3))
    );
    assert_eq!(v["entries"][0]["id"], json!(p1));

    // Deleted: all or nothing; their items stay.
    let del = |v: Value| ask(&lib, &op, kinds::SET_ENTRY_DELETE, v);
    let e = del(json!({"set": s, "ids": [p2, "00000000000000aa"]})).unwrap_err();
    assert!(e.contains("00000000000000aa"), "{e}");
    assert_eq!(one(&lib, &op, &s)["entries"].as_array().unwrap().len(), 3);
    let v = del(json!({"set": s, "ids": [p2, p3, p2]})).unwrap();
    assert_eq!(strs(&v["deleted"]), [p2.clone(), p3.clone()]);
    let set = whole(&lib, &op, &s);
    assert_eq!(list(&set, ""), [p1.clone(), music.clone()]);
    assert!(list(&set, &music).is_empty());
    assert!(lib.index.lock_ok().get(a).is_some());

    // The feed: entries added, changed, removed; each change its own rev.
    let t: Vec<Value> = told(&lib, &s)
        .into_iter()
        .filter(|e| e["what"] == "entries")
        .collect();
    assert_eq!(strs(&t[0]["added"]), std::slice::from_ref(&p1));
    assert!(strs(&t[0]["removed"]).is_empty() && strs(&t[0]["changed"]).is_empty());
    let last = t.last().unwrap();
    assert_eq!(strs(&last["removed"]), [p2.clone(), p3.clone()]);
    let all = told(&lib, &s);
    for (n, e) in all.iter().enumerate() {
        assert_eq!(e["rev"], n as u64 + 1, "each change raises rev by one: {e}");
    }
    lib.close().unwrap();
}

/// The layout holds every entry, folder and media item once through every change of
/// the set's items: new ones at the top's end (or in the folder `add` names), the
/// order asked for kept inside each folder, removed ones gone; `items` the layout's
/// walk. A set with no entries and no folders: its layout is its items.
#[test]
fn set_items_keep_the_layout_whole() {
    let base = idn_common::testing::TempDir::new("lib-sets-layout-items");
    let (lib, ids, _) = library(&base);
    let (a, b, c, d) = (&ids[0], &ids[1], &ids[2], &ids[3]);
    let op = who("operator", "");
    let plain = make(&lib, &op, json!({"name": "Plain"}));
    let v = ask(
        &lib,
        &op,
        kinds::SET_ITEMS,
        json!({"id": plain, "how": "set", "ids": [c, a]}),
    )
    .unwrap();
    assert_eq!(v["layout"], json!({"": [c, a]}));
    assert!(v["entries"].as_array().unwrap().is_empty());
    assert!(v["folders"].as_array().unwrap().is_empty());

    let s = make(&lib, &op, json!({"name": "Service"}));
    let e = entry(
        &lib,
        &op,
        json!({"set": s, "kind": "show", "name": "Welcome"}),
    );
    let f = folder(&lib, &op, &s, "Songs", "");
    let it = |v: Value| ask(&lib, &op, kinds::SET_ITEMS, v).unwrap();
    it(json!({"id": s, "how": "add", "ids": [a, b]}));
    let v = whole(&lib, &op, &s);
    assert_eq!(list(&v, ""), [e.clone(), f.clone(), a.clone(), b.clone()]);
    // Into a folder: walked where the folder stands.
    it(json!({"id": s, "how": "add", "ids": [c], "folder": f}));
    let v = whole(&lib, &op, &s);
    assert_eq!(list(&v, &f), std::slice::from_ref(c));
    assert_eq!(strs(&v["items"]), [c.clone(), a.clone(), b.clone()]);
    let at = v["layout_at"].as_u64().unwrap();
    // Moved inside the folder.
    ask(
        &lib,
        &op,
        kinds::SET_LAYOUT,
        json!({"set": s, "move": [a], "to": f}),
    )
    .unwrap();
    it(json!({"id": s, "how": "move", "ids": [c], "at": 1}));
    let v = whole(&lib, &op, &s);
    assert_eq!(list(&v, &f), [a.clone(), c.clone()]);
    it(json!({"id": s, "how": "move", "ids": [c], "at": 0}));
    let v = whole(&lib, &op, &s);
    assert_eq!(list(&v, &f), [c.clone(), a.clone()]);
    assert_eq!(list(&v, ""), [e.clone(), f.clone(), b.clone()]);
    assert!(v["layout_at"].as_u64().unwrap() > at, "an order changed");
    // Removed: gone from the layout.
    it(json!({"id": s, "how": "remove", "ids": [a]}));
    let v = whole(&lib, &op, &s);
    assert_eq!(list(&v, &f), std::slice::from_ref(c));
    // A whole new list: each stays in its folder, a new one at the top.
    it(json!({"id": s, "how": "set", "ids": [d, b, c]}));
    let v = whole(&lib, &op, &s);
    assert_eq!(list(&v, ""), [e.clone(), f.clone(), d.clone(), b.clone()]);
    assert_eq!(list(&v, &f), std::slice::from_ref(c));
    assert_eq!(strs(&v["items"]), [c.clone(), d.clone(), b.clone()]);
    // A trashed item: out of the answer, kept in its place.
    lib.delete(d, "test", None).unwrap();
    let v = whole(&lib, &op, &s);
    assert_eq!(list(&v, ""), [e.clone(), f.clone(), b.clone()]);
    lib.restore(d).unwrap();
    let v = whole(&lib, &op, &s);
    assert_eq!(list(&v, ""), [e.clone(), f.clone(), d.clone(), b.clone()]);
    // Refused: a folder that isn't one; too many with the entries counted.
    let r = ask(
        &lib,
        &op,
        kinds::SET_ITEMS,
        json!({"id": s, "how": "add", "ids": [a], "folder": "00000000000000aa"}),
    );
    assert!(r.unwrap_err().contains("no such folder"));
    {
        let mut ix = lib.index.lock_ok();
        let x = ix.sets.get_mut(&s).unwrap();
        for n in 0..MAX_SET_ITEMS - 4 {
            let id = format!("{n:016x}");
            x.entries.insert(
                id.clone(),
                SetEntry {
                    id,
                    kind: "show".into(),
                    name: "x".into(),
                    ..Default::default()
                },
            );
        }
        x.settle();
    }
    let r = ask(
        &lib,
        &op,
        kinds::SET_ITEMS,
        json!({"id": s, "how": "add", "ids": [a]}),
    );
    assert!(r.unwrap_err().contains("at most"));
    let r = ask(
        &lib,
        &op,
        kinds::SET_ENTRY_MAKE,
        json!({"set": s, "kind": "show", "name": "one too many"}),
    );
    assert!(r.unwrap_err().contains("at most"));
    lib.close().unwrap();
}

/// Folders: made, renamed, nested at most `MAX_SET_FOLDER_DEPTH` deep and
/// `MAX_SET_FOLDERS` in a set; deleted with what they hold moving up in their place,
/// or with it (entries and folders deleted, media items out of the set).
#[test]
fn folders_are_made_renamed_and_deleted_both_ways() {
    let base = idn_common::testing::TempDir::new("lib-sets-folders");
    let (lib, ids, _) = library(&base);
    let (a, b, c) = (&ids[0], &ids[1], &ids[2]);
    let (op, viewer) = (who("operator", "ann"), who("viewer", ""));
    let s = make(&lib, &op, json!({"name": "Service"}));
    let f = folder(&lib, &op, &s, "Songs", "");
    let g = folder(&lib, &op, &s, "Slow", &f);
    let e1 = entry(
        &lib,
        &op,
        json!({"set": s, "kind": "show", "name": "One", "folder": f}),
    );
    let e2 = entry(
        &lib,
        &op,
        json!({"set": s, "kind": "show", "name": "Two", "folder": g}),
    );
    let it = |v: Value| ask(&lib, &op, kinds::SET_ITEMS, v).unwrap();
    it(json!({"id": s, "how": "add", "ids": [a]}));
    it(json!({"id": s, "how": "add", "ids": [b], "folder": f}));
    it(json!({"id": s, "how": "add", "ids": [c], "folder": g}));
    let v = whole(&lib, &op, &s);
    assert_eq!(list(&v, ""), [f.clone(), a.clone()]);
    assert_eq!(list(&v, &f), [g.clone(), e1.clone(), b.clone()]);
    assert_eq!(list(&v, &g), [e2.clone(), c.clone()]);
    let fs = v["folders"].as_array().unwrap();
    assert_eq!(fs[1]["parent"], json!(f));
    assert!(fs[0].get("parent").is_none());

    // Renamed; refused.
    let r = ask(
        &lib,
        &op,
        kinds::SET_FOLDER_CHANGE,
        json!({"set": s, "id": g, "name": "Quiet"}),
    )
    .unwrap();
    assert_eq!(r["name"], "Quiet");
    assert_eq!(told(&lib, &s).last().unwrap()["what"], "layout");
    for (kind, bad, why) in [
        (
            kinds::SET_FOLDER_CHANGE,
            json!({"set": s, "id": g, "name": " "}),
            "name",
        ),
        (
            kinds::SET_FOLDER_CHANGE,
            json!({"set": s, "id": "00000000000000aa", "name": "x"}),
            "no such folder",
        ),
        (
            kinds::SET_FOLDER_MAKE,
            json!({"set": s, "name": "x", "parent": "00000000000000aa"}),
            "no such folder",
        ),
        (
            kinds::SET_FOLDER_MAKE,
            json!({"set": s, "name": "x".repeat(201)}),
            "name",
        ),
        (
            kinds::SET_FOLDER_DELETE,
            json!({"set": s, "id": "00000000000000aa"}),
            "no such folder",
        ),
    ] {
        let e = ask(&lib, &op, kind, bad.clone()).unwrap_err();
        assert!(e.contains(why), "{bad}: {e}");
    }
    let e = ask(
        &lib,
        &viewer,
        kinds::SET_FOLDER_MAKE,
        json!({"set": s, "name": "x"}),
    )
    .unwrap_err();
    assert_eq!(e, LIBRARY_VIEWER);

    // At most so deep.
    let mut chain = vec![folder(&lib, &op, &s, "level 1", "")];
    for n in 2..=MAX_SET_FOLDER_DEPTH {
        let p = chain.last().unwrap().clone();
        chain.push(folder(&lib, &op, &s, &format!("level {n}"), &p));
    }
    let e = ask(
        &lib,
        &op,
        kinds::SET_FOLDER_MAKE,
        json!({"set": s, "name": "too deep", "parent": chain.last().unwrap()}),
    )
    .unwrap_err();
    assert!(e.contains("levels deep"), "{e}");
    whole(&lib, &op, &s);

    // Deleted: what it holds moves up, in its place.
    let v = ask(
        &lib,
        &op,
        kinds::SET_FOLDER_DELETE,
        json!({"set": s, "id": g}),
    )
    .unwrap();
    assert_eq!(strs(&v["deleted"]), std::slice::from_ref(&g));
    assert!(strs(&v["removed"]).is_empty());
    let v = whole(&lib, &op, &s);
    assert_eq!(list(&v, &f), [e2.clone(), c.clone(), e1.clone(), b.clone()]);
    assert!(v["layout"].get(g.as_str()).is_none());
    // With what it holds: its entries and folders deleted, its media items out of the
    // set (still in the library).
    let h = folder(&lib, &op, &s, "Inner", &f);
    ask(
        &lib,
        &op,
        kinds::SET_LAYOUT,
        json!({"set": s, "move": [e2, c], "to": h}),
    )
    .unwrap();
    let seq = lib.index.lock_ok().seq();
    let v = ask(
        &lib,
        &op,
        kinds::SET_FOLDER_DELETE,
        json!({"set": s, "id": f, "with_contents": true}),
    )
    .unwrap();
    let mut deleted = strs(&v["deleted"]);
    deleted.sort();
    let mut want = vec![f.clone(), h.clone(), e1.clone(), e2.clone()];
    want.sort();
    assert_eq!(deleted, want);
    let mut removed = strs(&v["removed"]);
    removed.sort();
    let mut want = vec![b.clone(), c.clone()];
    want.sort();
    assert_eq!(removed, want);
    let v = whole(&lib, &op, &s);
    assert_eq!(strs(&v["items"]), std::slice::from_ref(a));
    assert!(v["entries"].as_array().unwrap().is_empty());
    assert!(lib.index.lock_ok().get(b).is_some() && lib.index.lock_ok().get(c).is_some());
    let whats: Vec<Value> = told(&lib, &s)
        .into_iter()
        .filter(|e| e["seq"].as_u64().unwrap() > seq)
        .map(|e| e["what"].clone())
        .collect();
    assert_eq!(whats, [json!("layout"), json!("entries"), json!("items")]);

    // At most so many.
    {
        let mut ix = lib.index.lock_ok();
        let x = ix.sets.get_mut(&s).unwrap();
        for n in x.folders.len()..MAX_SET_FOLDERS {
            let id = format!("{:016x}", 0xf000_0000u64 + n as u64);
            x.folders.insert(
                id.clone(),
                SetFolder {
                    id,
                    name: "x".into(),
                    parent: None,
                    ..Default::default()
                },
            );
        }
        x.settle();
    }
    let e = ask(
        &lib,
        &op,
        kinds::SET_FOLDER_MAKE,
        json!({"set": s, "name": "one too many"}),
    )
    .unwrap_err();
    assert!(e.contains("at most"), "{e}");
    lib.close().unwrap();
}

/// `set_layout`: moves (a folder never into itself or a folder in it, nor deeper than
/// allowed) and a list given whole (all it shows, nothing else); the change stamped
/// with when and by whom; one sent having seen an older layout still holds, and says
/// which layout it replaced, in its answer and on the feed.
#[test]
fn set_layout_moves_orders_and_says_what_it_replaced() {
    let base = idn_common::testing::TempDir::new("lib-sets-layout");
    let (lib, ids, _) = library(&base);
    let (a, b, c) = (&ids[0], &ids[1], &ids[2]);
    let (ann, bob) = (who("operator", "ann"), who("operator", "bob"));
    let s = make(&lib, &ann, json!({"name": "Service"}));
    let f = folder(&lib, &ann, &s, "Songs", "");
    let g = folder(&lib, &ann, &s, "Slow", &f);
    let e = entry(
        &lib,
        &ann,
        json!({"set": s, "kind": "show", "name": "Welcome"}),
    );
    ask(
        &lib,
        &ann,
        kinds::SET_ITEMS,
        json!({"id": s, "how": "add", "ids": [a, b, c]}),
    )
    .unwrap();
    let lay = |w: &Caller, v: Value| ask(&lib, w, kinds::SET_LAYOUT, v);

    // Never into itself or a folder in it; unknown ids and folders refused.
    for to in [&f, &g] {
        let r = lay(&ann, json!({"set": s, "move": [f], "to": to}));
        assert!(r.unwrap_err().contains("itself"));
    }
    let r = lay(
        &ann,
        json!({"set": s, "move": ["00000000000000aa"], "to": ""}),
    );
    assert!(r.unwrap_err().contains("00000000000000aa"));
    let r = lay(
        &ann,
        json!({"set": s, "move": [a], "to": "00000000000000aa"}),
    );
    assert!(r.unwrap_err().contains("no such folder"));
    assert!(lay(&ann, json!({"set": s})).is_err());
    // Not deeper than allowed, the moved branch counted whole.
    let mut chain = vec![folder(&lib, &ann, &s, "level 1", "")];
    for n in 2..MAX_SET_FOLDER_DEPTH {
        let p = chain.last().unwrap().clone();
        chain.push(folder(&lib, &ann, &s, &format!("level {n}"), &p));
    }
    let r = lay(
        &ann,
        json!({"set": s, "move": [f], "to": chain.last().unwrap()}),
    );
    assert!(r.unwrap_err().contains("levels deep"));

    // Moved, in the order given, at a place.
    let v = lay(&ann, json!({"set": s, "move": [c, e], "to": g})).unwrap();
    assert_eq!(list(&v, &g), [c.clone(), e.clone()]);
    let v = lay(&ann, json!({"set": s, "move": [b], "to": g, "at": 1})).unwrap();
    assert_eq!(list(&v, &g), [c.clone(), b.clone(), e.clone()]);
    assert_eq!(strs(&v["items"]), [c.clone(), b.clone(), a.clone()]);
    assert_eq!(v["layout_by"], json!({"user": "ann"}));
    let v = whole(&lib, &ann, &s);
    // A list given whole.
    let r = lay(&ann, json!({"set": s, "folder": g, "order": [e, c]}));
    assert!(r.unwrap_err().contains("every id"));
    let r = lay(&ann, json!({"set": s, "folder": g, "order": [e, c, b, a]}));
    assert!(r.unwrap_err().contains("every id"));
    let v2 = lay(
        &ann,
        json!({"set": s, "folder": g, "order": [e, c, b], "holder": "show-app"}),
    )
    .unwrap();
    assert_eq!(list(&v2, &g), [e.clone(), c.clone(), b.clone()]);
    assert_eq!(
        v2["layout_by"],
        json!({"holder": "show-app", "user": "ann"})
    );
    assert!(v2["layout_at"].as_u64() > v["layout_at"].as_u64());
    assert!(v2.get("replaced").is_none());
    // (A trashed item in that list: kept in its place, not named.)
    lib.delete(c, "test", None).unwrap();
    lay(&ann, json!({"set": s, "folder": g, "order": [b, e]})).unwrap();
    lib.restore(c).unwrap();
    let v = whole(&lib, &ann, &s);
    assert_eq!(list(&v, &g), [b.clone(), e.clone(), c.clone()]);
    // (Nothing changed: nothing told.)
    let rev = v["rev"].clone();
    let n = told(&lib, &s).len();
    lay(&ann, json!({"set": s, "move": [a], "to": "", "at": 1})).unwrap();
    assert_eq!(one(&lib, &ann, &s)["rev"], rev);
    assert_eq!(told(&lib, &s).len(), n);

    // Ann saw this layout; Bob gives the folder's list an order; Ann's order of it
    // still holds, and says Bob's was replaced. A move of hers replaces nothing.
    let seen = v["layout_at"].as_u64().unwrap();
    let bobs = lay(
        &bob,
        json!({"set": s, "folder": g, "order": [c, b, e], "layout_at": seen}),
    )
    .unwrap();
    assert!(bobs.get("replaced").is_none());
    let bob_at = bobs["layout_at"].as_u64().unwrap();
    let v = lay(
        &ann,
        json!({"set": s, "folder": g, "order": [e, c, b], "layout_at": seen}),
    )
    .unwrap();
    assert_eq!(
        v["replaced"],
        json!({"at": bob_at, "by": {"user": "bob"}, "folder": g})
    );
    assert_eq!(list(&v, &g), [e.clone(), c.clone(), b.clone()]);
    let last = told(&lib, &s).last().unwrap().clone();
    assert_eq!(last["what"], "layout");
    assert_eq!(last["replaced"], v["replaced"]);
    assert_eq!(strs(&last["ordered"]), std::slice::from_ref(&g));
    assert!(strs(&last["moved"]).is_empty());
    let v = lay(
        &ann,
        json!({"set": s, "move": [a], "to": g, "layout_at": seen}),
    )
    .unwrap();
    assert!(v.get("replaced").is_none());
    assert_eq!(list(&v, &g), [e.clone(), c.clone(), b.clone(), a.clone()]);
    let last = told(&lib, &s).last().unwrap().clone();
    assert_eq!(strs(&last["moved"]), std::slice::from_ref(a));
    assert!(strs(&last["ordered"]).is_empty() && last.get("replaced").is_none());
    whole(&lib, &ann, &s);
    lib.close().unwrap();
}

/// A set's entries, folders and layout are kept by an overwrite's version and given
/// back with it; an entry whose item went to the trash meanwhile comes back
/// `missing`, whole again once its item is restored.
#[test]
fn a_kept_version_gives_back_entries_folders_and_layout() {
    let base = idn_common::testing::TempDir::new("lib-sets-replaced-parts");
    let (lib, ids, _) = library(&base);
    let (a, b) = (&ids[0], &ids[1]);
    let (ann, bob) = (who("operator", "ann"), who("operator", "bob"));
    let s = make(&lib, &ann, json!({"name": "Service"}));
    let f = folder(&lib, &ann, &s, "Songs", "");
    let e = entry(
        &lib,
        &ann,
        json!({"set": s, "kind": "show", "name": "Welcome", "item": a, "folder": f}),
    );
    ask(
        &lib,
        &ann,
        kinds::SET_ITEMS,
        json!({"id": s, "how": "add", "ids": [b]}),
    )
    .unwrap();
    let before = one(&lib, &ann, &s);
    let seen = before["rev"].as_u64().unwrap();
    // Bob renames it; Ann, who saw it before, overwrites with her name: the set as Bob
    // left it is kept.
    ask(
        &lib,
        &bob,
        kinds::SET_CHANGE,
        json!({"id": s, "name": "Bob's"}),
    )
    .unwrap();
    ask(
        &lib,
        &ann,
        kinds::SET_CHANGE,
        json!({"id": s, "name": "Ann's", "rev": seen, "overwrite": true}),
    )
    .unwrap();
    let versions = lib.replaced(&ann, Some(s.as_str()))["versions"].clone();
    let version = versions[0].clone();
    assert_eq!(version["was"]["name"], "Bob's");
    assert_eq!(version["was"]["layout"], before["layout"]);
    // Then its entry and folder go, and the entry's item is deleted.
    ask(
        &lib,
        &ann,
        kinds::SET_FOLDER_DELETE,
        json!({"set": s, "id": f, "with_contents": true}),
    )
    .unwrap();
    lib.delete(a, "test", None).unwrap();
    assert!(
        one(&lib, &ann, &s)["entries"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    // Given back.
    let now = lib
        .replaced_restore(&ann, version["id"].as_str().unwrap(), Rev::default(), None)
        .unwrap();
    assert_eq!(now["name"], "Bob's");
    assert_eq!(now["layout"], before["layout"]);
    // (As it was, but for when it last changed: now.)
    let plain = |v: &Value| -> Vec<Value> {
        let mut f = v["folders"].as_array().cloned().unwrap_or_default();
        for x in &mut f {
            x.as_object_mut().unwrap().remove("changed");
        }
        f
    };
    assert_eq!(plain(&now), plain(&before));
    assert_eq!(now["entries"][0]["id"], json!(e));
    assert_eq!(now["entries"][0]["missing"], true);
    assert!(now["layout_at"].as_u64() > before["layout_at"].as_u64());
    whole(&lib, &ann, &s);
    lib.restore(a).unwrap();
    let v = one(&lib, &ann, &s);
    assert!(v["entries"][0].get("missing").is_none());
    assert_eq!(v["entries"][0]["item"], json!(a));
    lib.close().unwrap();
}

/// Entries, folders and layout through a close and an open.
#[test]
fn entries_and_folders_survive_a_close_and_open() {
    let base = idn_common::testing::TempDir::new("lib-sets-parts-reopen");
    let (lib, ids, dir) = library(&base);
    let op = who("operator", "ann");
    let s = make(&lib, &op, json!({"name": "Kept"}));
    let f = folder(&lib, &op, &s, "Songs", "");
    entry(
        &lib,
        &op,
        json!({"set": s, "kind": "show", "name": "One", "item": ids[0], "folder": f,
                "data": {"cue": [1, 2]}}),
    );
    ask(
        &lib,
        &op,
        kinds::SET_ITEMS,
        json!({"id": s, "how": "add", "ids": [ids[1]], "folder": f}),
    )
    .unwrap();
    let before = whole(&lib, &op, &s);
    lib.close().unwrap();
    let lib = LibraryServer::open(&dir, "Sets").unwrap();
    assert_eq!(whole(&lib, &op, &s), before);
    lib.close().unwrap();
}

/// Each change to a set's entries, folders and layout is written as the parts it
/// changed: the index read again from its files after each is the one in memory, and
/// one entry changed writes far less than the set.
#[test]
fn a_sets_changes_are_written_part_by_part() {
    let base = idn_common::testing::TempDir::new("lib-sets-part-by-part");
    let (lib, ids, dir) = library(&base);
    let op = who("operator", "ann");
    let s = make(&lib, &op, json!({"name": "Parts"}));
    let same = |what: &str| {
        let back = Index::load(&dir).unwrap();
        let ix = lib.index.lock_ok();
        assert_eq!(back.sets[&s], ix.sets[&s], "{what}");
        assert!(back.sets == ix.sets, "{what}");
    };
    ask(
        &lib,
        &op,
        kinds::SET_ITEMS,
        json!({"id": s, "how": "add", "ids": [ids[0], ids[1]]}),
    )
    .unwrap();
    let many: Vec<String> = (0..60)
        .map(|n| {
            entry(
                &lib,
                &op,
                json!({"set": s, "kind": "presentation", "name": format!("Entry {n}"),
                        "data": {"n": n}}),
            )
        })
        .collect();
    same("entries made");
    let f = folder(&lib, &op, &s, "Songs", "");
    same("a folder made");
    let g = folder(&lib, &op, &s, "Inner", &f);
    same("a folder in a folder");
    let journal = || {
        std::fs::metadata(dir.join(crate::META_DIR).join(index::JOURNAL_FILE))
            .map_or(0, |m| m.len())
    };
    let before = journal();
    ask(
        &lib,
        &op,
        kinds::SET_ENTRY_CHANGE,
        json!({"set": s, "id": many[3], "name": "Renamed"}),
    )
    .unwrap();
    same("an entry renamed");
    let wrote = journal().saturating_sub(before);
    assert!(wrote > 0 && wrote < 1500, "{wrote} bytes for one entry");
    for (what, v) in [
        (
            "an entry moved into a folder",
            json!({"set": s, "id": many[4], "folder": f}),
        ),
        (
            "another after it",
            json!({"set": s, "id": many[5], "folder": f}),
        ),
        (
            "one moved inside its folder",
            json!({"set": s, "id": many[5], "folder": f, "at": 0}),
        ),
        (
            "one into the folder in it",
            json!({"set": s, "id": many[6], "folder": g}),
        ),
        (
            "one back to the top",
            json!({"set": s, "id": many[4], "folder": ""}),
        ),
    ] {
        ask(&lib, &op, kinds::SET_ENTRY_CHANGE, v).unwrap();
        same(what);
    }
    ask(
        &lib,
        &op,
        kinds::SET_FOLDER_CHANGE,
        json!({"set": s, "id": f, "name": "Hymns"}),
    )
    .unwrap();
    same("a folder renamed");
    let mut top = list(&one(&lib, &op, &s), "");
    top.reverse();
    ask(
        &lib,
        &op,
        kinds::SET_LAYOUT,
        json!({"set": s, "folder": "", "order": top}),
    )
    .unwrap();
    same("the top's order given");
    ask(
        &lib,
        &op,
        kinds::SET_LAYOUT,
        json!({"set": s, "move": [many[7], ids[0]], "to": g}),
    )
    .unwrap();
    same("moved by the layout");
    ask(
        &lib,
        &op,
        kinds::SET_ENTRY_DELETE,
        json!({"set": s, "ids": [many[0], many[1]]}),
    )
    .unwrap();
    same("entries deleted");
    ask(
        &lib,
        &op,
        kinds::SET_FOLDER_DELETE,
        json!({"set": s, "id": g}),
    )
    .unwrap();
    same("a folder deleted, what it held moved up");
    ask(
        &lib,
        &op,
        kinds::SET_FOLDER_DELETE,
        json!({"set": s, "id": f, "with_contents": true}),
    )
    .unwrap();
    same("a folder deleted with what it held");
    ask(
        &lib,
        &op,
        kinds::SET_CHANGE,
        json!({"id": s, "name": "Easter"}),
    )
    .unwrap();
    same("the set renamed");
    entry(
        &lib,
        &op,
        json!({"set": s, "kind": "playlist", "name": "Late"}),
    );
    same("one more entry made");
    lib.close().unwrap();
}

/// Entries asked for by id, of any sets: each with its set and its folder, in the
/// order asked; unknown ones, and those of sets the caller may not see, missing; at
/// most [`MAX_SET_ENTRIES_ASKED`]. Sets answered briefly: without what they hold, with
/// how much.
#[test]
fn entries_by_id_and_sets_in_brief() {
    let base = idn_common::testing::TempDir::new("lib-sets-by-id");
    let (lib, ids, _) = library(&base);
    let (ann, val) = (who("operator", "ann"), who("viewer", "val"));
    let open = make(&lib, &ann, json!({"name": "Open"}));
    let shut = make(
        &lib,
        &ann,
        json!({"name": "Shut", "rights": {"see": ["ann"], "edit": ["ann"]}}),
    );
    let f = folder(&lib, &ann, &open, "Songs", "");
    let e1 = entry(
        &lib,
        &ann,
        json!({"set": open, "kind": "show", "name": "One", "folder": f}),
    );
    let e2 = entry(
        &lib,
        &ann,
        json!({"set": open, "kind": "deck", "name": "Two"}),
    );
    let e3 = entry(
        &lib,
        &ann,
        json!({"set": shut, "kind": "show", "name": "Three"}),
    );
    let unknown = "00000000000000aa";
    let by_id = |w: &Caller, ids: Value| ask(&lib, w, kinds::SET_ENTRIES, json!({ "ids": ids }));
    let got = |v: &Value| -> Vec<(String, String, String)> {
        v["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| {
                let s = |k: &str| e[k].as_str().unwrap().to_owned();
                (s("id"), s("set"), s("folder"))
            })
            .collect()
    };
    let v = by_id(&ann, json!([e2, unknown, e1, e3, e2])).unwrap();
    assert_eq!(
        got(&v),
        [
            (e2.clone(), open.clone(), String::new()),
            (e1.clone(), open.clone(), f.clone()),
            (e3.clone(), shut.clone(), String::new())
        ]
    );
    assert_eq!(strs(&v["missing"]), [unknown]);
    // (A set the viewer may not see: its entry is missing.)
    let v = by_id(&val, json!([e3, e1])).unwrap();
    assert_eq!(got(&v), [(e1.clone(), open.clone(), f.clone())]);
    assert_eq!(strs(&v["missing"]), std::slice::from_ref(&e3));
    let many: Vec<String> = (0..=MAX_SET_ENTRIES_ASKED)
        .map(|n| format!("{n:016x}"))
        .collect();
    assert!(by_id(&ann, json!(many)).unwrap_err().contains("at most"));

    // In brief: no items, entries, folders or layout; how many of each.
    ask(
        &lib,
        &ann,
        kinds::SET_ITEMS,
        json!({"id": open, "how": "add", "ids": [ids[0], ids[1]]}),
    )
    .unwrap();
    let b = ask(&lib, &ann, kinds::SETS, json!({"id": open, "brief": true})).unwrap();
    for k in ["items", "entries", "folders", "layout"] {
        assert!(b.get(k).is_none(), "{k}: {b}");
    }
    assert_eq!(
        b["counts"],
        json!({"items": 2, "entries": 2, "folders": 1, "kinds": {"deck": 1, "show": 1}})
    );
    let full = one(&lib, &ann, &open);
    for k in ["name", "rev", "layout_at", "parent", "children"] {
        assert_eq!(b[k], full[k], "{k}");
    }
    let all = ask(&lib, &val, kinds::SETS, json!({"brief": true})).unwrap();
    let sets = all["sets"].as_array().unwrap();
    assert_eq!(sets.len(), 1, "only the set the viewer may see: {all}");
    assert_eq!(sets[0]["counts"]["entries"], 2);
    assert!(sets[0].get("entries").is_none());
    lib.close().unwrap();
}

/// A folder carries a program's data (an entry's limits), made with it or changed
/// without a name; `null` takes it away; a change that changes nothing is not told.
#[test]
fn a_folder_carries_data_and_changes_without_a_name() {
    let base = idn_common::testing::TempDir::new("lib-sets-folder-data");
    let (lib, _, dir) = library(&base);
    let op = who("operator", "ann");
    let s = make(&lib, &op, json!({"name": "Service"}));
    let v = ask(
        &lib,
        &op,
        kinds::SET_FOLDER_MAKE,
        json!({"set": s, "name": "Songs", "data": {"colour": "blue"}}),
    )
    .unwrap();
    assert_eq!(v["data"], json!({"colour": "blue"}));
    let f = id_of(&v);
    let made = v["changed"].as_u64().unwrap();
    let last = told(&lib, &s).last().unwrap().clone();
    assert_eq!(strs(&last["folders"]["added"]), std::slice::from_ref(&f));
    let change = |c: Value| ask(&lib, &op, kinds::SET_FOLDER_CHANGE, c);
    let v = change(json!({"set": s, "id": f, "data": {"colour": "red"}})).unwrap();
    assert_eq!(
        (&v["name"], &v["data"]),
        (&json!("Songs"), &json!({"colour": "red"}))
    );
    assert!(v["changed"].as_u64().unwrap() > made);
    let last = told(&lib, &s).last().unwrap().clone();
    assert_eq!(last["what"], "layout");
    assert_eq!(strs(&last["folders"]["changed"]), std::slice::from_ref(&f));
    let v = change(json!({"set": s, "id": f, "data": null})).unwrap();
    assert!(v.get("data").is_none());
    // (Nothing new: nothing told.)
    let n = told(&lib, &s).len();
    change(json!({"set": s, "id": f, "name": "Songs"})).unwrap();
    change(json!({"set": s, "id": f})).unwrap();
    assert_eq!(told(&lib, &s).len(), n);
    // Held to an entry's limits.
    let big = "x".repeat(index::MAX_DATA);
    let e = change(json!({"set": s, "id": f, "data": big})).unwrap_err();
    assert!(e.contains("data"), "{e}");
    let e = ask(
        &lib,
        &op,
        kinds::SET_FOLDER_MAKE,
        json!({"set": s, "name": "x", "data": big}),
    )
    .unwrap_err();
    assert!(e.contains("data"), "{e}");
    // Kept through a close and an open.
    change(json!({"set": s, "id": f, "data": [1, 2]})).unwrap();
    let before = one(&lib, &op, &s);
    lib.close().unwrap();
    let lib = LibraryServer::open(&dir, "Sets").unwrap();
    let after = one(&lib, &op, &s);
    assert_eq!(after["folders"], before["folders"]);
    assert_eq!(after["folders"][0]["data"], json!([1, 2]));
    lib.close().unwrap();
}

/// Each thing in a set carries when it was put in its list, each list when its order
/// was given: stamped by the calls that do so and by no others; `layout_at` the newest
/// of them; an entry answers the folder it is in and moves with `set_entry_change`.
#[test]
fn where_things_are_carries_its_own_times() {
    let base = idn_common::testing::TempDir::new("lib-sets-placed");
    let (lib, ids, _) = library(&base);
    let (a, b, c) = (&ids[0], &ids[1], &ids[2]);
    let op = who("operator", "ann");
    let s = make(&lib, &op, json!({"name": "Service"}));
    let times = || {
        let ix = lib.index.lock_ok();
        let x = &ix.sets[&s];
        (x.placed.clone(), x.ordered.clone(), x.layout_at)
    };
    let it = |v: Value| ask(&lib, &op, kinds::SET_ITEMS, v).unwrap();
    let lay = |v: Value| ask(&lib, &op, kinds::SET_LAYOUT, v).unwrap();
    let change = |v: Value| ask(&lib, &op, kinds::SET_ENTRY_CHANGE, v).unwrap();
    let f = folder(&lib, &op, &s, "Songs", "");
    let e = entry(
        &lib,
        &op,
        json!({"set": s, "kind": "show", "name": "One", "folder": f}),
    );
    it(json!({"id": s, "how": "add", "ids": [a, b]}));
    it(json!({"id": s, "how": "add", "ids": [c], "folder": f}));
    let (p0, o0, at0) = times();
    assert_eq!(p0.len(), 5);
    assert_eq!(o0.keys().collect::<Vec<_>>(), [&String::new(), &f]);
    assert!(p0.values().chain(o0.values()).all(|t| *t <= at0));
    assert_eq!(p0[c], at0, "the last put somewhere");

    // A move: what moved stamped, nothing else.
    lay(json!({"set": s, "move": [a], "to": f}));
    let (p1, o1, at1) = times();
    assert_eq!(p1[a], at1);
    assert!(p1[a] > p0[a]);
    for x in [&f, &e, b, c] {
        assert_eq!(p1[x], p0[x]);
    }
    assert_eq!(o1, o0);
    // An order: that list stamped, nothing moved.
    lay(json!({"set": s, "folder": f, "order": [a, c, e]}));
    let (p2, o2, at2) = times();
    assert_eq!(p2, p1);
    assert_eq!((o2[&f], o2[""]), (at2, o1[""]));
    // The items' order through `set_items`: the lists whose order changed.
    it(json!({"id": s, "how": "set", "ids": [c, a, b]}));
    let (p3, o3, at3) = times();
    assert_eq!(p3, p2);
    assert_eq!((o3[&f], o3[""]), (at3, o2[""]));

    // An entry moved by a change of it: to the top's end, its content and rev as
    // they were; told as a move.
    let v = change(json!({"set": s, "id": e, "folder": ""}));
    assert_eq!((&v["folder"], &v["rev"]), (&json!(""), &json!(1)));
    let (p4, _, at4) = times();
    assert_eq!(p4[&e], at4);
    let last = told(&lib, &s).last().unwrap().clone();
    assert_eq!(last["what"], "layout");
    assert_eq!(strs(&last["moved"]), std::slice::from_ref(&e));
    // Back into the folder, at its start, renamed with it.
    let v = change(json!({"set": s, "id": e, "folder": f, "at": 0, "name": "One!"}));
    assert_eq!((&v["folder"], &v["rev"]), (&json!(f), &json!(2)));
    let set = whole(&lib, &op, &s);
    assert_eq!(list(&set, &f), [e.clone(), c.clone(), a.clone()]);
    assert_eq!(set["entries"][0]["folder"], json!(f));
    assert!(set.get("placed").is_none() && set.get("ordered").is_none());
    let v = ask(
        &lib,
        &op,
        kinds::SET_ENTRIES,
        json!({"set": s, "folder": f}),
    )
    .unwrap();
    assert_eq!(v["entries"][0]["folder"], json!(f));
    // (Into a folder that isn't one: refused.)
    let r = ask(
        &lib,
        &op,
        kinds::SET_ENTRY_CHANGE,
        json!({"set": s, "id": e, "folder": "00000000000000aa"}),
    );
    assert!(r.unwrap_err().contains("no such folder"));

    // A folder deleted: what was in it moved up and stamped; its own times gone.
    let (p5, _, _) = times();
    ask(
        &lib,
        &op,
        kinds::SET_FOLDER_DELETE,
        json!({"set": s, "id": f}),
    )
    .unwrap();
    let (p6, o6, at6) = times();
    for x in [&e, a, c] {
        assert_eq!(p6[x], at6);
    }
    assert_eq!(p6[b], p5[b]);
    assert!(!p6.contains_key(&f) && !o6.contains_key(&f));
    let last = told(&lib, &s)
        .into_iter()
        .rfind(|t| t["what"] == "layout")
        .unwrap();
    let mut moved = strs(&last["moved"]);
    moved.sort();
    let mut want = vec![e.clone(), a.clone(), c.clone()];
    want.sort();
    assert_eq!(moved, want);
    assert_eq!(strs(&last["folders"]["removed"]), std::slice::from_ref(&f));
    // An entry made: put somewhere now, the layout's time with it.
    let e2 = entry(&lib, &op, json!({"set": s, "kind": "show", "name": "Two"}));
    let (p7, _, at7) = times();
    assert_eq!(p7[&e2], at7);
    assert!(at7 > at6);
    lib.close().unwrap();
}

/// A deleted set's events are shown to those who could see it, its deletion too, and to
/// nobody else.
#[test]
fn a_deleted_sets_events_stay_with_who_could_see_it() {
    let base = idn_common::testing::TempDir::new("lib-sets-gone");
    let (lib, _, _) = library(&base);
    let (admin, ann, ben) = (
        who("admin", ""),
        who("operator", "ann"),
        who("operator", "ben"),
    );
    let since = lib.index.lock_ok().seq();
    let s = make(
        &lib,
        &admin,
        json!({"name": "Shut", "rights": {"see": ["ann"], "edit": []}}),
    );
    let inner = make(&lib, &admin, json!({"name": "In it", "parent": s}));
    ask(
        &lib,
        &admin,
        kinds::SET_DELETE,
        json!({"id": s, "with_children": true}),
    )
    .unwrap();
    let seen = |w: &Caller| -> Vec<(String, String)> {
        let v = ask(&lib, w, kinds::SET_CHANGES, json!({"since": since})).unwrap();
        let text = |x: &Value| x.as_str().unwrap_or("").to_owned();
        v["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| (text(&e["set"]), text(&e["what"])))
            .collect()
    };
    assert!(seen(&ben).is_empty());
    for w in [&ann, &admin] {
        let events = seen(w);
        for id in [&s, &inner] {
            assert!(
                events.contains(&(id.clone(), "deleted".to_owned())),
                "{events:?}"
            );
        }
    }
}

/// Every set event names its set, its new `rev` and its place; a change of more than
/// [`MAX_SET_EVENT_IDS`] ids comes as several events, all but the last with `"more":
/// true`. `set_changes` gives the sets' events after a place (of one set when named),
/// or says to read the sets again when that place is older than what is kept, past
/// the newest, or from before the library opened.
#[test]
fn set_events_are_split_and_caught_up() {
    let base = idn_common::testing::TempDir::new("lib-sets-feed");
    let (lib, _, dir) = library(&base);
    let op = who("operator", "ann");
    let s = make(&lib, &op, json!({"name": "Big"}));
    let other = make(&lib, &op, json!({"name": "Other"}));
    let since = lib.index.lock_ok().seq();
    let n = MAX_SET_EVENT_IDS + 500;
    let made: Vec<String> = {
        let mut ix = lib.index.lock_ok();
        let x = ix.sets.get_mut(&s).unwrap();
        let made: Vec<String> = (0..n)
            .map(|i| format!("{:016x}", 0xe000_0000u64 + i as u64))
            .collect();
        for id in &made {
            x.entries.insert(
                id.clone(),
                SetEntry {
                    id: id.clone(),
                    kind: "show".into(),
                    name: "x".into(),
                    rev: 1,
                    ..Default::default()
                },
            );
        }
        x.settle();
        made
    };
    let v = ask(
        &lib,
        &op,
        kinds::SET_ENTRY_DELETE,
        json!({"set": s, "ids": made}),
    )
    .unwrap();
    assert_eq!(strs(&v["deleted"]).len(), n);
    let changes = |since: u64, set: Option<&str>| {
        ask(
            &lib,
            &op,
            kinds::SET_CHANGES,
            json!({"since": since, "set": set}),
        )
        .unwrap()
    };
    let c = changes(since, Some(s.as_str()));
    let ev = c["events"].as_array().unwrap();
    assert_eq!(ev.len(), 2, "{c}");
    assert_eq!(
        (strs(&ev[0]["removed"]).len(), &ev[0]["more"]),
        (MAX_SET_EVENT_IDS, &json!(true))
    );
    assert_eq!(
        (strs(&ev[1]["removed"]).len(), &ev[1]["more"]),
        (500, &json!(false))
    );
    let rev = one(&lib, &op, &s)["rev"].clone();
    for e in ev {
        assert_eq!(
            (&e["kind"], &e["set"], &e["rev"], &e["what"]),
            (&json!("set_changed"), &json!(s), &rev, &json!("entries"))
        );
    }
    let seq = |e: &Value| e["seq"].as_u64().unwrap();
    assert_eq!(seq(&ev[1]), seq(&ev[0]) + 1);
    // (The feed's count as it is now: other kinds of change count too.)
    assert!(seq(&c) >= seq(&ev[1]));
    // Another set's change: only when no set is named.
    ask(
        &lib,
        &op,
        kinds::SET_CHANGE,
        json!({"id": other, "name": "Renamed"}),
    )
    .unwrap();
    let c2 = changes(seq(&c), None);
    let ev2 = c2["events"].as_array().unwrap();
    assert_eq!(
        (ev2.len(), &ev2[0]["set"], &ev2[0]["what"]),
        (1, &json!(other), &json!("renamed"))
    );
    assert!(
        changes(seq(&c), Some(s.as_str()))["events"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    // Past the newest: read again.
    assert_eq!(changes(seq(&c2) + 5, None)["reset"], true);
    // Older than what is kept: read again; what is kept still given.
    // (The count is the whole feed's, so it is read under the lock the events were told
    // under: another event of the library told meanwhile would take one of the ten.)
    let now = {
        let mut ix = lib.index.lock_ok();
        for _ in 0..=index::SET_EVENTS_KEPT {
            ix.tell(
                "set_changed",
                &other,
                Some(json!({"what": "order", "rev": 2})),
            );
        }
        ix.seq()
    };
    assert_eq!(changes(since, None)["reset"], true);
    let c3 = changes(now - 10, None);
    let n = c3["events"].as_array().unwrap().len();
    assert_eq!(n, 10);
    assert!(c3.get("reset").is_none());
    // Not kept through a close and an open: from before it, read again; from then on
    // as before.
    lib.close().unwrap();
    let lib = LibraryServer::open(&dir, "Sets").unwrap();
    let changes =
        |since: u64| ask(&lib, &op, kinds::SET_CHANGES, json!({ "since": since })).unwrap();
    let now = lib.index.lock_ok().seq();
    assert_eq!(changes(now.saturating_sub(1))["reset"], true);
    let c = changes(now);
    assert!(c["events"].as_array().unwrap().is_empty() && c.get("reset").is_none());
    ask(
        &lib,
        &op,
        kinds::SET_CHANGE,
        json!({"id": other, "name": "Again"}),
    )
    .unwrap();
    assert_eq!(changes(now)["events"].as_array().unwrap().len(), 1);
    lib.close().unwrap();
}

/// The sets of a copy of the library taken in. Merged: only those not here added (one
/// under a set here, its members kept as the copy has them, an item not here too, listed
/// once it is); those here as they are. Replaced: each one the copy has put in place of
/// the one here (that kept as a version), one the same left, those only here left.
#[test]
fn a_copy_s_sets_are_merged_or_put_in_place() {
    let base = idn_common::testing::TempDir::new("lib-sets-from-copy");
    let (lib, ids, dir) = library(&base);
    let op = who("operator", "ann");
    let sunday = make(&lib, &op, json!({"name": "Sunday"}));
    ask(
        &lib,
        &op,
        kinds::SET_ITEMS,
        json!({"id": sunday, "how": "set", "ids": [ids[0], ids[1]]}),
    )
    .unwrap();
    let songs = make(&lib, &op, json!({"name": "Songs", "parent": sunday}));
    let monday = make(&lib, &op, json!({"name": "Monday"}));
    let mut copy: Value =
        serde_json::from_str(&crate::index::readable_index(&dir).unwrap()).unwrap();
    // A set only the copy has, under one both have, with an item not here.
    let (easter, unknown) = ("e0e0e0e0e0e0e0e0", "feedfeedfeedfeed");
    let sets = copy["sets"].as_array_mut().unwrap();
    sets.push(json!({"id": easter, "name": "Easter", "parent": sunday,
        "items": [ids[2], unknown], "rev": 3}));
    for s in sets.iter_mut().filter(|s| s["id"] == json!(sunday)) {
        s["children"].as_array_mut().unwrap().push(json!(easter));
    }
    // Here since: Sunday renamed and given other items, Monday deleted, another made.
    ask(
        &lib,
        &op,
        kinds::SET_CHANGE,
        json!({"id": sunday, "name": "Sunday here"}),
    )
    .unwrap();
    ask(
        &lib,
        &op,
        kinds::SET_ITEMS,
        json!({"id": sunday, "how": "set", "ids": [ids[3]]}),
    )
    .unwrap();
    ask(&lib, &op, kinds::SET_DELETE, json!({ "id": monday })).unwrap();
    let local = make(&lib, &op, json!({"name": "Only here"}));
    // Merged: Monday and Easter added, Easter under Sunday as it is here.
    assert_eq!(lib.take_sets(&copy, false).unwrap(), 2);
    let s = one(&lib, &op, &sunday);
    assert_eq!(s["name"], "Sunday here");
    assert_eq!(strs(&s["items"]), vec![ids[3].clone()]);
    assert_eq!(strs(&s["children"]), vec![songs.clone(), easter.to_owned()]);
    let e = one(&lib, &op, easter);
    assert_eq!(e["parent"], json!(sunday));
    assert_eq!(strs(&e["items"]), vec![ids[2].clone()], "items here listed");
    assert!(
        lib.index.lock_ok().sets[easter]
            .items
            .contains(&unknown.to_owned()),
        "an item not here kept"
    );
    let top = strs(&ask(&lib, &op, kinds::SETS, json!({})).unwrap()["top"]);
    assert!(top.contains(&monday) && top.contains(&local) && top.contains(&sunday));
    assert_eq!(told(&lib, easter).last().unwrap()["what"], "made");
    assert_eq!(told(&lib, &sunday).last().unwrap()["what"], "order");
    assert_eq!(
        lib.take_sets(&copy, false).unwrap(),
        0,
        "nothing more to add"
    );
    // Replaced: Sunday as the copy has it (the one here kept as a version); the others
    // the same as the copy's; the one only here left.
    assert_eq!(lib.take_sets(&copy, true).unwrap(), 1);
    let s = one(&lib, &op, &sunday);
    assert_eq!(s["name"], "Sunday");
    assert_eq!(strs(&s["items"]), vec![ids[0].clone(), ids[1].clone()]);
    assert_eq!(strs(&s["children"]), vec![songs.clone(), easter.to_owned()]);
    assert_eq!(told(&lib, &sunday).last().unwrap()["what"], "restored");
    let ix = lib.index.lock_ok();
    assert!(
        ix.replaced
            .values()
            .any(|r| r.what == "set" && r.of == sunday)
    );
    assert!(ix.sets.contains_key(&local));
}

/// A set changed while a restore brings its items back keeps those still coming, in their
/// places: they are listed once their files are here.
#[test]
fn a_set_changed_during_a_restore_keeps_the_items_still_coming() {
    let base = idn_common::testing::TempDir::new("lib-sets-coming");
    let (lib, ids, _) = library(&base);
    let op = who("operator", "ann");
    let coming = "00112233445566aa";
    let set = "e0e0e0e0e0e0e0e0";
    let copy = json!({
        "items": [{"id": coming, "path": "back.mp4", "size": 4, "mtime": 1_000_000}],
        "sets": [{"id": set, "name": "Easter", "items": [ids[0], coming, ids[1]], "rev": 1}],
        "top_sets": [set]});
    let back = lib
        .expect_back(&copy, &[("back.mp4".into(), "back.mp4".into())])
        .unwrap();
    assert_eq!(back.expected, 1);
    assert_eq!(lib.take_sets(&copy, false).unwrap(), 1);
    let kept = || lib.index.lock_ok().sets[set].items.clone();
    let of = |l: &[&str]| l.iter().map(|x| (*x).to_owned()).collect::<Vec<_>>();
    for (how, id, then) in [
        ("add", &ids[2], of(&[&ids[0], coming, &ids[1], &ids[2]])),
        ("remove", &ids[0], of(&[coming, &ids[1], &ids[2]])),
    ] {
        ask(
            &lib,
            &op,
            kinds::SET_ITEMS,
            json!({"id": set, "how": how, "ids": [id]}),
        )
        .unwrap();
        assert_eq!(kept(), then, "{how}");
    }
    assert_eq!(
        strs(&one(&lib, &op, set)["items"]),
        vec![ids[1].clone(), ids[2].clone()]
    );
}

/// The versions of set `s` that say what was deleted, newest first, as `w` sees them.
fn deleted(lib: &LibraryServer, w: &Caller, s: &str) -> Vec<Value> {
    let v = lib.replaced(w, Some(s))["versions"].clone();
    let all = v.as_array().unwrap().iter();
    all.filter(|r| r["deleted"] == true).cloned().collect()
}

/// Version `r` given back by `w`.
fn back(lib: &LibraryServer, w: &Caller, r: &Value) -> Result<Value, String> {
    lib.replaced_restore(w, &id_of(r), Rev::default(), None)
}

/// What of set answer `v` a delete must not lose: its name, items, order, folders and entries
/// with their data.
fn held(v: &Value) -> Vec<Value> {
    let k = ["name", "items", "layout", "folders", "entries", "children"];
    k.iter().map(|k| v[*k].clone()).collect()
}

/// A deleted set comes back with the sets under it, over a restart too: its place, order,
/// folders and the programs' data; the version is no longer kept then.
#[test]
fn a_deleted_set_comes_back_whole() {
    let base = idn_common::testing::TempDir::new("lib-sets-deleted");
    let (lib, ids, dir) = library(&base);
    let op = who("operator", "ann");
    let first = make(&lib, &op, json!({"name": "First"}));
    let s = make(&lib, &op, json!({"name": "Sunday"}));
    let last = make(&lib, &op, json!({"name": "Last"}));
    let under = make(&lib, &op, json!({"name": "Songs", "parent": s}));
    let deep = make(&lib, &op, json!({"name": "Old", "parent": under}));
    for (set, ids) in [(&s, &ids[..2]), (&deep, &ids[2..])] {
        let v = json!({"id": set, "how": "set", "ids": ids});
        ask(&lib, &op, kinds::SET_ITEMS, v).unwrap();
    }
    let f = folder(&lib, &op, &s, "Songs", "");
    let v = json!({"set": s, "kind": "deck", "name": "Talk", "data": {"slide": 3}, "folder": f});
    entry(&lib, &op, v);
    let v = json!({"set": s, "kind": "deck", "name": "Welcome", "at": 0});
    entry(&lib, &op, v);
    let before = whole(&lib, &op, &s);
    let before_deep = whole(&lib, &op, &deep);

    let v = json!({"id": s, "with_children": true});
    let v = ask(&lib, &op, kinds::SET_DELETE, v).unwrap();
    assert_eq!(strs(&v["deleted"]).len(), 3);
    lib.close().unwrap();
    let lib = LibraryServer::open(&dir, "Sets").unwrap();
    let kept = deleted(&lib, &op, &s);
    assert_eq!((kept.len(), &kept[0]["what"]), (1, &json!("set")));
    assert!(back(&lib, &who("viewer", "val"), &kept[0]).is_err());

    let now = back(&lib, &op, &kept[0]).unwrap();
    assert_eq!(now["id"], json!(s));
    assert_eq!(held(&whole(&lib, &op, &s)), held(&before));
    assert_eq!(held(&whole(&lib, &op, &deep)), held(&before_deep));
    assert_eq!(one(&lib, &op, &deep)["parent"], json!(under));
    let all = ask(&lib, &op, kinds::SETS, json!({})).unwrap();
    assert_eq!(strs(&all["top"]), [first, s.clone(), last]);
    let made = told(&lib, &s).pop().unwrap();
    assert_eq!(
        (&made["what"], &made["restored"]),
        (&json!("made"), &json!(true))
    );
    assert!(deleted(&lib, &op, &s).is_empty());
    assert!(back(&lib, &op, &kept[0]).is_err());
    lib.close().unwrap();
    let ix = Index::load(&dir).unwrap();
    assert!(ix.sets.contains_key(&s) && ix.replaced.is_empty());
}

/// A set deleted alone comes back over the sets that moved up, beside one that has its name by
/// now under the next free one, and at the top when the set it was in is gone, with who could
/// see it as before.
#[test]
fn a_deleted_set_comes_back_beside_its_name() {
    let base = idn_common::testing::TempDir::new("lib-sets-deleted-name");
    let (lib, _, _) = library(&base);
    let (admin, ann, bob) = (
        who("admin", ""),
        who("operator", "ann"),
        who("operator", "bob"),
    );
    let rights = json!({"see": ["ann"], "edit": ["ann"]});
    let year = make(&lib, &ann, json!({"name": "Year", "rights": rights}));
    let s = make(&lib, &ann, json!({"name": "May", "parent": year}));
    let kid = make(&lib, &ann, json!({"name": "Week 1", "parent": s}));
    ask(&lib, &ann, kinds::SET_DELETE, json!({"id": s})).unwrap();
    assert_eq!(one(&lib, &ann, &kid)["parent"], json!(year));
    make(&lib, &ann, json!({"name": "may", "parent": year}));
    // Not one who couldn't see it.
    assert!(deleted(&lib, &bob, &s).is_empty());
    let kept = deleted(&lib, &ann, &s);
    assert!(back(&lib, &bob, &kept[0]).is_err());
    let now = back(&lib, &ann, &kept[0]).unwrap();
    assert_eq!(
        (&now["name"], &now["parent"]),
        (&json!("May (2)"), &json!(year))
    );
    assert_eq!(strs(&now["children"]), std::slice::from_ref(&kid));
    assert_eq!(one(&lib, &ann, &kid)["parent"], json!(s));

    // The set above gone too.
    let v = json!({"id": s, "with_children": true});
    ask(&lib, &ann, kinds::SET_DELETE, v).unwrap();
    let kept = deleted(&lib, &ann, &s);
    let v = json!({"id": year, "with_children": true});
    ask(&lib, &admin, kinds::SET_DELETE, v).unwrap();
    let now = back(&lib, &ann, &kept[0]).unwrap();
    assert_eq!(now["parent"], Value::Null);
    assert_eq!(now["rights"], rights);
    assert!(ask(&lib, &bob, kinds::SETS, json!({"id": s})).is_err());
    lib.close().unwrap();
}

/// Deleted entries, and a deleted folder with and without its contents, come back in their
/// places with their data.
#[test]
fn deleted_entries_and_folders_come_back_in_place() {
    let base = idn_common::testing::TempDir::new("lib-sets-deleted-parts");
    let (lib, ids, dir) = library(&base);
    let op = who("operator", "ann");
    let s = make(&lib, &op, json!({"name": "Sunday"}));
    let f = folder(&lib, &op, &s, "Songs", "");
    let g = folder(&lib, &op, &s, "Old songs", &f);
    let mut made = Vec::new();
    for (n, at) in [
        ("1", ""),
        ("2", ""),
        ("3", ""),
        ("4", f.as_str()),
        ("5", g.as_str()),
    ] {
        let v = json!({"set": s, "kind": "deck", "name": n, "data": {"n": n}, "folder": at});
        made.push(entry(&lib, &op, v));
    }
    let v = json!({"id": s, "how": "add", "ids": [ids[0]], "folder": g});
    ask(&lib, &op, kinds::SET_ITEMS, v).unwrap();
    let before = whole(&lib, &op, &s);
    // (Entries: but for their revisions and times, which go up.)
    let parts = |v: &Value| -> Vec<Value> {
        let mut e = v["entries"].clone();
        for x in e.as_array_mut().unwrap() {
            let x = x.as_object_mut().unwrap();
            x.remove("rev");
            x.remove("changed");
        }
        vec![
            e,
            v["layout"].clone(),
            v["folders"].clone(),
            v["items"].clone(),
        ]
    };

    let v = json!({"set": s, "ids": [made[0], made[1], made[4]]});
    ask(&lib, &op, kinds::SET_ENTRY_DELETE, v).unwrap();
    let kept = deleted(&lib, &op, &s);
    assert_eq!((kept.len(), &kept[0]["what"]), (1, &json!("entries")));
    let v = back(&lib, &op, &kept[0]).unwrap();
    assert_eq!(v["entries"].as_array().unwrap().len(), 3);
    assert_eq!(parts(&whole(&lib, &op, &s)), parts(&before));

    for with_contents in [true, false] {
        let v = json!({"set": s, "id": f, "with_contents": with_contents});
        ask(&lib, &op, kinds::SET_FOLDER_DELETE, v).unwrap();
        assert_ne!(parts(&whole(&lib, &op, &s)), parts(&before));
        let kept = deleted(&lib, &op, &s);
        assert_eq!((kept.len(), &kept[0]["what"]), (1, &json!("folder")));
        assert_eq!(kept[0]["was"]["name"], "Songs");
        back(&lib, &op, &kept[0]).unwrap();
        assert_eq!(
            parts(&whole(&lib, &op, &s)),
            parts(&before),
            "{with_contents}"
        );
    }
    // (Written as it is held.)
    let ix = Index::load(&dir).unwrap();
    assert_eq!(ix.sets[&s], lib.index.lock_ok().sets[&s]);

    // Not into a set that is gone, until that is back.
    let v = json!({"set": s, "ids": [made[2]]});
    ask(&lib, &op, kinds::SET_ENTRY_DELETE, v).unwrap();
    let part = deleted(&lib, &op, &s).remove(0);
    ask(&lib, &op, kinds::SET_DELETE, json!({"id": s})).unwrap();
    let e = back(&lib, &who("admin", ""), &part).unwrap_err();
    assert!(e.contains("put it back first"), "{e}");
    let all = deleted(&lib, &op, &s);
    let set = all.iter().find(|r| r["what"] == "set").unwrap();
    back(&lib, &op, set).unwrap();
    back(&lib, &op, &part).unwrap();
    assert_eq!(parts(&whole(&lib, &op, &s)), parts(&before));
    lib.close().unwrap();
}

/// A deleted set is gone for good after the trash's days, and not before.
#[test]
fn a_deleted_set_goes_after_the_trash_days() {
    let base = idn_common::testing::TempDir::new("lib-sets-deleted-days");
    let (lib, _, _) = library(&base);
    let op = who("operator", "ann");
    let s = make(&lib, &op, json!({"name": "Sunday"}));
    ask(&lib, &op, kinds::SET_DELETE, json!({"id": s})).unwrap();
    {
        let mut ix = lib.index.lock_ok();
        // (Its date alone, a clock that jumped, ends nothing.)
        ix.replaced.values_mut().for_each(|r| r.at = 1_710_000_000);
        ix.purge_trash();
        ix.trash_age.counted += ix.trash_days() * 86_400 - 3600;
        ix.purge_trash();
        assert_eq!(ix.replaced.len(), 1);
        ix.trash_age.counted += 3600;
        ix.purge_trash();
        assert!(ix.replaced.is_empty());
    }
    assert!(deleted(&lib, &op, &s).is_empty());
    lib.close().unwrap();
}
