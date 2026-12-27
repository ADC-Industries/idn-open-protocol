//! Files put, moved and removed in the remote, whole or cut short.

use super::*;

/// A folder's removal under way ends when told to, rclone's job with it; one told before it
/// began asks nothing of rclone, and one never told removes the folder.
#[test]
fn a_folders_removal_ends_when_told() {
    let d = TempDir::new("place-rclone-remove-stop");
    let root = d.join("remote");
    a_copy(&root);
    let removed = "IDN/media/box/removed";
    let r = Stand {
        hang: true,
        ..Default::default()
    };
    let p = RclonePlace::new(&r, &remote(&root), &d.join("tmp"), &NEVER);
    let e = p.remove_all_unless(removed, &|| true).unwrap_err();
    assert_eq!(crate::place::trouble(&e), Trouble::Stopped);
    assert!(r.methods().is_empty());
    // (Asked before the job, then at each look at it.)
    let asked = std::cell::Cell::new(0);
    let e = p
        .remove_all_unless(removed, &|| asked.replace(asked.get() + 1) >= 2)
        .unwrap_err();
    assert_eq!(crate::place::trouble(&e), Trouble::Stopped);
    let calls = r.calls();
    assert_eq!(calls[0].0, "operations/purge");
    let (last, with) = calls.last().unwrap();
    assert_eq!((last.as_str(), &with["jobid"]), ("job/stop", &json!(1)));
    let r = Stand::default();
    let p = RclonePlace::new(&r, &remote(&root), &d.join("tmp"), &NEVER);
    p.remove_all_unless(removed, &|| false).unwrap();
    assert!(!root.join(removed).exists());
    assert!(root.join("IDN/media/box/current/intro.mp4").exists());
}

#[test]
fn files_are_put_moved_and_removed_one_at_a_time() {
    let d = TempDir::new("place-rclone-write");
    let root = d.join("remote");
    a_copy(&root);
    let r = Stand::default();
    let stop = AtomicBool::new(false);
    let p = RclonePlace::new(&r, &remote(&root), &d.join("tmp"), &stop);
    let from = root.join("IDN/media/box/current/intro.mp4");
    let body = |path: &str| std::fs::read(root.join(path)).ok();
    // Never the top, nor what isn't a path.
    for bad in ["", "/", "IDN/../.."] {
        assert!(p.remove(bad).is_err() && p.rename("IDN", bad).is_err());
        let e = p.remove_all(bad).unwrap_err();
        assert_eq!(crate::place::trouble(&e), Trouble::BadPath, "{bad:?}");
    }
    assert!(r.methods().is_empty());
    assert!(from.exists());
    // A folder whole; one already gone is no error.
    p.remove_all("IDN/media/box/removed").unwrap();
    p.remove_all("IDN/media/box/removed").unwrap();
    assert_eq!(p.folders("IDN/media/box").unwrap(), ["current"]);
    assert!(from.exists());
    // A file sent under a name of its own, then given its own; its time with it. One
    // whose name rclone would take for another goes by way of the temporary folder.
    put(&d, "src/new.txt", b"new", JAN2);
    put(&d, "src/f\u{ff0f}r.txt", b"far", JAN2);
    let mut told = (0, 0);
    for (name, text) in [("new.txt", &b"new"[..]), ("f\u{ff0f}r.txt", b"far")] {
        let to = format!("x/{name}");
        let here = d.join("src").join(name);
        p.put(&to, &here, PutAs::default(), &mut |n, of| {
            told = (n, of);
            true
        })
        .unwrap();
        assert_eq!((body(&to).as_deref(), told), (Some(text), (3, 3)));
    }
    assert!(
        all_files(&p, "x")
            .unwrap()
            .iter()
            .all(|e| e.modified == JAN2)
    );
    assert_eq!(std::fs::read_dir(d.join("tmp")).unwrap().count(), 0);
    let calls = r.calls();
    let sent: Vec<&Value> = calls
        .iter()
        .filter(|(m, _)| m == "operations/copyfile")
        .map(|(_, p)| &p["dstRemote"])
        .collect();
    assert!(sent.iter().all(|n| n.as_str().unwrap().ends_with(PARTIAL)));
    // One in the place of another, which is kept.
    put(&d, "src/new.txt", b"newer", JAN2 + 9);
    let here = d.join("src/new.txt");
    let with = PutAs::default();
    p.replace("x/new.txt", "old/1/new.txt", &here, with, &mut |_, _| true)
        .unwrap();
    assert_eq!(body("x/new.txt").as_deref(), Some(&b"newer"[..]));
    assert_eq!(body("old/1/new.txt").as_deref(), Some(&b"new"[..]));
    // Moved and removed; one already gone is no error to remove. The folder left empty
    // goes when asked for.
    p.rename("old/1/new.txt", "y/new.txt").unwrap();
    p.remove("y/new.txt").unwrap();
    p.remove("y/new.txt").unwrap();
    let e = p.rename("y/new.txt", "y/b").unwrap_err();
    assert_eq!(crate::place::trouble(&e), Trouble::NotThere);
    p.tidy("old", &mut || false).unwrap();
    assert!(root.join("old").is_dir() && !root.join("old/1").exists());
    assert_eq!(all_files(&p, "x").unwrap().len(), 2);
    // A file here that is gone.
    let e = p.put("x/z", &d.join("src/none"), with, &mut |_, _| true);
    assert_eq!(e.unwrap_err().kind(), io::ErrorKind::NotFound);
}

/// What another machine left half sent goes once old enough, by the time the remote
/// gives, but for a whole file whose place is empty.
#[test]
fn files_left_half_sent_go_once_old_enough() {
    let d = TempDir::new("place-rclone-unfinished");
    let root = d.join("remote");
    let old = ["in/a/x.0123abcd.partial", "in/a/y.0123abcd.new.partial"];
    let kept = [
        "in/a/y",
        "in/a/own.partial",
        "in/a/gone.0123abcd.new.partial",
        "out/x.0123abcd.partial",
    ];
    for path in old.iter().chain(&kept) {
        put(&root, path, b"ha", JAN2);
    }
    let young = "in/a/z.0123abcd.partial";
    put(&root, young, b"ha", JAN2 + 100);
    let r = Stand::default();
    let stop = AtomicBool::new(false);
    let p = RclonePlace::new(&r, &remote(&root), &d.join("tmp"), &stop);
    let clear = |before, end: bool| p.clear_unfinished("in", before, &|| end);
    assert_eq!(clear(JAN2, false).unwrap(), 0);
    let e = clear(JAN2 + 50, true).unwrap_err();
    assert_eq!(crate::place::trouble(&e), Trouble::Stopped);
    assert!(old.iter().all(|f| root.join(f).exists()));
    assert_eq!(clear(JAN2 + 50, false).unwrap(), 2);
    assert!(old.iter().all(|f| !root.join(f).exists()));
    assert!(kept.iter().all(|f| root.join(f).exists()));
    assert!(root.join(young).exists());
    // One that got its name while it was watched is no trouble.
    let left = "in/a/late.0123abcd.partial";
    put(&root, left, b"ha", JAN2);
    std::thread::scope(|t| {
        t.spawn(|| {
            std::thread::sleep(Duration::from_millis(80));
            std::fs::rename(root.join(left), root.join("in/a/late")).unwrap();
        });
        assert_eq!(clear(JAN2 + 50, false).unwrap(), 0);
    });
    assert!(root.join("in/a/late").exists());
}

/// A remote that neither moves nor copies a file by itself: one cut short under its real
/// name is removed again, by an error, a stop and a move alike.
#[test]
fn no_short_file_stays_under_a_real_name() {
    let d = TempDir::new("place-rclone-short");
    let root = d.join("remote");
    put(&root, "had", b"had it", JAN2);
    put(&d, "src/a", b"all of it", JAN2);
    let from = d.join("src/a");
    let no_moves = || Some(json!({"Precision": 1, "Features": {"Move": false, "Copy": false}}));
    let stop = AtomicBool::new(false);
    let with = PutAs::default();
    let body = |path: &str| std::fs::read(root.join(path)).ok();
    // The connection lost part-way, by a send or a move.
    let at = root.clone();
    let r = Stand {
        info: no_moves(),
        fails: Some(Box::new(move |method: &str, p: &Value| {
            if !matches!(method, "operations/copyfile" | "operations/movefile") {
                return None;
            }
            let to = at.join(p["dstRemote"].as_str().unwrap());
            if !to.exists() {
                std::fs::write(to, b"all").unwrap();
            }
            Some("connection lost".into())
        })),
        ..Default::default()
    };
    let p = RclonePlace::new(&r, &remote(&root), &d.join("tmp"), &stop);
    let e = p.put("a", &from, with, &mut |_, _| true).unwrap_err();
    assert!(e.to_string().contains("connection lost"), "{e}");
    assert_eq!(body("a"), None);
    assert!(p.rename("had", "moved").is_err());
    assert_eq!(body("moved"), None);
    assert_eq!(body("had").as_deref(), Some(&b"had it"[..]));
    // One that was there before is never removed for it.
    put(&root, "other", b"other", JAN2);
    assert!(p.rename("had", "other").is_err());
    assert_eq!(body("other").as_deref(), Some(&b"other"[..]));
    // Stopped: removed all the same.
    let r = Stand {
        info: no_moves(),
        ..Default::default()
    };
    let p = RclonePlace::new(&r, &remote(&root), &d.join("tmp"), &stop);
    let e = p.put("a", &from, with, &mut |_, _| {
        stop.store(true, Ordering::Relaxed);
        false
    });
    assert_eq!(crate::place::trouble(&e.unwrap_err()), Trouble::Stopped);
    assert!(r.methods().iter().any(|m| m == "operations/deletefile"));
    assert_eq!(body("a"), None);
}
