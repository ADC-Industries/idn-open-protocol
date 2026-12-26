use super::*;
use idn_common::testing::TempDir;

fn text(p: &Path) -> String {
    std::fs::read_to_string(p).unwrap()
}

#[test]
fn each_kind_has_its_files() {
    let (mix, edit) = (NamedFiles::Mix, NamedFiles::Edit);
    assert_eq!(mix.file("a_1").as_deref(), Some("mix.a_1.jsonl"));
    assert_eq!(mix.history("a_1"), None);
    assert_eq!(edit.file("a_1").as_deref(), Some("edit.a_1.json"));
    assert_eq!(edit.history("a_1").as_deref(), Some("edit.a_1.undo.jsonl"));
    for bad in ["", "a b", "a/b", "..", "a.b", &"x".repeat(41)] {
        assert!(!file_name_ok(bad) && mix.file(bad).is_none() && edit.history(bad).is_none());
        let e = mix.save(Path::new("nowhere"), bad, b"").unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
    }
}

/// What goes along when one is moved: an edit list's history; a mix version's one before.
/// One replaced is kept, and nothing is replaced unasked.
#[test]
fn one_moves_with_what_is_its_own() {
    let root = TempDir::new("lib-store-moves");
    let rec = root.path().join("rec");
    let p = Places::new(&rec, root.path().join("versions").join("id"));
    let (here, there) = (p.dir(Store::Local), p.dir(Store::Library));
    for kind in [NamedFiles::Mix, NamedFiles::Edit] {
        let file = kind.file("a").unwrap();
        kind.save(here, "a", b"one").unwrap();
        kind.save(here, "a", b"two").unwrap();
        assert_eq!(text(&here.join(bak(&file))), "one");
        assert_eq!(p.find(kind, "a"), Some(Store::Local));
        if let Some(h) = kind.history("a") {
            std::fs::write(here.join(h), b"steps").unwrap();
        }
        p.move_to(kind, "a", Store::Library, false).unwrap();
        p.tidy(Store::Local);
        assert!(!here.exists(), "its last file gone, the folder too");
        assert_eq!(p.find(kind, "a"), Some(Store::Library));
        assert_eq!(text(&there.join(&file)), "two");
        assert_eq!(there.join(bak(&file)).exists(), kind == NamedFiles::Mix);
        if let Some(h) = kind.history("a") {
            assert_eq!(text(&there.join(h)), "steps");
        }
        // One of its name there: refused, then replaced and kept.
        kind.save(here, "a", b"new").unwrap();
        let e = p.move_to(kind, "a", Store::Library, false).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(text(&here.join(&file)), "new");
        p.move_to(kind, "a", Store::Library, true).unwrap();
        assert_eq!(text(&there.join(&file)), "new");
        assert_eq!(text(&there.join(bak(&file))), "two");
        // (Its history was none: the replaced one's is not left to it.)
        assert!(kind.history("a").is_none_or(|h| !there.join(h).exists()));
        kind.remove(there, "a").unwrap();
        assert_eq!(p.find(kind, "a"), None);
        assert_eq!(std::fs::read_dir(there).unwrap().count(), 0);
    }
}

#[test]
fn a_save_is_taken_back() {
    let dir = TempDir::new("lib-store-unsave");
    let kind = NamedFiles::Edit;
    kind.save(dir.path(), "a", b"one").unwrap();
    kind.save(dir.path(), "a", b"two").unwrap();
    kind.unsave(dir.path(), "a").unwrap();
    assert_eq!(kind.read(dir.path(), "a").unwrap(), Some(b"one".to_vec()));
    assert_eq!(kind.read(dir.path(), "b").unwrap(), None);
    // A save that changed nothing, taken back: the file stays, nothing beside it.
    kind.save(dir.path(), "a", b"one").unwrap();
    kind.unsave(dir.path(), "a").unwrap();
    assert_eq!(kind.read(dir.path(), "a").unwrap(), Some(b"one".to_vec()));
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

/// Only what the desk makes counts, and each file made, changed or taken away since it
/// was sent is told.
#[test]
fn what_is_unsent_is_told() {
    let dir = TempDir::new("lib-store-unsent");
    let d = dir.path();
    for f in ["mix.a.jsonl", "edit.b.json", "edit.b.undo.jsonl"] {
        std::fs::write(d.join(f), b"1").unwrap();
    }
    for f in [
        "edit.b.lock",
        "mix.a.jsonl.bak",
        "moves.jsonl",
        "session.json",
    ] {
        std::fs::write(d.join(f), b"1").unwrap();
    }
    let sent = desk_files(d);
    assert_eq!(sent.len(), 3);
    assert!(desk_files_unsent(&sent, &sent).is_empty());
    assert_eq!(desk_files_unsent(&sent, &DeskFiles::new()).len(), 3);
    std::fs::write(d.join("mix.a.jsonl"), b"longer").unwrap();
    std::fs::write(d.join("mix.c.jsonl"), b"new").unwrap();
    std::fs::remove_file(d.join("edit.b.json")).unwrap();
    let now = desk_files(d);
    assert_eq!(
        desk_files_unsent(&now, &sent),
        ["mix.a.jsonl", "mix.c.jsonl"]
    );
    assert_eq!(desk_files_gone(&now, sent.keys()), ["edit.b.json"]);
}

/// What goes with one can't be read: the move is refused, and both places are as they were.
#[test]
fn a_move_that_cant_read_all_moves_nothing() {
    let root = TempDir::new("lib-store-unread");
    let (from, to) = (root.path().join("from"), root.path().join("to"));
    // An edit list's history. (A folder in its place: it can't be read.)
    let kind = NamedFiles::Edit;
    let (file, history) = (kind.file("a").unwrap(), kind.history("a").unwrap());
    kind.save(&from, "a", b"new").unwrap();
    std::fs::create_dir(from.join(&history)).unwrap();
    kind.save(&to, "a", b"old").unwrap();
    std::fs::write(to.join(&history), b"steps").unwrap();
    assert!(kind.move_to("a", &from, &to, true).is_err());
    assert_eq!(text(&from.join(&file)), "new");
    assert!(from.join(&history).is_dir());
    assert_eq!(text(&to.join(&file)), "old");
    assert_eq!(text(&to.join(&history)), "steps");
    // A mix version's one before.
    let kind = NamedFiles::Mix;
    let file = kind.file("a").unwrap();
    kind.save(&from, "a", b"new").unwrap();
    std::fs::create_dir(from.join(bak(&file))).unwrap();
    assert!(kind.move_to("a", &from, &to, false).is_err());
    assert_eq!(text(&from.join(&file)), "new");
    assert!(!kind.there(&to, "a"));
}
