#[test]
fn names_safe_on_every_system() {
    use super::{safe_name, windows_device};
    for n in [
        "Easter",
        "Sunday service.mp4",
        "a.b.c",
        "été",
        "CONSOLE",
        "com10",
        "COMX",
        "LPT",
        "x.con",
        " lead",
    ] {
        assert!(safe_name(n), "{n:?}");
    }
    let long = "a".repeat(256);
    for n in [
        "",
        ".",
        "..",
        ".hidden",
        "trailing.",
        "trailing ",
        "a/b",
        "a\\b",
        "C:",
        "a<b",
        "a>b",
        "a\"b",
        "a|b",
        "a?b",
        "a*b",
        "tab\t",
        "nul\0",
        "CON",
        "con.txt",
        "Prn.1",
        "aux",
        "NUL.tar.gz",
        "com1",
        "LPT9.log",
        "COM¹",
        "nul .txt",
        long.as_str(),
    ] {
        assert!(!safe_name(n), "{n:?}");
    }
    assert!(safe_name(&"a".repeat(255)));
    assert!(windows_device("lpt0") && !windows_device("lpt") && !windows_device("COM12"));
}

#[test]
fn a_name_is_made_safe_and_short() {
    use super::to_safe_name as to;
    for (name, safe) in [
        ("Easter.mp4", Some("Easter.mp4")),
        ("Sun: 9/12?", Some("Sun_ 9_12_")),
        ("  take. . ", Some("take")),
        ("con.mp4", Some("_con.mp4")),
        ("a\tb", Some("a_b")),
        ("", None),
        (" .. ", None),
        (".hidden", None),
    ] {
        assert_eq!(to(name, 200).as_deref(), safe, "{name:?}");
    }
    assert_eq!(to(&"é".repeat(150), 200).unwrap().len(), 200);
    assert_eq!(to(&"é".repeat(150), 201).unwrap().len(), 200);
    // (Cut at a space: none is left at the end.)
    assert_eq!(to("abc def", 4).as_deref(), Some("abc"));
}

/// A file there already, or a folder, keeps its name and its bytes; the new one is numbered.
#[test]
fn a_new_file_never_takes_the_place_of_another() {
    use super::take_new_file;
    let d = crate::testing::TempDir::new("fsutil-take-new-file");
    let at = d.join("a.mp4");
    assert_eq!(take_new_file(&at).unwrap(), at);
    std::fs::write(&at, b"kept").unwrap();
    std::fs::create_dir(d.join("a (2).mp4")).unwrap();
    assert_eq!(take_new_file(&at).unwrap(), d.join("a (3).mp4"));
    assert_eq!(std::fs::read(&at).unwrap(), b"kept");
    // Its folder gone: said, not made elsewhere.
    assert!(take_new_file(&d.join("gone/a.mp4")).is_err());
}

#[test]
fn a_free_name_is_numbered_from_two() {
    use super::{free_folder_name, free_name, new_folder, numbered_name};
    for (path, second) in [
        ("a.wav", "a (2).wav"),
        ("x.y/a.tar.gz", "x.y/a.tar (2).gz"),
        ("x.y/plain", "x.y/plain (2)"),
        (".notes", ".notes (2)"),
        ("x/.notes", "x/.notes (2)"),
    ] {
        assert_eq!(numbered_name(path, 1), path);
        assert_eq!(numbered_name(path, 2), second);
        assert_eq!(free_name(path, |_| false), path);
        assert_eq!(free_name(path, |c| c == path), second);
    }
    let there = ["a.wav", "a (2).wav", "a (3).wav"];
    assert_eq!(free_name("a.wav", |c| there.contains(&c)), "a (4).wav");
    let there = ["9.30 service", "9.30 service (2)"];
    assert_eq!(
        free_folder_name("9.30 service", |c| there.contains(&c)),
        "9.30 service (3)"
    );
    let d = crate::testing::TempDir::new("fsutil-new-folder");
    let root = d.join("made/too");
    assert_eq!(
        new_folder(&root, "9.30", |_| false).unwrap(),
        root.join("9.30")
    );
    let third = new_folder(&root, "9.30", |n| n == "9.30 (2)").unwrap();
    assert_eq!(third, root.join("9.30 (3)"));
    assert!(third.is_dir() && !root.join("9.30 (2)").exists());
    // One that can't be made is said, not tried under ever new names.
    std::fs::write(d.join("file"), b"x").unwrap();
    assert!(new_folder(&d.join("file"), "a", |_| false).is_err());
    assert!(new_folder(&root, "no/such", |_| false).is_err());
}

#[test]
fn paths_inside_folders() {
    use super::{dir_inside, file_inside, new_file_inside};
    let root = crate::testing::TempDir::new("fsutil-inside");
    let other = crate::testing::TempDir::new("fsutil-outside");
    std::fs::create_dir_all(root.join("sub")).unwrap();
    std::fs::write(root.join("sub/a.csv"), b"x").unwrap();
    std::fs::write(other.join("b.csv"), b"x").unwrap();
    let roots = vec![root.to_path_buf()];
    assert!(file_inside(&roots, &root.join("sub/a.csv"), None).is_some());
    assert!(file_inside(&roots, std::path::Path::new("sub/a.csv"), Some(&root)).is_some());
    assert!(file_inside(&roots, std::path::Path::new("sub/a.csv"), None).is_none());
    assert!(file_inside(&roots, &root.join("sub/../../x"), None).is_none());
    assert!(file_inside(&roots, &other.join("b.csv"), None).is_none());
    assert!(
        file_inside(&roots, &root.join("sub"), None).is_none(),
        "a folder isn't a file"
    );
    assert!(dir_inside(&roots, &root.join("sub"), None).is_some());
    assert!(dir_inside(&roots, &root, None).is_some());
    assert!(dir_inside(&roots, &other, None).is_none());
    assert!(new_file_inside(&roots, &root.join("sub/new.mp4"), None).is_some());
    assert!(new_file_inside(&roots, &root.join("nope/new.mp4"), None).is_none());
    assert!(new_file_inside(&roots, &other.join("new.mp4"), None).is_none());
    assert!(new_file_inside(&roots, &root.join("sub/.."), None).is_none());
    assert!(new_file_inside(&roots, &root.join("sub/."), None).is_none());
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(other.join("b.csv"), root.join("sub/link.csv")).unwrap();
        assert!(file_inside(&roots, &root.join("sub/link.csv"), None).is_none());
        assert!(new_file_inside(&roots, &root.join("sub/link.csv"), None).is_none());
        std::os::unix::fs::symlink(&*other, root.join("out")).unwrap();
        assert!(new_file_inside(&roots, &root.join("out/x.mp4"), None).is_none());
    }
    assert!(file_inside(&[], &root.join("sub/a.csv"), None).is_none());
}

use super::*;

#[test]
fn a_saved_file_that_cant_be_read_is_set_aside_not_overwritten() {
    let dir = crate::testing::TempDir::new("load-saved");
    let p = dir.join("node.xml");
    let parse = |b: &[u8]| {
        std::str::from_utf8(b)
            .ok()
            .filter(|t| t.starts_with('<'))
            .map(str::to_owned)
    };
    assert_eq!(load_saved(&p, parse), Ok(None), "none yet: a fresh start");
    std::fs::write(&p, "<ok/>").unwrap();
    assert_eq!(load_saved(&p, parse), Ok(Some("<ok/>".to_owned())));
    std::fs::write(&p, "garbage").unwrap();
    let e = load_saved(&p, parse).unwrap_err();
    assert!(e.contains("set aside"), "{e}");
    assert!(!p.exists(), "moved out of the way of the next save");
    let aside: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .collect();
    assert_eq!(aside.len(), 1);
    assert_eq!(
        std::fs::read(aside[0].path()).unwrap(),
        b"garbage",
        "kept as it was"
    );
}

#[test]
fn in_place_a_file_that_cant_be_read_is_left_where_it_is() {
    let dir = crate::testing::TempDir::new("load-in-place");
    let p = dir.join("users.json");
    let parse = |b: &[u8]| serde_json::from_slice::<serde_json::Value>(b).ok();
    assert_eq!(load_saved_in_place(&p, parse), Ok(None));
    // Can't be read at all (a folder where the file is): left, never moved.
    std::fs::create_dir(&p).unwrap();
    let e = load_saved_in_place(&p, parse).unwrap_err();
    assert!(e.contains("left in place"), "{e}");
    assert!(p.is_dir());
    assert!(super::set_aside_copies(&p).is_empty());
    std::fs::remove_dir(&p).unwrap();
    // Reads but doesn't parse: set aside as load_saved does.
    std::fs::write(&p, b"{\"users\":").unwrap();
    let e = load_saved_in_place(&p, parse).unwrap_err();
    assert!(e.contains("set aside"), "{e}");
    assert!(!p.exists());
    assert_eq!(super::set_aside_copies(&p).len(), 1);
}

/// A damaged file copied aside whose original can't be removed is a damaged one all the
/// same, not one that can't be read; the looks after it make no second copy, and a save
/// replaces it.
#[test]
fn a_damaged_file_that_cant_be_removed_is_copied_aside_once() {
    let dir = crate::testing::TempDir::new("set-aside-stays");
    let p = dir.join("site.json");
    let parse = |b: &[u8]| serde_json::from_slice::<serde_json::Value>(b).ok();
    fn stuck(_: &Path) -> io::Result<()> {
        Err(io::Error::from(io::ErrorKind::PermissionDenied))
    }
    std::fs::write(&p, b"{\"a\":").unwrap();
    for _ in 0..3 {
        let read = super::load_saved_as(&p, KEEP_SET_ASIDE, false, stuck, parse);
        assert!(
            matches!(&read, Saved::Damaged(why) if why.contains("copied aside")),
            "{read:?}"
        );
        assert!(p.exists());
        let copies = super::set_aside_copies(&p);
        assert_eq!(copies.len(), 1, "{copies:?}");
        assert_eq!(std::fs::read(&copies[0]).unwrap(), b"{\"a\":");
    }
    // It can be removed again: gone, its one copy kept.
    assert!(matches!(read_saved(&p, parse), Saved::Damaged(_)));
    assert!(!p.exists());
    assert_eq!(super::set_aside_copies(&p).len(), 1);
    assert_eq!(read_saved(&p, parse), Saved::Read(None));
    // Damaged another way: a copy of its own.
    std::fs::write(&p, b"{\"b\":").unwrap();
    let read = super::load_saved_as(&p, KEEP_SET_ASIDE, false, stuck, parse);
    assert!(matches!(read, Saved::Damaged(_)), "{read:?}");
    assert_eq!(super::set_aside_copies(&p).len(), 2);
    write_atomic(&p, b"[1]").unwrap();
    assert_eq!(
        read_saved(&p, parse),
        Saved::Read(Some(serde_json::json!([1])))
    );
    // One that can't be read at all is neither.
    std::fs::remove_file(&p).unwrap();
    std::fs::create_dir(&p).unwrap();
    assert!(matches!(read_saved(&p, parse), Saved::Unread(_)));
}

/// A file that can't be read (a folder where it is) is left; back in place it is read
/// again, and the next write needs no copy of it.
#[test]
fn a_file_that_cant_be_read_stays_and_is_read_again() {
    let dir = crate::testing::TempDir::new("load-unread");
    let p = dir.join("desk.json");
    std::fs::create_dir(&p).unwrap();
    let e = load_json::<serde_json::Value>(&p).unwrap_err().to_string();
    assert!(e.contains("left in place"), "{e}");
    assert!(p.is_dir(), "not moved");
    assert!(super::set_aside_copies(&p).is_empty());
    std::fs::remove_dir(&p).unwrap();
    std::fs::write(&p, b"[1]").unwrap();
    assert_eq!(load_json(&p).unwrap(), Some(serde_json::json!([1])));
    super::write_atomic(&p, b"[1,2]").unwrap();
    assert!(super::set_aside_copies(&p).is_empty());
}

/// Whoever went on without a file that couldn't be read and saves: the old one is kept,
/// once. A look by a caller that never goes on without it changes nothing in that.
#[test]
fn an_unread_file_is_set_aside_by_the_save_that_replaces_it() {
    let dir = crate::testing::TempDir::new("save-unread");
    for private in [false, true] {
        let p = dir.join(if private { "keys.json" } else { "desk.json" });
        std::fs::create_dir(&p).unwrap();
        assert!(load_json::<serde_json::Value>(&p).is_err());
        std::fs::remove_dir(&p).unwrap();
        std::fs::write(&p, b"[1]").unwrap();
        let parse = |b: &[u8]| serde_json::from_slice::<serde_json::Value>(b).ok();
        assert!(load_saved_in_place(&p, parse).unwrap().is_some());
        for text in ["[2]", "[3]"] {
            super::put(&p, text.as_bytes(), private, true).unwrap();
            assert_eq!(std::fs::read(&p).unwrap(), text.as_bytes());
            let copies = super::set_aside_copies(&p);
            assert_eq!(copies.len(), 1, "{copies:?}");
            assert_eq!(std::fs::read(&copies[0]).unwrap(), b"[1]");
        }
    }
}

/// A write that can't replace the file leaves it as it was, no copy made, and it is still
/// kept by the write that can.
#[test]
fn a_failed_save_leaves_an_unread_file_in_place() {
    let dir = crate::testing::TempDir::new("save-unread-fails");
    let p = dir.join("desk.json");
    std::fs::create_dir(&p).unwrap();
    assert!(load_json::<serde_json::Value>(&p).is_err());
    std::fs::remove_dir(&p).unwrap();
    std::fs::write(&p, b"[1]").unwrap();
    assert!(super::replace(&dir.join("no-such.tmp"), &p).is_err());
    assert_eq!(std::fs::read(&p).unwrap(), b"[1]");
    assert!(super::set_aside_copies(&p).is_empty());
    super::write_atomic(&p, b"[2]").unwrap();
    assert_eq!(super::set_aside_copies(&p).len(), 1);
}

#[test]
fn set_asides_never_replace_each_other_and_the_oldest_go() {
    let dir = crate::testing::TempDir::new("set-aside-names");
    let p = dir.join("desk.json");
    let asides = || super::set_aside_copies(&p);
    // The oldest, the first to go.
    std::fs::write(dir.join("desk.json.bad-100-1-0"), b"old").unwrap();
    // Two in the same second: both kept, under names of their own.
    for text in ["one", "two"] {
        std::fs::write(&p, text).unwrap();
        assert!(load_json::<serde_json::Value>(&p).is_err());
    }
    let a = asides();
    assert_eq!(a.len(), 3, "{a:?}");
    assert_eq!(std::fs::read(&a[1]).unwrap(), b"one");
    assert_eq!(std::fs::read(&a[2]).unwrap(), b"two");
    // More than KEEP_SET_ASIDE: the oldest removed, the newest kept.
    for i in 0..KEEP_SET_ASIDE + 2 {
        std::fs::write(&p, format!("bad {i}")).unwrap();
        assert!(load_json::<serde_json::Value>(&p).is_err());
    }
    let a = asides();
    assert_eq!(a.len(), KEEP_SET_ASIDE, "{a:?}");
    assert!(!dir.join("desk.json.bad-100-1-0").exists());
    assert_eq!(
        std::fs::read(a.last().unwrap()).unwrap(),
        format!("bad {}", KEEP_SET_ASIDE + 1).as_bytes()
    );
    // Another file's copies, or names only alike, aren't counted or removed.
    std::fs::write(dir.join("desk.json.bak.bad-1-2-3"), b"x").unwrap();
    std::fs::write(dir.join("desk.json.bad-notes"), b"x").unwrap();
    // (Nor a name of only a time, which no build makes.)
    std::fs::write(dir.join("desk.json.bad-100"), b"x").unwrap();
    assert_eq!(asides().len(), KEEP_SET_ASIDE);
    assert_eq!(super::remove_set_asides(&p), KEEP_SET_ASIDE);
    assert!(asides().is_empty());
    assert!(dir.join("desk.json.bad-notes").exists());
}

/// A copy set aside is the file as it was, the newest few kept or all of them; one that
/// can't be made leaves nothing, and removes no older one.
#[test]
fn a_copy_is_set_aside_before_older_ones_go() {
    let dir = crate::testing::TempDir::new("copy-aside");
    let p = dir.join("list.json");
    for i in 0..KEEP_SET_ASIDE + 2 {
        std::fs::write(&p, format!("{i}")).unwrap();
        let aside = super::copy_aside_keeping(&p, usize::MAX).unwrap();
        assert_eq!(std::fs::read(aside).unwrap(), std::fs::read(&p).unwrap());
    }
    assert_eq!(super::set_aside_copies(&p).len(), KEEP_SET_ASIDE + 2);
    std::fs::remove_file(&p).unwrap();
    assert!(super::copy_aside(&p).is_err());
    assert_eq!(super::set_aside_copies(&p).len(), KEEP_SET_ASIDE + 2);
    std::fs::write(&p, "last").unwrap();
    let aside = super::copy_aside(&p).unwrap();
    let left = super::set_aside_copies(&p);
    assert_eq!(left.len(), KEEP_SET_ASIDE);
    assert_eq!(left.last(), Some(&aside));
    assert!(p.is_file());
}

/// A file kept under a second name stays as it was when it is written anew, in place of
/// the one kept before; on Unix it is the same file, not a copy.
#[test]
fn a_file_is_kept_as_it_was() {
    let dir = crate::testing::TempDir::new("keep-as");
    let (p, kept) = (dir.join("moves"), dir.join("moves.bak"));
    super::keep_as(&p, &kept).unwrap();
    assert!(!kept.exists(), "nothing to keep");
    for (old, new) in [("one", "two"), ("two", "three")] {
        std::fs::write(&p, old).unwrap();
        super::keep_as(&p, &kept).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let id = |p: &Path| std::fs::metadata(p).unwrap().ino();
            assert_eq!(id(&p), id(&kept));
        }
        // (Kept already: nothing changes, and nothing is left over.)
        super::keep_as(&p, &kept).unwrap();
        write_atomic(&p, new.as_bytes()).unwrap();
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), old);
        assert_eq!(std::fs::read_to_string(&p).unwrap(), new);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
        std::fs::remove_file(&p).unwrap();
    }
    // (A folder in its place can't be kept: said, and the one kept before stays.)
    std::fs::create_dir(&p).unwrap();
    assert!(super::keep_as(&p, &kept).is_err());
    assert_eq!(std::fs::read_to_string(&kept).unwrap(), "two");
}

/// A finished part takes the place of the file there; one that can't leaves both.
#[test]
fn a_part_is_put_in_place() {
    let dir = crate::testing::TempDir::new("put-in-place");
    let (part, to) = (dir.join("a.part"), dir.join("a"));
    std::fs::write(&to, "old").unwrap();
    assert!(super::put_in_place(&part, &to).is_err());
    assert_eq!(std::fs::read(&to).unwrap(), b"old");
    std::fs::write(&part, "new").unwrap();
    super::put_in_place(&part, &to).unwrap();
    assert_eq!(std::fs::read(&to).unwrap(), b"new");
    assert!(!part.exists());
    // (A folder is there: a file isn't renamed over it.)
    std::fs::write(&part, "new").unwrap();
    std::fs::create_dir(dir.join("folder")).unwrap();
    assert!(super::put_in_place(&part, &dir.join("folder")).is_err());
    assert!(part.is_file());
}

/// A finished part never takes the place of anything when it isn't to: both stay.
#[test]
fn a_part_put_in_place_as_new_replaces_nothing() {
    let dir = crate::testing::TempDir::new("put-in-place-new");
    let (part, to) = (dir.join("a.part"), dir.join("a"));
    std::fs::write(&part, "new").unwrap();
    std::fs::write(&to, "old").unwrap();
    std::fs::create_dir(dir.join("folder")).unwrap();
    for taken in [to.clone(), dir.join("folder")] {
        let e = super::put_in_place_new(&part, &taken).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::AlreadyExists);
    }
    assert_eq!(std::fs::read(&to).unwrap(), b"old");
    assert_eq!(std::fs::read(&part).unwrap(), b"new");
    std::fs::remove_file(&to).unwrap();
    super::put_in_place_new(&part, &to).unwrap();
    assert_eq!(std::fs::read(&to).unwrap(), b"new");
    assert!(!part.exists());
}

#[test]
fn a_file_saved_while_it_was_read_is_not_set_aside() {
    let dir = crate::testing::TempDir::new("set-aside-race");
    let p = dir.join("mixes.json");
    std::fs::write(&p, b"half a sav").unwrap();
    // Another program saves it whole between the read and the move.
    let e = load_saved(&p, |_| {
        write_atomic(&p, br#"{"saved":"whole"}"#).unwrap();
        None::<()>
    })
    .unwrap_err();
    assert!(e.contains("left in place"), "{e}");
    assert_eq!(std::fs::read(&p).unwrap(), br#"{"saved":"whole"}"#);
    assert!(super::set_aside_copies(&p).is_empty());
}

#[test]
fn a_hand_edited_file_is_never_moved() {
    let dir = crate::testing::TempDir::new("readonly-json");
    let p = dir.join("asio.json");
    assert!(
        load_json_readonly::<serde_json::Value>(&p)
            .unwrap()
            .is_none()
    );
    std::fs::write(&p, b"{\n  \"buffer\": 64,\n  oops\n}").unwrap();
    let e = load_json_readonly::<serde_json::Value>(&p).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::InvalidData);
    let m = e.to_string();
    assert!(m.contains("asio.json") && m.contains("line 3"), "{m}");
    assert!(p.exists(), "left where the person looks for it");
    assert!(super::set_aside_copies(&p).is_empty());
    std::fs::write(&p, br#"{"buffer":64}"#).unwrap();
    let v: serde_json::Value = load_json_readonly(&p).unwrap().unwrap();
    assert_eq!(v["buffer"], 64);
}

#[test]
fn a_json_file_that_cant_be_read_is_set_aside() {
    let dir = crate::testing::TempDir::new("load-json");
    let p = dir.join("simple.json");
    assert!(load_json::<serde_json::Value>(&p).unwrap().is_none());
    std::fs::write(&p, br#"{"on":true}"#).unwrap();
    let v: serde_json::Value = load_json(&p).unwrap().unwrap();
    assert_eq!(v["on"], true);
    std::fs::write(&p, b"{\"on\":tr").unwrap();
    let e = load_json::<serde_json::Value>(&p).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::InvalidData);
    assert!(e.to_string().contains("set aside"), "{e}");
    assert!(!p.exists());
    // The wrong shape is damaged too (another build's file), not "none".
    std::fs::write(&p, b"[1,2]").unwrap();
    assert!(load_json::<std::collections::BTreeMap<String, u8>>(&p).is_err());
    assert!(!p.exists());
}

#[test]
fn a_file_is_replaced_whole_and_a_private_one_kept_to_its_user() {
    let dir = crate::testing::TempDir::new("fsutil");
    let p = dir.join("sub").join("state.json");
    write_atomic(&p, b"one").unwrap();
    write_atomic(&p, b"two").unwrap();
    assert_eq!(std::fs::read(&p).unwrap(), b"two");
    let leftovers = std::fs::read_dir(p.parent().unwrap()).unwrap().count();
    assert_eq!(leftovers, 1, "no temporary file left");
    let k = dir.join("key");
    write_private(&k, b"secret").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&k).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

#[test]
fn temporary_names_differ_and_a_link_is_never_written_through() {
    let dir = crate::testing::TempDir::new("fsutil-temp");
    let p = dir.join("key");
    let (a, b) = (super::temp_name(&p), super::temp_name(&p));
    assert_ne!(a, b);
    assert_eq!(a.parent(), p.parent());
    // A file (or link) already at a temporary name is never opened: made new only.
    #[cfg(unix)]
    {
        let target = dir.join("elsewhere");
        std::fs::write(&target, b"keep").unwrap();
        let planted = super::temp_name(&p);
        std::os::unix::fs::symlink(&target, &planted).unwrap();
        let e = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&planted)
            .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
        write_private(&p, b"secret").unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"keep");
        assert_eq!(std::fs::read(&p).unwrap(), b"secret");
    }
}

#[test]
fn settings_are_copied_once_a_day_and_old_days_go() {
    let d = crate::testing::TempDir::new("daily-copy");
    std::fs::create_dir_all(d.join(super::SETTINGS_BACKUPS).join("2020-01-01")).unwrap();
    std::fs::create_dir_all(d.join(super::SETTINGS_BACKUPS).join("2020-01-02")).unwrap();
    std::fs::write(d.join("desk.json"), b"{}").unwrap();
    std::fs::write(d.join("audit.jsonl"), b"x").unwrap();
    let made = super::daily_settings_copy(&d, 2).unwrap().unwrap();
    assert!(made.join("desk.json").exists());
    assert!(!made.join("audit.jsonl").exists());
    assert!(
        super::daily_settings_copy(&d, 2).unwrap().is_none(),
        "once a day"
    );
    let days: Vec<_> = std::fs::read_dir(d.join(super::SETTINGS_BACKUPS))
        .unwrap()
        .flatten()
        .collect();
    assert_eq!(days.len(), 2, "the oldest day gone");
    assert!(!d.join(super::SETTINGS_BACKUPS).join("2020-01-01").exists());
    assert_eq!(super::utc_date(0), "1970-01-01");
    assert_eq!(super::utc_date(1_795_000_000), "2026-11-18");
}

/// A program that has saved nothing yet has no folder: nothing to copy, no error, and the
/// folder isn't made for it. Copied once there is something.
#[test]
fn a_folder_not_made_yet_has_no_settings_to_copy() {
    let t = crate::testing::TempDir::new("daily-copy-none");
    let d = t.join("state");
    assert!(super::daily_settings_copy(&d, 14).unwrap().is_none());
    assert!(!d.exists());
    std::fs::create_dir(&d).unwrap();
    std::fs::write(d.join("desk.json"), b"{}").unwrap();
    let made = super::daily_settings_copy(&d, 14).unwrap().unwrap();
    assert!(made.join("desk.json").exists());
}

/// A desk's snapshots pass 4 MB, and are in the copy.
#[test]
fn large_settings_are_in_the_daily_copy() {
    let d = crate::testing::TempDir::new("daily-copy-large");
    let snapshots = vec![b' '; 5 << 20];
    std::fs::write(d.join("snapshots.json"), &snapshots).unwrap();
    let made = super::daily_settings_copy(&d, 14).unwrap().unwrap();
    assert_eq!(
        std::fs::metadata(made.join("snapshots.json"))
            .unwrap()
            .len(),
        snapshots.len() as u64
    );
}

/// A file over the limit is left out and told, the others copied; also when it is the
/// only one, and there is nothing to copy.
#[test]
fn a_file_left_out_of_the_daily_copy_is_told() {
    let d = crate::testing::TempDir::new("daily-copy-over");
    std::fs::write(d.join("big.json"), [b' '; 11]).unwrap();
    let mut out = Vec::new();
    assert!(
        super::settings_copy(&d, 14, 10, &mut out)
            .unwrap()
            .is_none()
    );
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].0, d.join("big.json"));
    assert!(out[0].1.contains("10 bytes"), "{}", out[0].1);
    std::fs::write(d.join("desk.json"), [b' '; 10]).unwrap();
    out.clear();
    let made = super::settings_copy(&d, 14, 10, &mut out).unwrap().unwrap();
    assert!(made.join("desk.json").exists() && !made.join("big.json").exists());
    assert_eq!(out.len(), 1);
}

#[test]
fn a_failed_days_working_folder_goes_with_the_next_copy() {
    let d = crate::testing::TempDir::new("daily-copy-part");
    let stale = d.join(super::SETTINGS_BACKUPS).join(".2020-01-03.part");
    std::fs::create_dir_all(&stale).unwrap();
    std::fs::write(stale.join("keys.json"), b"secret").unwrap();
    std::fs::write(d.join("desk.json"), b"{}").unwrap();
    let made = super::daily_settings_copy(&d, 14).unwrap().unwrap();
    assert!(made.join("desk.json").exists());
    assert!(
        !stale.exists(),
        "an earlier day's half copy is not kept for ever"
    );
}

#[cfg(unix)]
#[test]
fn a_private_folder_is_this_users_alone() {
    use std::os::unix::fs::PermissionsExt;
    let t = crate::testing::TempDir::new("private-dir");
    let d = t.join("a/b");
    private_dir(&d).unwrap();
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&d), 0o700);
    // Made earlier with a wider mode: narrowed.
    std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o755)).unwrap();
    private_dir(&d).unwrap();
    assert_eq!(mode(&d), 0o700);
    // A link (systemd's StateDirectory under DynamicUser, a folder on another disk):
    // followed, and its target, ours, narrowed; the link itself left a link.
    let target = t.join("target");
    std::fs::create_dir(&target).unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).unwrap();
    let link = t.join("link");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    assert!(private_dir(&link).unwrap());
    assert_eq!(mode(&target), 0o700);
    assert!(
        std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    // A link to nothing: an error, nothing made.
    let dangling = t.join("dangling");
    std::os::unix::fs::symlink(t.join("missing"), &dangling).unwrap();
    assert!(private_dir(&dangling).is_err());
    assert!(!t.join("missing").exists());
    // Another account's folder: left as it is, and said so (only as a user who doesn't
    // own `/`; as root it would be narrowed, so not tried).
    use std::os::unix::fs::MetadataExt;
    let root = Path::new("/");
    let before = std::fs::metadata(root).unwrap();
    // SAFETY: geteuid has no preconditions and can't fail.
    let me = unsafe { libc::geteuid() };
    if me != 0 && before.uid() != me {
        assert!(!private_dir(root).unwrap());
        assert_eq!(std::fs::metadata(root).unwrap().mode(), before.mode());
    }
}

/// Copied only onto another disk: a rename refused on one disk is no reason to copy.
#[test]
fn only_what_goes_to_another_disk_is_copied() {
    use std::io::{Error, ErrorKind};
    let d = crate::testing::TempDir::new("fsutil-other-disk");
    let from = d.join("a");
    std::fs::write(&from, b"x").unwrap();
    // (A folder still to be made: the disk of the one it will be in.)
    let to = d.join("not yet").join("a");
    assert!(!other_disk(&from, &to));
    assert!(!other_disk(&d.join("none"), &to));
    let refused = Error::from(ErrorKind::PermissionDenied);
    assert!(!copied_instead(&refused, &from, &to));
    let across = Error::from(ErrorKind::CrossesDevices);
    assert!(copied_instead(&across, &from, &to));
}

#[test]
fn stale_temporary_files_are_cleared_and_nothing_else() {
    use std::time::{Duration, SystemTime};
    let d = crate::testing::TempDir::new("fsutil-stale-temps");
    std::fs::create_dir_all(d.join("sub")).unwrap();
    let made = |p: &Path, age: Duration| {
        let f = std::fs::File::create(p).unwrap();
        f.set_modified(SystemTime::now() - age).unwrap();
    };
    let hour = Duration::from_secs(3600);
    // The name a write really makes is one these match.
    let real = temp_name(&d.join("settings.json"));
    let real_name = real.file_name().unwrap().to_str().unwrap();
    assert!(is_temp_name(real_name), "{real_name}");
    let old = d.join("sub/node.xml.4242.7.0123456789abcdef.tmp");
    let fresh = d.join("settings.json.4242.8.fedcba9876543210.tmp");
    let not_ours = [
        d.join("notes.tmp"),
        d.join("a.4242.7.0123456789ABCDEF.tmp"),
        d.join(".4242.7.0123456789abcdef.tmp"),
        d.join("a.x.7.0123456789abcdef.tmp"),
        d.join("a.4242.7.0123456789abcdef.tmp.keep"),
    ];
    made(&old, hour * 2);
    made(&real, hour * 2);
    made(&fresh, Duration::from_secs(60));
    for p in &not_ours {
        made(p, hour * 2);
    }
    #[cfg(unix)]
    {
        // A link with a matching name, to an old file outside: neither removed.
        let outside = crate::testing::TempDir::new("fsutil-stale-temps-out");
        std::fs::create_dir_all(&outside).unwrap();
        let target = outside.join("x.1.1.0123456789abcdef.tmp");
        made(&target, hour * 2);
        std::os::unix::fs::symlink(&target, d.join("y.1.1.0123456789abcdef.tmp")).unwrap();
        std::os::unix::fs::symlink(&*outside, d.join("linked")).unwrap();
        assert_eq!(remove_stale_temps(&d, hour), 2);
        assert!(target.exists(), "a link is never followed");
        assert!(std::fs::symlink_metadata(d.join("y.1.1.0123456789abcdef.tmp")).is_ok());
    }
    #[cfg(not(unix))]
    assert_eq!(remove_stale_temps(&d, hour), 2);
    assert!(!old.exists(), "an old leftover goes");
    assert!(!real.exists());
    assert!(fresh.exists(), "a fresh one (a write going on) stays");
    for p in &not_ours {
        assert!(p.exists(), "{} isn't one of ours", p.display());
    }
}

/// What a program keeps of a file it couldn't read: said once, every change refused as
/// `busy` with nothing written, and what the file holds taken up once it can be read.
#[test]
fn a_file_kept_in_memory_is_taken_up_once_it_can_be_read() {
    use super::{Unread, read_or_busy};
    use crate::code::Code;
    let dir = crate::testing::TempDir::new("read-or-busy");
    let p = dir.join("list.json");
    let said = std::cell::Cell::new(0);
    let read = || {
        read_or_busy(
            &p,
            |_| said.set(said.get() + 1),
            |b| serde_json::from_slice::<Vec<u32>>(b).ok(),
        )
    };
    std::fs::create_dir(&p).unwrap();
    let (list, mut unread) = Unread::start(read());
    assert!(list.is_empty() && unread.is());
    assert_eq!(unread.again(read).unwrap_err().code, Code::Busy);
    assert_eq!(said.get(), 1, "said once");
    std::fs::remove_dir(&p).unwrap();
    std::fs::write(&p, b"[1,2]").unwrap();
    assert_eq!(unread.look(read), None, "tried a moment ago");
    unread.look_now();
    assert_eq!(unread.look(read), Some(vec![1, 2]));
    assert!(!unread.is());
    assert_eq!(unread.again(read), Ok(None), "read before");
    // A damaged one is set aside and said: there is none then.
    std::fs::write(&p, b"[1,").unwrap();
    let (list, unread) = Unread::start(read());
    assert!(list.is_empty() && !unread.is());
    assert_eq!((said.get(), p.exists()), (2, false));
}

/// The links in a folder go, at any depth, and what they lead to stays as it is; every
/// folder of the tree is handled before it is looked into, and none outside it.
#[cfg(unix)]
#[test]
fn links_are_removed_and_not_followed() {
    use std::os::unix::fs::symlink;
    let d = crate::testing::TempDir::new("fsutil-links");
    let (dir, outside) = (d.join("dir"), d.join("outside"));
    std::fs::create_dir_all(dir.join("a/b")).unwrap();
    std::fs::create_dir_all(outside.join("deep")).unwrap();
    std::fs::write(outside.join("file"), b"x").unwrap();
    std::fs::write(dir.join("a/kept"), b"x").unwrap();
    symlink(&outside, dir.join("top")).unwrap();
    symlink(&outside, dir.join("a/b/below")).unwrap();
    symlink(outside.join("file"), dir.join("a/file")).unwrap();
    symlink(d.join("nowhere"), dir.join("a/broken")).unwrap();
    let seen = std::sync::Mutex::new(Vec::new());
    super::remove_links(&dir, &|p| seen.lock().unwrap().push(p.to_owned())).unwrap();
    let mut seen = seen.into_inner().unwrap();
    seen.sort();
    assert_eq!(seen, [dir.clone(), dir.join("a"), dir.join("a/b")]);
    for gone in ["top", "a/b/below", "a/file", "a/broken"] {
        assert!(dir.join(gone).symlink_metadata().is_err(), "{gone}");
    }
    assert!(dir.join("a/kept").is_file());
    assert!(outside.join("file").is_file() && outside.join("deep").is_dir());
}

/// A share is known by its computer and its name, however the path is written: only the
/// share a root is on is opened, no other computer.
#[test]
fn only_a_roots_own_share_is_opened() {
    let share = |s: &str| share_of(Path::new(s));
    let nas = Some(("nas".to_owned(), "media".to_owned()));
    for same in [
        r"\\nas\media",
        r"\\NAS\Media\sub\a.mp4",
        "//nas/media/a.mp4",
        r"\\?\UNC\nas\media\a.mp4",
    ] {
        assert_eq!(share(same), nas, "{same}");
    }
    for none in [
        r"C:\media",
        r"\\.\pipe\x",
        r"\\?\C:\media",
        r"\\nas",
        r"\\nas\",
        "media/a.mp4",
    ] {
        assert_eq!(share(none), None, "{none}");
    }
    let roots = [PathBuf::from(r"D:\media"), PathBuf::from(r"\\nas\media")];
    let on = |p: &str| on_a_share_of(&roots, Path::new(p));
    assert!(on(r"\\nas\media\sub\a.mp4"));
    assert!(!on(r"\\elsewhere\media\a.mp4"));
    assert!(!on(r"\\nas\other\a.mp4"));
    assert!(!on(r"\\.\pipe\x"));
}

/// A private file of ours that others may read is made private again and read; another
/// account's is read as it is.
#[cfg(unix)]
#[test]
fn a_private_file_others_may_read_is_made_private() {
    use std::os::unix::fs::PermissionsExt;
    let d = crate::testing::TempDir::new("fsutil-read-private");
    let key = d.join("a.key");
    write_private(&key, b"secret").unwrap();
    assert_eq!(read_private(&key).unwrap(), b"secret");
    for mode in [0o644, 0o640, 0o602] {
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(mode)).unwrap();
        assert_eq!(read_private(&key).unwrap(), b"secret", "{mode:o}");
        let now = std::fs::metadata(&key).unwrap().permissions().mode();
        assert_eq!(now & 0o777, 0o600, "{mode:o}");
    }
    // One that something else opens; a folder is left alone.
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o644)).unwrap();
    make_private(&key).unwrap();
    assert_eq!(mode(&key), 0o600);
    let was = mode(d.path());
    make_private(d.path()).unwrap();
    assert_eq!(mode(d.path()), was);
    // SAFETY: geteuid has no preconditions and can't fail.
    if unsafe { libc::geteuid() } != 0 {
        let theirs = Path::new("/etc/passwd");
        let mode = || std::fs::metadata(theirs).unwrap().permissions().mode();
        let was = mode();
        assert_eq!(
            read_private(theirs).unwrap(),
            std::fs::read(theirs).unwrap()
        );
        assert_eq!(mode(), was);
    }
    let e = read_private(&d.join("none")).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::NotFound);
    // What is said of one used though others can read it.
    let line = not_private(Path::new("/keys/site.key"), 0, 1000, 0o640);
    for part in ["/keys/site.key", "user 0", "640", "chown 1000", "chmod 600"] {
        assert!(line.contains(part), "{part}: {line}");
    }
}

/// A file read into memory: whole up to its limit, refused one byte past it (never the
/// first part as the whole).
#[test]
fn a_file_larger_than_its_limit_is_refused_not_cut() {
    let dir = crate::testing::TempDir::new("read-capped");
    let p = dir.join("file");
    std::fs::write(&p, b"12345").unwrap();
    assert_eq!(super::read_capped(&p, 5).unwrap(), b"12345");
    assert_eq!(super::read_capped(&p, 100).unwrap(), b"12345");
    let e = super::read_capped(&p, 4).unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput);
    assert_eq!(e.to_string(), "larger than 4 bytes");
    std::fs::write(&p, b"").unwrap();
    assert!(super::read_capped(&p, 0).unwrap().is_empty());
    let e = super::read_capped(&dir.join("none"), 5).unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::NotFound);
    let e = super::read_capped(dir.path(), 5).unwrap_err();
    assert_eq!(e.to_string(), "not a file");
}

/// A pipe with a file's name is refused at once, not waited on.
#[cfg(unix)]
#[test]
fn a_pipe_is_not_read_as_a_file() {
    use std::os::unix::ffi::OsStrExt as _;
    let dir = crate::testing::TempDir::new("read-capped-pipe");
    let p = dir.join("pipe");
    let name = std::ffi::CString::new(p.as_os_str().as_bytes()).unwrap();
    // SAFETY: a path ending in a zero byte, alive through the call.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    let (tx, rx) = std::sync::mpsc::channel();
    // (On a thread of its own: opening it would wait for a writer for ever.)
    std::thread::spawn(move || {
        let _ = tx.send(super::read_capped(&p, 5).map_err(|e| e.to_string()));
    });
    let r = rx.recv_timeout(std::time::Duration::from_secs(10));
    assert_eq!(r.expect("an answer"), Err("not a file".to_owned()));
}
