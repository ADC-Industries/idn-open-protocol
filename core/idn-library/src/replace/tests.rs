use super::*;
use crate::META_DIR;
use crate::index::JOURNAL_FILE;
use crate::server::INCOMING_DIR;
use idn_common::testing::TempDir;
use idn_common::text::base64;
use idn_open_protocol::channel::{FileInfo, Reply};
use std::sync::Arc;
use std::time::Instant;

fn peer() -> Peer {
    Peer {
        fingerprint: "f".into(),
        name: "Booth".into(),
        kind: "app".into(),
    }
}

fn sha_of(b: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    idn_common::hex::hex(&Sha256::digest(b))
}

/// A library with media files `a`, `b` and `c` (their SHA-256s worked out): the server
/// and their ids in that order.
fn library(base: &TempDir) -> (Arc<LibraryServer>, Vec<String>) {
    let dir = base.join("library");
    std::fs::create_dir_all(&dir).unwrap();
    for n in ["a", "b", "c"] {
        std::fs::write(dir.join(format!("{n}.mp4")), format!("the bytes of {n}")).unwrap();
    }
    let lib = LibraryServer::open(&dir, "Replace").unwrap();
    lib.rescan();
    let ids = {
        let mut ix = lib.index.lock_ok();
        for (id, path) in ix.unhashed() {
            let f = ix.full(&path).unwrap();
            let m = std::fs::metadata(&f).unwrap();
            let sha = index::sha256_of(&f, 0).unwrap();
            ix.set_sha(&id, (m.len(), index::mtime_of(&m)), sha);
        }
        ["a", "b", "c"]
            .iter()
            .map(|n| ix.by_path(&format!("{n}.mp4")).unwrap().id.clone())
            .collect()
    };
    lib.saved(&lib.index.lock_ok());
    (lib, ids)
}

/// A request from a machine of the site (an operator).
fn ask(lib: &LibraryServer, kind: &str, v: Value) -> Result<Value, String> {
    match lib.request(&peer(), kind, v.to_string().as_bytes()) {
        Some(Reply::Ok(b)) => Ok(serde_json::from_slice(&b).unwrap()),
        Some(Reply::Error(e)) => Err(e),
        _ => panic!("{kind}: not answered"),
    }
}

fn state(lib: &LibraryServer, offer: &Value) -> Value {
    ask(lib, kinds::UPLOAD_STATE, json!({"token": offer["token"]})).unwrap()
}

/// `bytes` pushed for the upload `offer` gave, after what the library holds of them:
/// all of them, or (`whole` false) cut after the first half.
fn push(lib: &LibraryServer, offer: &Value, bytes: &[u8], whole: bool) {
    let info = FileInfo {
        id: offer["file_id"].as_str().unwrap().into(),
        name: "file".into(),
        size: bytes.len() as u64,
        version: sha_of(bytes),
    };
    let mut sink = lib.on_push(&peer(), &info).expect("the push taken");
    let from = sink.held().unwrap().map_or(0, |(n, _)| n as usize);
    sink.begin(&info).unwrap();
    if whole {
        sink.write(&bytes[from..]).unwrap();
        sink.finish(&info).unwrap();
        drop(sink);
        lib.on_received(&info, Ok(()));
    } else {
        sink.write(&bytes[from..bytes.len() / 2]).unwrap();
        drop(sink);
        lib.on_received(&info, Err(io::Error::from(io::ErrorKind::ConnectionReset)));
    }
}

/// The journal's records, in order.
fn records(lib: &LibraryServer) -> Vec<Value> {
    let b = std::fs::read(lib.dir.join(META_DIR).join(JOURNAL_FILE)).unwrap_or_default();
    let mut out = Vec::new();
    let mut at = 8;
    while at + 8 <= b.len() {
        let n = u32::from_le_bytes(b[at..at + 4].try_into().unwrap()) as usize;
        out.push(crate::index::cbor::decode(&b[at + 8..at + 8 + n]).unwrap());
        at += 8 + n;
    }
    out
}

/// The versions kept of item `id`.
fn versions(lib: &LibraryServer, id: &str) -> Vec<Value> {
    let v = lib.replaced(&Caller::local(&json!({})), Some(id));
    v["versions"].as_array().cloned().unwrap_or_default()
}

fn bytes_of(lib: &LibraryServer, id: &str) -> Vec<u8> {
    std::fs::read(lib.path_of(id).unwrap()).unwrap()
}

/// New bytes sent in the request: the item keeps its id, title and place, its size,
/// SHA-256 and rev change, the feed says so, the bytes it had are kept as a version, and
/// it is written as one record. A stale rev, a viewer, a recording-less refusal and the
/// same bytes again change nothing; another item's bytes are allowed.
#[test]
fn new_bytes_in_the_request_keep_the_item() {
    let base = TempDir::new("lib-replace-content");
    let (lib, ids) = library(&base);
    let (a, b) = (&ids[0], &ids[1]);
    lib.set_info(a, "Welcome", &["intro".into()]).unwrap();
    let before = lib.item(a).unwrap();
    let new = b"the new bytes of a, a little longer".to_vec();
    let got = ask(
        &lib,
        kinds::REPLACE,
        json!({"id": a, "rev": before.rev, "content": base64(&new)}),
    )
    .unwrap();
    assert_eq!(got["id"], json!(a));
    assert_eq!(got["path"], "a.mp4");
    assert_eq!(got["title"], "Welcome");
    assert_eq!(got["size"], json!(new.len()));
    assert_eq!(got["sha256"], json!(sha_of(&new)));
    assert!(got["rev"].as_u64().unwrap() > before.rev);
    assert_eq!(bytes_of(&lib, a), new);
    let (feed, _, _) = lib.changes(0, Duration::ZERO);
    assert!(feed.iter().any(|c| c.kind == "changed"
        && c.id == *a
        && c.detail.as_ref().is_some_and(|d| d["what"] == "file")));
    // One record: the item and its version.
    let last = records(&lib).pop().unwrap();
    assert_eq!(last["item"]["id"], json!(a));
    assert_eq!(last["replaced"]["of"], json!(a));
    let vs = versions(&lib, a);
    assert_eq!(vs.len(), 1);
    assert_eq!(vs[0]["file"], true);
    assert_eq!(vs[0]["size"], json!("the bytes of a".len()));

    // Made against the rev before: refused, nothing changed.
    let e = ask(
        &lib,
        kinds::REPLACE,
        json!({"id": a, "rev": before.rev, "content": base64(b"other")}),
    )
    .unwrap_err();
    assert!(e.starts_with(index::CHANGED_ELSEWHERE), "{e}");
    assert_eq!(bytes_of(&lib, a), new);
    // The same bytes again: nothing changes, no version.
    let now = lib.item(a).unwrap().rev;
    let same = ask(
        &lib,
        kinds::REPLACE,
        json!({"id": a, "content": base64(&new)}),
    )
    .unwrap();
    assert_eq!(same["rev"], json!(now));
    assert_eq!(versions(&lib, a).len(), 1);
    // A viewer may not; nor more than the inline limit; nor neither way.
    let viewer = lib.local(&json!({"op": "replace", "as": {"role": "viewer"}, "id": a,
            "content": base64(b"x")}));
    assert_eq!(viewer.unwrap_err(), LIBRARY_VIEWER);
    let big = vec![0u8; MAX_INLINE_BYTES + 1];
    assert!(
        ask(
            &lib,
            kinds::REPLACE,
            json!({"id": a, "content": base64(&big)})
        )
        .unwrap_err()
        .contains("at most")
    );
    assert!(ask(&lib, kinds::REPLACE, json!({"id": a})).is_err());
    // Pushed bytes need a machine of the site.
    assert_eq!(
        lib.local(&json!({"op": "replace", "id": a, "size": 5}))
            .unwrap_err(),
        NO_PUSH
    );
    // Another item's bytes: allowed, both stay.
    ask(
        &lib,
        kinds::REPLACE,
        json!({"id": a, "content": base64(b"the bytes of b")}),
    )
    .unwrap();
    assert_eq!(lib.item(a).unwrap().sha256, lib.item(b).unwrap().sha256);
    assert!(lib.item(b).is_some());
    drop(lib);
}

/// The bytes an item had: listed with their size, counted as room taken, given back as
/// a replace (the bytes of then kept in turn), and gone with their days.
#[test]
fn old_bytes_are_listed_given_back_and_let_go_of() {
    let base = TempDir::new("lib-replace-versions");
    let (lib, ids) = library(&base);
    let a = &ids[0];
    let room = lib.index.lock_ok().bytes();
    let new = b"twenty-six bytes, as new..".to_vec();
    ask(
        &lib,
        kinds::REPLACE,
        json!({"id": a, "content": base64(&new)}),
    )
    .unwrap();
    let old = "the bytes of a".len() as u64;
    assert_eq!(
        lib.index.lock_ok().bytes(),
        room - old + new.len() as u64 + old
    );
    let v1 = versions(&lib, a)[0]["id"].as_str().unwrap().to_owned();

    let back = lib
        .local(&json!({"op": "replaced_restore", "id": v1}))
        .unwrap();
    assert_eq!(back["id"], json!(a));
    assert_eq!(bytes_of(&lib, a), b"the bytes of a");
    let vs = versions(&lib, a);
    assert_eq!(vs.len(), 1, "{vs:?}");
    assert_ne!(vs[0]["id"], json!(v1));
    assert_eq!(vs[0]["size"], json!(new.len()));
    let v2 = vs[0]["id"].as_str().unwrap().to_owned();
    let kept_at = {
        let ix = lib.index.lock_ok();
        ix.trashed_at("a.mp4", &v2)
    };
    assert!(kept_at.join("a.mp4").is_file());
    assert!(!lib.index.lock_ok().trashed_at("a.mp4", &v1).exists());

    // Past the trash's days: gone, its bytes with it.
    {
        let mut ix = lib.index.lock_ok();
        ix.replaced.get_mut(&v2).unwrap().at = 0;
        ix.purge_trash();
    }
    assert!(versions(&lib, a).is_empty());
    assert!(!kept_at.exists());
    assert_eq!(lib.index.lock_ok().bytes(), room);
    drop(lib);
}

/// New bytes pushed: the rev is checked when asked and again once the bytes are in
/// (then dropped); in, the item has them and the old ones are a version.
#[test]
fn pushed_bytes_are_checked_again_once_in() {
    let base = TempDir::new("lib-replace-push");
    let (lib, ids) = library(&base);
    let a = &ids[0];
    let new = vec![7u8; 1000];
    let rev = lib.item(a).unwrap().rev;
    let offer = ask(
        &lib,
        kinds::REPLACE,
        json!({"id": a, "rev": rev, "size": new.len()}),
    )
    .unwrap();
    assert!(offer["file_id"].as_str().unwrap().starts_with("upload:"));
    // Changed meanwhile: the bytes, once in, are refused and dropped.
    lib.set_info(a, "Changed", &[]).unwrap();
    push(&lib, &offer, &new, true);
    let s = state(&lib, &offer);
    assert_eq!(s["state"], "failed");
    assert!(
        s["error"]
            .as_str()
            .unwrap()
            .starts_with(index::CHANGED_ELSEWHERE),
        "{s}"
    );
    assert_eq!(bytes_of(&lib, a), b"the bytes of a");
    let incoming = lib.dir.join(META_DIR).join(INCOMING_DIR);
    assert!(!incoming.join(offer["token"].as_str().unwrap()).exists());
    assert!(versions(&lib, a).is_empty());
    // Asked with a rev already old: refused at once.
    let stale = ask(
        &lib,
        kinds::REPLACE,
        json!({"id": a, "rev": rev, "size": new.len()}),
    );
    assert!(stale.unwrap_err().starts_with(index::CHANGED_ELSEWHERE));

    // With the rev of now, cut once on the way: in.
    let rev = lib.item(a).unwrap().rev;
    let offer = ask(
        &lib,
        kinds::REPLACE,
        json!({"id": a, "rev": rev, "size": new.len()}),
    )
    .unwrap();
    push(&lib, &offer, &new, false);
    assert_eq!(state(&lib, &offer)["state"], "cut");
    push(&lib, &offer, &new, true);
    let s = state(&lib, &offer);
    assert_eq!(s["state"], "done", "{s}");
    assert_eq!(s["item"], json!(a));
    assert_eq!(bytes_of(&lib, a), new);
    let item = lib.item(a).unwrap();
    assert_eq!(item.title, "Changed");
    assert!(item.rev > rev);
    assert_eq!(versions(&lib, a).len(), 1);
    drop(lib);
}

fn make_set(lib: &LibraryServer) -> String {
    let s = ask(lib, kinds::SET_MAKE, json!({"name": "Sunday"})).unwrap();
    s["id"].as_str().unwrap().to_owned()
}

fn entries(lib: &LibraryServer, set: &str) -> Vec<Value> {
    let s = ask(lib, kinds::SETS, json!({ "id": set })).unwrap();
    s["entries"].as_array().cloned().unwrap_or_default()
}

/// An entry made with its file in the request: an item made of the file where it says,
/// and the entry naming it, written as one record. One refused leaves no file and no
/// item.
#[test]
fn an_entry_made_with_its_file_is_one_record() {
    let base = TempDir::new("lib-replace-entry-make");
    let (lib, _) = library(&base);
    let set = make_set(&lib);
    let bytes = b"a presentation".to_vec();
    let entry = ask(
        &lib,
        kinds::SET_ENTRY_MAKE,
        json!({"set": set, "kind": "presentation", "name": "Welcome",
                "content": {"name": "Welcome.pptx", "folder": "Shows", "base64": base64(&bytes)}}),
    )
    .unwrap();
    let item = entry["item"].as_str().unwrap().to_owned();
    assert_eq!(entry["name"], "Welcome");
    assert_eq!(lib.rel_path(&item).unwrap(), "Shows/Welcome.pptx");
    assert_eq!(bytes_of(&lib, &item), bytes);
    assert_eq!(lib.item(&item).unwrap().sha256.unwrap(), sha_of(&bytes));
    let last = records(&lib).pop().unwrap();
    assert_eq!(last["item"]["id"], json!(item));
    // (The set as the parts that changed: the new entry, its list, its head.)
    assert_eq!(last["set_parts"]["id"], json!(set));
    assert_eq!(last["set_parts"]["entries"][0]["name"], "Welcome");
    assert_eq!(entries(&lib, &set).len(), 1);

    // Refused (a kind that isn't one; both an item and content; a viewer): nothing.
    let items = lib.catalog().items.len();
    let bad = json!({"set": set, "kind": "Not A Kind", "name": "x",
            "content": {"name": "Other.pptx", "folder": "Shows", "base64": base64(b"x")}});
    assert!(ask(&lib, kinds::SET_ENTRY_MAKE, bad).is_err());
    let both = json!({"set": set, "kind": "presentation", "name": "x", "item": item,
            "content": {"name": "Other.pptx", "base64": base64(b"x")}});
    assert!(ask(&lib, kinds::SET_ENTRY_MAKE, both).is_err());
    let viewer = lib.local(&json!({"op": "set_entry_make", "as": {"role": "viewer"},
            "set": set, "kind": "presentation", "name": "x",
            "content": {"name": "Other.pptx", "base64": base64(b"x")}}));
    assert_eq!(viewer.unwrap_err(), LIBRARY_VIEWER);
    assert_eq!(lib.catalog().items.len(), items);
    assert!(!lib.dir.join("Shows/Other.pptx").exists());
    assert_eq!(entries(&lib, &set).len(), 1);
    drop(lib);
}

/// The host's program makes and changes an entry with a file from a path, of any
/// size, in one call: the item made of a copy (the file stays), under the file's own
/// name unless one is given, one record; a change replaces the item's bytes and keeps
/// the old ones. One refused leaves no file and no item.
#[test]
fn the_host_makes_an_entry_with_a_file_from_a_path() {
    let base = TempDir::new("lib-replace-entry-from");
    let (lib, _) = library(&base);
    let set = make_set(&lib);
    let outside = base.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    let big = vec![7u8; MAX_INLINE_BYTES + 10];
    let path = outside.join("Welcome.pptx");
    std::fs::write(&path, &big).unwrap();
    let entry = lib
        .set_entry_make_from(
            &json!({"set": set, "kind": "presentation", "name": "Welcome",
                    "content": {"folder": "Shows"}}),
            &path,
        )
        .unwrap();
    let item = entry["item"].as_str().unwrap().to_owned();
    assert_eq!(lib.rel_path(&item).unwrap(), "Shows/Welcome.pptx");
    assert_eq!(bytes_of(&lib, &item), big);
    assert!(path.is_file(), "the file given stays");
    let last = records(&lib).pop().unwrap();
    assert_eq!(last["item"]["id"], json!(item));
    assert_eq!(last["set_parts"]["entries"][0]["name"], "Welcome");
    // Changed with another file: the same item, new bytes, the old kept.
    let next = outside.join("next.bin");
    std::fs::write(&next, b"second").unwrap();
    let changed = lib
        .set_entry_change_from(
            &json!({"set": set, "id": entry["id"], "rev": entry["rev"]}),
            &next,
        )
        .unwrap();
    assert_eq!(changed["item"], json!(item));
    assert_eq!(bytes_of(&lib, &item), b"second");
    assert_eq!(lib.rel_path(&item).unwrap(), "Shows/Welcome.pptx");
    assert_eq!(versions(&lib, &item).len(), 1);
    // Refused: a viewer, an item named too, a kind that isn't one, no such file.
    let items = lib.catalog().items.len();
    let ask = |v: Value, p: &Path| lib.set_entry_make_from(&v, p);
    let viewer = json!({"set": set, "kind": "presentation", "name": "x",
            "as": {"role": "viewer"}});
    assert_eq!(ask(viewer, &next).unwrap_err(), LIBRARY_VIEWER);
    let both = json!({"set": set, "kind": "presentation", "name": "x", "item": item});
    assert!(ask(both, &next).is_err());
    let bad = json!({"set": set, "kind": "Not A Kind", "name": "x"});
    assert!(ask(bad, &next).is_err());
    let ok = json!({"set": set, "kind": "presentation", "name": "x"});
    assert!(ask(ok, &outside.join("none.bin")).is_err());
    assert_eq!(lib.catalog().items.len(), items);
    assert_eq!(entries(&lib, &set).len(), 1);
    let incoming = lib.dir.join(META_DIR).join(INCOMING_DIR);
    assert_eq!(std::fs::read_dir(incoming).map_or(0, |d| d.count()), 0);
    drop(lib);
}

/// An entry made with a pushed file: nothing of it shows until the file is in, then
/// both, `upload_state` answering the entry. A push never finished leaves nothing.
#[test]
fn an_entry_made_with_a_pushed_file_shows_once_it_is_in() {
    let base = TempDir::new("lib-replace-entry-push");
    let (lib, _) = library(&base);
    let set = make_set(&lib);
    let bytes = vec![3u8; 2000];
    let ask_make = |name: &str| {
        ask(
                &lib,
                kinds::SET_ENTRY_MAKE,
                json!({"set": set, "kind": "playlist", "name": name,
                    "content": {"name": format!("{name}.json"), "folder": "Lists", "size": bytes.len()}}),
            )
            .unwrap()
    };
    let items = lib.catalog().items.len();
    let offer = ask_make("Songs");
    assert!(offer["token"].is_string());
    push(&lib, &offer, &bytes, false);
    assert!(entries(&lib, &set).is_empty());
    assert_eq!(lib.catalog().items.len(), items);
    push(&lib, &offer, &bytes, true);
    let s = state(&lib, &offer);
    assert_eq!(s["state"], "done", "{s}");
    let entry = &s["entry"];
    assert_eq!(entry["name"], "Songs");
    let item = entry["item"].as_str().unwrap();
    assert_eq!(s["item"], json!(item));
    assert_eq!(lib.rel_path(item).unwrap(), "Lists/Songs.json");
    assert_eq!(entries(&lib, &set).len(), 1);
    let last = records(&lib).pop().unwrap();
    assert!(
        last["item"].is_object() && last["set_parts"].is_object(),
        "{last}"
    );

    // Offered, half pushed, then given up: nothing of it, its bytes gone.
    let offer = ask_make("Hymns");
    push(&lib, &offer, &bytes, false);
    // (The first look sees what came since the last one; the next, nothing more.)
    lib.end_old_uploads(Instant::now() + Duration::from_secs(2 * 24 * 3600));
    lib.end_old_uploads(Instant::now() + Duration::from_secs(4 * 24 * 3600));
    assert!(ask(&lib, kinds::UPLOAD_STATE, json!({"token": offer["token"]})).is_err());
    assert_eq!(entries(&lib, &set).len(), 1);
    assert_eq!(lib.catalog().items.len(), items + 1);
    let incoming = lib.dir.join(META_DIR).join(INCOMING_DIR);
    let left: Vec<_> = std::fs::read_dir(&incoming)
        .into_iter()
        .flatten()
        .flatten()
        .collect();
    assert!(left.is_empty(), "{left:?}");
    drop(lib);
}

/// An entry changed with content: its item gets the bytes as a replace (the entry's rev
/// the check, the entry's rev up); an entry without an item gets a new one.
#[test]
fn an_entry_changed_with_content_replaces_its_items_bytes() {
    let base = TempDir::new("lib-replace-entry-change");
    let (lib, _) = library(&base);
    let set = make_set(&lib);
    let content = |b: &[u8]| json!({"name": "Welcome.pptx", "base64": base64(b)});
    let made = ask(
        &lib,
        kinds::SET_ENTRY_MAKE,
        json!({"set": set, "kind": "presentation", "name": "Welcome",
                "content": content(b"first")}),
    )
    .unwrap();
    let (id, item) = (
        made["id"].as_str().unwrap().to_owned(),
        made["item"].as_str().unwrap().to_owned(),
    );
    let item_rev = lib.item(&item).unwrap().rev;
    let changed = ask(
        &lib,
        kinds::SET_ENTRY_CHANGE,
        json!({"set": set, "id": id, "rev": made["rev"], "content": content(b"second")}),
    )
    .unwrap();
    assert_eq!(changed["item"], json!(item));
    assert!(changed["rev"].as_u64() > made["rev"].as_u64());
    assert_eq!(bytes_of(&lib, &item), b"second");
    assert!(lib.item(&item).unwrap().rev > item_rev);
    assert_eq!(versions(&lib, &item).len(), 1);
    let last = records(&lib).pop().unwrap();
    assert!(
        last["item"].is_object() && last["replaced"].is_object() && last["set_parts"].is_object(),
        "{last}"
    );
    // The entry's rev seen before: refused, the bytes as they are.
    let stale = ask(
        &lib,
        kinds::SET_ENTRY_CHANGE,
        json!({"set": set, "id": id, "rev": made["rev"], "content": content(b"third")}),
    );
    assert!(stale.unwrap_err().starts_with(index::CHANGED_ELSEWHERE));
    assert_eq!(bytes_of(&lib, &item), b"second");

    // An entry with no item: a new item of the file.
    let bare = ask(
        &lib,
        kinds::SET_ENTRY_MAKE,
        json!({"set": set, "kind": "playlist", "name": "Songs"}),
    )
    .unwrap();
    let got = ask(
        &lib,
        kinds::SET_ENTRY_CHANGE,
        json!({"set": set, "id": bare["id"], "name": "Hymns",
                "content": {"name": "Hymns.json", "folder": "Lists", "base64": base64(b"[]")}}),
    )
    .unwrap();
    assert_eq!(got["name"], "Hymns");
    let new = got["item"].as_str().unwrap();
    assert_eq!(lib.rel_path(new).unwrap(), "Lists/Hymns.json");
    drop(lib);
}

/// Entries deleted with their items: an item no entry and no set holds then goes into
/// the trash; one another entry or a set still holds stays.
#[test]
fn deleting_entries_with_their_items_keeps_those_still_held() {
    let base = TempDir::new("lib-replace-entry-delete");
    let (lib, ids) = library(&base);
    let (x, y, z) = (&ids[0], &ids[1], &ids[2]);
    let set = make_set(&lib);
    let entry = |name: &str, item: &str| -> String {
        let e = ask(
            &lib,
            kinds::SET_ENTRY_MAKE,
            json!({"set": set, "kind": "presentation", "name": name, "item": item}),
        )
        .unwrap();
        e["id"].as_str().unwrap().to_owned()
    };
    let (e1, e2, e3, e4) = (entry("1", x), entry("2", y), entry("3", y), entry("4", z));
    ask(
        &lib,
        kinds::SET_ITEMS,
        json!({"id": set, "how": "add", "ids": [z]}),
    )
    .unwrap();
    let got = ask(
        &lib,
        kinds::SET_ENTRY_DELETE,
        json!({"set": set, "ids": [e1, e2, e4], "with_items": true}),
    )
    .unwrap();
    assert_eq!(got["deleted"], json!([e1, e2, e4]));
    assert_eq!(got["trashed"], json!([x]));
    assert!(lib.item(x).is_none());
    assert!(
        lib.trash()["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["id"] == json!(x))
    );
    assert!(lib.item(y).is_some() && lib.item(z).is_some());
    assert_eq!(entries(&lib, &set).len(), 1);
    assert_eq!(entries(&lib, &set)[0]["id"], json!(e3));
    // Without `with_items`: the items stay.
    let got = ask(
        &lib,
        kinds::SET_ENTRY_DELETE,
        json!({"set": set, "ids": [e3]}),
    )
    .unwrap();
    assert!(got.get("trashed").is_none());
    assert!(lib.item(y).is_some());
    drop(lib);
}

/// The bytes an item had, set aside for new ones that couldn't take their place, and not to be
/// put back either: the item is in the trash with them, not removed.
#[test]
fn a_replace_that_fails_keeps_the_old_bytes() {
    let base = TempDir::new("lib-replace-kept");
    let (lib, ids) = library(&base);
    {
        let mut ix = lib.index.lock_ok();
        let e = ix.get(&ids[0]).unwrap().clone();
        let v = ix.keep_replaced("item", &e.id, json!({"path": e.path, "file": true}), "ann");
        let d = ix.trash_dir_of(&e.path).join(&v);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::rename(lib.dir.join("a.mp4"), d.join("a.mp4")).unwrap();
        let why = ix.keep_what_it_had(&e, Some(&v), &d, "ann", "the share went");
        assert!(
            why.starts_with("the share went") && why.contains("trash"),
            "{why}"
        );
        assert!(ix.replaced(None).is_empty() && ix.get(&e.id).is_none());
        ix.save().unwrap();
    }
    assert_eq!(lib.restore(&ids[0]).unwrap().path, "a.mp4");
    assert_eq!(bytes_of(&lib, &ids[0]), b"the bytes of a");
}

/// New bytes that can't be read: refused, with the item and its file as they were and no
/// version kept.
#[test]
fn a_replace_with_no_file_changes_nothing() {
    let base = TempDir::new("lib-replace-none");
    let (lib, ids) = library(&base);
    let r = lib
        .index
        .lock_ok()
        .replace_file(&ids[0], &base.join("none"), &sha_of(b"none"), "ann");
    assert!(r.is_err());
    assert_eq!(bytes_of(&lib, &ids[0]), b"the bytes of a");
    assert!(versions(&lib, &ids[0]).is_empty());
}
