use super::*;
use crate::ytdlp::YtDlp;
use std::time::Instant;

/// A request's last states are known. (A probe's growing waits are the library's own,
/// `idn_library::proxy::make::ProbeWaits`.)
#[test]
fn finished_requests() {
    for st in ["done", "failed", "cancelled"] {
        assert!(finished(&json!({"state": st})));
    }
    for st in ["queued", "downloading", "finishing"] {
        assert!(!finished(&json!({"state": st})));
    }
    assert!(!finished(&Value::Null));
}

/// Titles and tags that can't be read (a folder where their file is) are not taken as none
/// and saved over: the change is refused, and works again once they can be read.
#[test]
fn metadata_that_cant_be_read_is_not_saved_over() {
    let dir = idn_common::testing::TempDir::new("data-lib-unread");
    let dl = Arc::new(Downloads::new(
        Arc::new(YtDlp::new(dir.join(".tools"), None)),
        dir.to_path_buf(),
    ));
    let l = Library::new(dir.to_path_buf(), dl, None);
    let set = |id: &str| {
        let id = id.to_owned();
        l.edit(move |m| {
            m.insert(id, json!({"title": "T"}));
        })
    };
    set("one").unwrap();
    let (file, away) = (l.meta_path(), dir.join("away"));
    std::fs::rename(&file, &away).unwrap();
    std::fs::create_dir(&file).unwrap();
    assert!(set("two").is_err());
    assert!(file.is_dir());
    std::fs::remove_dir(&file).unwrap();
    std::fs::rename(&away, &file).unwrap();
    set("two").unwrap();
    let saved: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    assert!(saved["items"]["one"].is_object() && saved["items"]["two"].is_object());
}

/// The catalog lists what is here; what a restore still brings is counted beside it.
#[test]
fn a_restore_s_items_to_come_are_counted_in_the_catalog() {
    let dir = idn_common::testing::TempDir::new("data-lib-coming");
    let dl = Arc::new(Downloads::new(
        Arc::new(YtDlp::new(dir.join(".tools"), None)),
        dir.to_path_buf(),
    ));
    let s = lib::server::LibraryServer::open(&dir, "Library").unwrap();
    let keeper: Keeper = {
        let s = s.clone();
        Arc::new(move |v: &Value| s.local(v))
    };
    let l = Library::new(dir.to_path_buf(), dl, Some(keeper));
    assert!(l.catalog().unwrap().get("coming").is_none());
    let copy = json!({"items": [{"id": "1111111111111111", "path": "a.wav", "size": 5,
        "mtime": 700_000, "title": "A", "tags": [], "kind": "sound"}]});
    s.expect_back(&copy, &[("a.wav".to_owned(), "a.wav".to_owned())])
        .unwrap();
    s.coming_begin(&[("a.wav".to_owned(), 5)]).unwrap();
    let c = l.catalog().unwrap();
    assert_eq!(c["items"], json!([]));
    assert_eq!(
        c["coming"],
        json!({"of": 1, "here": 0, "coming": 1, "owed_bytes": 5})
    );
    s.coming_end();
    assert!(l.catalog().unwrap().get("coming").is_none());
}

/// Through the index's keeper (a library server here, as the Node runs one): an
/// upload in pieces becomes an item with a lasting id; a title and tags; a move keeps
/// the id; a delete of an item in use refused unless its name is typed back, then into
/// the trash. Without a keeper: refused.
#[test]
fn titles_tags_folders_moves_uploads_and_deletes() {
    let dir = idn_common::testing::TempDir::new("data-lib");
    let dl = Arc::new(Downloads::new(
        Arc::new(YtDlp::new(dir.join(".tools"), None)),
        dir.to_path_buf(),
    ));
    let s = lib::server::LibraryServer::open(&dir, "Library").unwrap();
    let keeper: Keeper = {
        let s = s.clone();
        Arc::new(move |v: &Value| s.local(v))
    };
    let l = Library::new(dir.to_path_buf(), dl.clone(), Some(keeper));
    // An upload in two pieces.
    assert_eq!(
        l.upload("Sunday", "Welcome.mp4", 0, b"abc", false).unwrap(),
        None
    );
    assert!(l.upload("Sunday", "Welcome.mp4", 7, b"x", false).is_err());
    let id = l
        .upload("Sunday", "Welcome.mp4", 3, b"def", true)
        .unwrap()
        .unwrap();
    assert_eq!(id.len(), 16);
    assert_eq!(
        std::fs::read(dir.join("Sunday/Welcome.mp4")).unwrap(),
        b"abcdef"
    );
    assert!(
        !dir.join(META_DIR)
            .join(UPLOADS_DIR)
            .read_dir()
            .unwrap()
            .any(|_| true)
    );
    assert!(l.upload("", "notes.txt", 0, b"x", true).is_err());
    assert!(l.upload("../x", "a.mp4", 0, b"x", true).is_err());
    // A title and tags, in the catalog.
    l.set_item(&id, "Welcome!", &["intro".into(), " ".into()])
        .unwrap();
    let item = |c: &Value| {
        c["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["id"] == id.as_str())
            .cloned()
            .unwrap_or_default()
    };
    let w = item(&l.catalog().unwrap());
    assert_eq!(
        (w["title"].as_str(), w["tags"].clone()),
        (Some("Welcome!"), json!(["intro"]))
    );
    // Moved: the id, title and tags stay.
    l.new_folder("Archive").unwrap();
    let v = l.move_item(&id, "Archive", None).unwrap();
    assert_eq!(
        (v["id"].as_str(), v["path"].as_str()),
        (Some(id.as_str()), Some("Archive/Welcome.mp4"))
    );
    assert_eq!(item(&l.catalog().unwrap())["title"], "Welcome!");
    assert!(l.remove_folder("Archive").is_err(), "not empty");
    // Held in use: not deleted (nor moved) without its name typed back.
    s.marks("show", "set", std::slice::from_ref(&id)).unwrap();
    assert!(
        l.delete(&id, "bob", None, None)
            .unwrap_err()
            .contains("show")
    );
    assert!(l.move_item(&id, "", None).is_err());
    let v = l
        .delete(&id, "bob", Some("Welcome.mp4"), Some("replaced"))
        .unwrap();
    assert_eq!(v["overridden"], json!(["show"]));
    assert!(!dir.join("Archive/Welcome.mp4").exists());
    assert_eq!(s.trash()["items"][0]["id"], id.as_str());
    l.remove_folder("Archive").unwrap();
    assert!(item(&l.catalog().unwrap()).is_null());
    // Without a Node: nothing changed.
    let none = Library::new(dir.to_path_buf(), dl, None);
    assert!(none.set_item(&id, "x", &[]).is_err());
    assert!(none.upload("", "a.mp4", 0, b"x", true).is_err());
}

/// A request read while the Node was still writing it (empty, or cut short) is read
/// again next time, not failed for good; one that stays unreadable fails, said so.
#[test]
fn a_half_written_request_is_read_again() {
    let dir = idn_common::testing::TempDir::new("data-req-half");
    std::fs::create_dir_all(dir.join(".library/requests")).unwrap();
    let dl = Arc::new(Downloads::new(
        Arc::new(YtDlp::new(dir.join(".tools"), None)),
        dir.to_path_buf(),
    ));
    let l = Library::new(dir.to_path_buf(), dl, None);
    let req = dir.join(".library/requests/7.json");
    let state = dir.join(".library/requests/7.state");
    for half in ["", "{\"url\": \"https://exa"] {
        std::fs::write(&req, half).unwrap();
        l.requests();
        assert!(!state.exists(), "{half:?}");
    }
    // Still unreadable long after its last write: failed.
    std::fs::File::options()
        .write(true)
        .open(&req)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - Duration::from_secs(60))
        .unwrap();
    l.requests();
    let v: Value = serde_json::from_slice(&std::fs::read(&state).unwrap()).unwrap();
    assert_eq!(v["state"], "failed");
    assert_eq!(v["error"], "the request can't be read");
}

/// A request whose download is no longer listed (forgotten before its end was seen)
/// ends as failed, not queued for ever.
#[test]
fn a_request_whose_download_went_from_the_list_ends() {
    let dir = idn_common::testing::TempDir::new("data-req-gone");
    std::fs::create_dir_all(dir.join(".library/requests")).unwrap();
    let dl = Arc::new(Downloads::new(
        Arc::new(YtDlp::new(dir.join(".tools"), None)),
        dir.to_path_buf(),
    ));
    let l = Library::new(dir.to_path_buf(), dl, None);
    std::fs::write(
        dir.join(".library/requests/7.json"),
        json!({"url": "https://example.com/v"}).to_string(),
    )
    .unwrap();
    l.jobs.lock_ok().insert("7".into(), 999);
    l.requests();
    let state = dir.join(".library/requests/7.state");
    let v: Value = serde_json::from_slice(&std::fs::read(&state).unwrap()).unwrap();
    assert_eq!(v["state"], "failed", "{v}");
    assert!(l.jobs.lock_ok().is_empty());
}

/// The requests are answered while a refresh is slow (they waited
/// behind it on the same thread).
#[test]
fn requests_dont_wait_behind_a_slow_refresh() {
    let dir = idn_common::testing::TempDir::new("data-req-slow");
    std::fs::create_dir_all(dir.join(".library/requests")).unwrap();
    let dl = Arc::new(Downloads::new(
        Arc::new(YtDlp::new(dir.join(".tools"), None)),
        dir.to_path_buf(),
    ));
    // A refresh held up for 8 s (its first step, the keeper's rescan).
    let keeper: Keeper = Arc::new(|v: &Value| -> Result<Value, String> {
        if v["op"] == "rescan" {
            std::thread::sleep(Duration::from_secs(8));
        }
        Err("no index here".into())
    });
    let l = Library::new(dir.to_path_buf(), dl, Some(keeper));
    l.start();
    std::thread::sleep(Duration::from_millis(300));
    // An unreadable request long since written: failed at the next look.
    let req = dir.join(".library/requests/7.json");
    std::fs::write(&req, "").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&req)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - Duration::from_secs(60))
        .unwrap();
    let state = dir.join(".library/requests/7.state");
    let t0 = Instant::now();
    while !state.exists() {
        assert!(
            t0.elapsed() < Duration::from_secs(4),
            "waited behind the refresh"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Partial uploads not written to for a day are removed (others kept); an upload's
/// piece that would leave the disk under the library's free floor is refused.
#[test]
fn abandoned_uploads_go_and_uploads_keep_room() {
    let dir = idn_common::testing::TempDir::new("data-up-sweep");
    let ups = dir.join(META_DIR).join(UPLOADS_DIR);
    let (old, new) = (ups.join("aaaa"), ups.join("bbbb"));
    for d in [&old, &new] {
        std::fs::create_dir_all(d).unwrap();
        std::fs::write(d.join("a.mp4.part"), b"abc").unwrap();
    }
    let day_ago = std::time::SystemTime::now() - Duration::from_secs(25 * 3600);
    std::fs::File::options()
        .write(true)
        .open(old.join("a.mp4.part"))
        .unwrap()
        .set_modified(day_ago)
        .unwrap();
    sweep_uploads(&ups, UPLOAD_ABANDONED);
    assert!(!old.exists(), "abandoned: removed");
    assert!(new.join("a.mp4.part").exists(), "under way: kept");
    // The room left.
    let keep = lib::server::KEEP_FREE;
    assert!(room_for(Some(keep + 10), 10).is_ok());
    assert!(
        room_for(Some(keep + 9), 10)
            .unwrap_err()
            .contains("no room")
    );
    assert!(room_for(None, 10).is_ok());
}

/// A program's download request (§D.8), with a stand-in for yt-dlp: picked up,
/// downloaded into the folder asked for, its state written back with the item.
#[cfg(unix)]
#[test]
fn a_programs_download_request_is_done_into_the_library() {
    use std::os::unix::fs::PermissionsExt;
    let dir = idn_common::testing::TempDir::new("data-req");
    std::fs::create_dir_all(dir.join(".library/requests")).unwrap();
    let fake = dir.join(".fake-yt-dlp");
    std::fs::write(
        &fake,
        "#!/bin/sh\nout=''\nwhile [ $# -gt 0 ]; do [ \"$1\" = -o ] && out=\"$2\"; shift; done\n\
             [ \"$out\" = '' ] && echo 2026.1.1 && exit 0\n\
             d=$(dirname \"$out\"); mkdir -p \"$d\"; printf video > \"$d/Song [x].mp4\"\n\
             echo 'IDNPROG 5 5 NA NA NA'; echo \"IDNFILE $d/Song [x].mp4\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let dl = Arc::new(Downloads::new(
        Arc::new(YtDlp::new(dir.join(".tools"), Some(fake))),
        dir.to_path_buf(),
    ));
    let l = Library::new(dir.to_path_buf(), dl, None);
    std::fs::write(
            dir.join(".library/requests/7.json"),
            json!({"url": "http://192.0.2.7/v", "choice": "1080p", "title": "Song", "folder": "Sunday"})
                .to_string(),
        )
        .unwrap();
    let state = dir.join(".library/requests/7.state");
    let mut v = Value::Null;
    idn_common::testing::wait_until(Duration::from_secs(5), || {
        l.requests();
        v = std::fs::read(&state)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        v["state"] == "done" || v["state"] == "failed"
    });
    assert_eq!(v["state"], "done", "{v}");
    assert_eq!(v["item"], "Sunday/Song [x].mp4");
    assert_eq!(
        std::fs::read(dir.join("Sunday/Song [x].mp4")).unwrap(),
        b"video"
    );
    // Done once: not started again.
    l.requests();
    let media = std::fs::read_dir(dir.join("Sunday"))
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| lib::kind_of(&e.file_name().to_string_lossy()).is_some())
        .count();
    assert_eq!(media, 1);
}

type Fails = Arc<Mutex<Option<make::CopyFailed>>>;

/// A library with a keeper (a library server here, as the Node runs one) and a
/// stand-in for ffmpeg that writes "copy", or fails as told, and counts its runs.
fn copies_library(
    tag: &str,
) -> (
    idn_common::testing::TempDir,
    Arc<lib::server::LibraryServer>,
    Arc<Library>,
    Arc<std::sync::atomic::AtomicUsize>,
    Fails,
) {
    let dir = idn_common::testing::TempDir::new(tag);
    let dl = Arc::new(Downloads::new(
        Arc::new(YtDlp::new(dir.join(".tools"), None)),
        dir.to_path_buf(),
    ));
    let s = lib::server::LibraryServer::open(&dir, "Library").unwrap();
    let keeper: Keeper = {
        let s = s.clone();
        Arc::new(move |v: &Value| s.local(v))
    };
    let l = Library::new(dir.to_path_buf(), dl, Some(keeper));
    let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let fail: Fails = Arc::new(Mutex::new(None));
    let (r, f) = (runs.clone(), fail.clone());
    let maker: make::CopyMaker = Arc::new(
        move |_from: &Path, to: &Path, plan: &make::CopyPlan, _stop: &AtomicBool| {
            r.fetch_add(1, Ordering::SeqCst);
            assert!(plan.limit >= Duration::from_secs(300));
            if let Some(x) = f.lock_ok().take() {
                return Err(x);
            }
            std::fs::write(to, b"copy").map_err(|e| make::CopyFailed {
                error: e.to_string(),
                again: true,
            })
        },
    );
    l.copies.set_maker(maker);
    (dir, s, l, runs, fail)
}

/// Item `path`'s id, its facts written as a probe finds them for its file now.
fn probed(l: &Library, path: &str, height: u32, duration: f64) -> String {
    let ix = Index::load(l.dir()).unwrap();
    let e = ix.items().find(|e| e.path == path).unwrap().clone();
    l.edit(|items| {
        items.insert(
            e.id.clone(),
            json!({"size": e.size, "modified": e.mtime, "height": height,
                       "duration": duration, "thumb": false}),
        );
    })
    .unwrap();
    e.id
}

/// The copies' thread given its videos (as a refresh does), and each looked at.
fn copies_now(l: &Library) {
    let ix = Index::load(l.dir()).unwrap();
    let mut known = lib::read_meta(l.dir());
    l.copies.forget_gone(l, &mut known);
    l.copies.plan(&ix, &known);
    while l.copies.next(l) {}
}

fn copy_state(l: &Library, id: &str) -> Value {
    lib::read_meta(l.dir())
        .get(id)
        .map_or(Value::Null, |m| m["proxy"].clone())
}

/// A video higher than a copy gets one, by its id beside its thumbnail, told in the
/// catalog and served; a small one is its own preview; a picture gets none. Looked at
/// again: nothing made again; made again for other settings, and when its file
/// changes (the old copy gone at the refresh).
#[test]
fn preview_copies_are_made_judged_and_made_again() {
    let (dir, s, l, runs, _) = copies_library("data-copies");
    let runs = || runs.load(Ordering::SeqCst);
    std::fs::create_dir_all(dir.join("Sunday")).unwrap();
    std::fs::write(dir.join("Sunday/Talk.mp4"), b"a long talk").unwrap();
    std::fs::write(dir.join("Short.mp4"), b"small").unwrap();
    std::fs::write(dir.join("Slide.png"), b"a picture").unwrap();
    s.rescan();
    let talk = probed(&l, "Sunday/Talk.mp4", 1080, 60.0);
    let short = probed(&l, "Short.mp4", 480, 60.0);
    let slide = probed(&l, "Slide.png", 1080, 0.0);
    copies_now(&l);
    assert_eq!(runs(), 1);
    let at = lib::proxy_file(&dir, &talk);
    assert_eq!(std::fs::read(&at).unwrap(), b"copy");
    let p = copy_state(&l, &talk);
    assert_eq!(
        (
            p["state"].as_str(),
            p["size"].as_u64(),
            p["height"].as_u64()
        ),
        (Some("ready"), Some(4), Some(540))
    );
    assert_eq!(copy_state(&l, &short)["state"], "none");
    assert!(copy_state(&l, &slide).is_null());
    // In the catalog, as the thumbnail is; served.
    let c = l.catalog().unwrap();
    let item = |id: &str| {
        c["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["id"] == id)
            .cloned()
            .unwrap()
    };
    assert_eq!(
        item(&talk)["proxy"],
        json!({"state": "ready", "size": 4, "height": 540})
    );
    assert_eq!(item(&short)["proxy"], json!({"state": "none"}));
    assert!(item(&slide)["proxy"].is_null());
    assert_eq!(l.proxy(&talk), Some(at.clone()));
    assert_eq!(l.proxy(&short), None);
    // Looked at again: nothing made again.
    copies_now(&l);
    assert_eq!(runs(), 1);
    // Its copy removed while the program was down: no longer told ready, made again.
    std::fs::remove_file(&at).unwrap();
    let ix = Index::load(l.dir()).unwrap();
    let mut known = lib::read_meta(l.dir());
    assert_eq!(l.copies.forget_gone(&*l, &mut known), 1);
    assert!(copy_state(&l, &talk).is_null());
    l.copies.plan(&ix, &known);
    while l.copies.next(&*l) {}
    assert_eq!(runs(), 2);
    assert_eq!(std::fs::read(&at).unwrap(), b"copy");
    assert_eq!(copy_state(&l, &talk)["state"], "ready");
    // Other settings: made again.
    assert_eq!(
        l.previews(&json!({"height": 720})).unwrap(),
        json!({"on": true, "height": 720, "kbps": 1500})
    );
    copies_now(&l);
    assert_eq!(runs(), 3);
    assert_eq!(copy_state(&l, &talk)["height"], 720);
    // Its file changed: the old copy gone at the refresh, made again once probed.
    std::fs::write(dir.join("Sunday/Talk.mp4"), b"a longer talk now").unwrap();
    l.refresh();
    assert!(!at.exists());
    assert!(copy_state(&l, &talk).is_null());
    probed(&l, "Sunday/Talk.mp4", 1080, 60.0);
    copies_now(&l);
    assert_eq!(runs(), 4);
    assert!(at.exists());
    // Copies off: none made.
    l.previews(&json!({"on": false})).unwrap();
    std::fs::write(dir.join("Sunday/Talk.mp4"), b"the longest talk yet").unwrap();
    l.refresh();
    probed(&l, "Sunday/Talk.mp4", 1080, 60.0);
    copies_now(&l);
    assert_eq!(runs(), 4);
}

/// A copy ffmpeg refused is kept failed with the reason and not tried again; one that
/// ran out of time is tried again after its wait (an hour first). An item gone from
/// the library loses its facts and its copy; a copy left half made by a stopped run
/// is removed.
#[test]
fn a_failed_copy_waits_and_a_gone_item_loses_its_copy() {
    let (dir, s, l, runs, fail) = copies_library("data-copies-fail");
    let runs = || runs.load(Ordering::SeqCst);
    std::fs::write(dir.join("Broken.mp4"), b"not a video").unwrap();
    s.rescan();
    let broken = probed(&l, "Broken.mp4", 1080, 30.0);
    *fail.lock_ok() = Some(make::CopyFailed {
        error: "ffmpeg: Invalid data found when processing input".into(),
        again: false,
    });
    copies_now(&l);
    assert_eq!(runs(), 1);
    let p = copy_state(&l, &broken);
    assert_eq!(
        (p["state"].as_str(), p["error"].as_str()),
        (
            Some("failed"),
            Some("ffmpeg: Invalid data found when processing input")
        )
    );
    assert!(p["retry_at"].is_null());
    assert!(!lib::proxy_file(&dir, &broken).exists());
    let c = l.catalog().unwrap();
    let shown = c["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == broken.as_str())
        .unwrap()["proxy"]
        .clone();
    assert_eq!(
        shown,
        json!({"state": "failed", "error": "ffmpeg: Invalid data found when processing input"})
    );
    copies_now(&l);
    assert_eq!(runs(), 1, "not tried again");
    // Out of time: tried again after a wait.
    std::fs::write(dir.join("Long.mp4"), b"a long one").unwrap();
    s.rescan();
    let long = probed(&l, "Long.mp4", 720, 30.0);
    *fail.lock_ok() = Some(make::CopyFailed {
        error: "ffmpeg didn't finish within 390 s: stopped".into(),
        again: true,
    });
    copies_now(&l);
    assert_eq!(runs(), 2);
    let p = copy_state(&l, &long);
    let wait = p["retry_at"].as_u64().unwrap() - idn_common::epoch::secs();
    assert!((3590..=3600).contains(&wait), "{p}");
    assert_eq!(p["tries"], 1);
    copies_now(&l);
    assert_eq!(runs(), 2, "waiting");
    // Its wait over (as if an hour went by): made.
    l.edit(|items| items.get_mut(&long).unwrap()["proxy"]["retry_at"] = json!(1))
        .unwrap();
    copies_now(&l);
    assert_eq!(runs(), 3);
    assert_eq!(copy_state(&l, &long)["state"], "ready");
    // Gone from the library (and not in its trash): forgotten, its copy too.
    let at = lib::proxy_file(&dir, &long);
    assert!(at.exists());
    std::fs::remove_file(dir.join("Long.mp4")).unwrap();
    l.refresh();
    assert!(!at.exists());
    assert!(!lib::read_meta(&dir).contains_key(&long));
    // Half made when the program stopped: removed at start.
    let half = at.with_extension("77.part");
    std::fs::write(&half, b"half").unwrap();
    l.copies.sweep_parts();
    assert!(!half.exists());
}

/// The items are looked at again only once something may have changed: a file, a title, what
/// was found and couldn't be written; and every few minutes all the same.
#[test]
fn a_library_left_alone_is_not_looked_through_again() {
    let (dir, s, l, _, _) = copies_library("data-lib-alone");
    let mut last = None;
    assert!(l.refresh_if_changed(&mut last));
    // (Until what the library's own background writes has settled.)
    let until = Instant::now() + Duration::from_secs(60);
    while l.refresh_if_changed(&mut last) {
        assert!(Instant::now() < until, "looked through again and again");
        std::thread::sleep(Duration::from_millis(600));
    }
    // A file more: seen at the next look, not after minutes.
    std::fs::write(dir.join("New.bin"), b"new").unwrap();
    assert!(l.refresh_if_changed(&mut last));
    let id = s.id_of("New.bin").unwrap();
    while l.refresh_if_changed(&mut last) {
        assert!(Instant::now() < until, "looked through again and again");
        std::thread::sleep(Duration::from_millis(600));
    }
    // What was found and not written yet is tried again.
    l.unkept.lock_ok().0.insert(id, json!({"size": 3}));
    assert!(l.refresh_if_changed(&mut last));
    while l.refresh_if_changed(&mut last) {
        assert!(Instant::now() < until, "looked through again and again");
        std::thread::sleep(Duration::from_millis(600));
    }
    last.as_mut().unwrap().at = Instant::now().checked_sub(WHOLE_EVERY).unwrap();
    assert!(l.refresh_if_changed(&mut last));
}

/// While the library's disk is away, no folder is made and no upload begun in its place.
#[test]
fn nothing_is_put_where_the_librarys_disk_was() {
    let base = idn_common::testing::TempDir::new("data-lib-away");
    let dir = base.join("library");
    std::fs::create_dir_all(&dir).unwrap();
    let dl = Arc::new(Downloads::new(
        Arc::new(YtDlp::new(base.join(".tools"), None)),
        dir.clone(),
    ));
    let away = Arc::new(AtomicBool::new(true));
    let keeper: Keeper = {
        let away = away.clone();
        Arc::new(move |_: &Value| {
            Ok(if away.load(Ordering::Relaxed) {
                json!({"away": "its disk is gone"})
            } else {
                json!({})
            })
        })
    };
    let l = Library::new(dir.clone(), dl, Some(keeper));
    let refused = Err(idn_common::code::LIBRARY_AWAY.to_owned());
    assert_eq!(l.new_folder("Easter"), refused);
    assert!(l.upload("", "a.mp4", 0, b"aa", false).is_err());
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
    away.store(false, Ordering::Relaxed);
    l.new_folder("Easter").unwrap();
    l.upload("", "a.mp4", 0, b"aa", false).unwrap();
    assert!(dir.join("Easter").is_dir());
}

/// An item looked at without a media worker is looked at again once there is one, in one
/// pass, though its file is as it was; not again after that.
#[test]
fn an_item_not_looked_at_is_once_it_can_be() {
    // (This program's tools from here on: any other file is none of theirs.)
    static LOOKS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    make::set_tools(make::MediaTools {
        facts: |path, _, _| {
            if !path.ends_with("Unprobed.mp4") {
                return Err(std::io::Error::other("not media"));
            }
            LOOKS.fetch_add(1, Ordering::SeqCst);
            Ok(json!({"height": 360, "duration": 5.0, "codec": "h264"}))
        },
        thumbnail: |_, _, _, _| Ok(b"jpeg".to_vec()),
        can_copy: || Ok(()),
        copy: |_, _, _, _, _, _, _| Err(std::io::Error::other("not media")),
        listen: |_, _, _| Err(std::io::Error::other("not media")),
    });
    let (dir, s, l, _, _) = copies_library("data-unprobed");
    std::fs::write(dir.join("Unprobed.mp4"), b"a talk").unwrap();
    s.rescan();
    let id = probed(&l, "Unprobed.mp4", 0, 0.0);
    let why = "no media worker: this program was given none";
    l.edit(|items| items[&id]["unprobed"] = json!(why)).unwrap();
    assert_eq!(l.thumb(&id).unwrap_err(), format!("no thumbnail: {why}"));
    l.refresh();
    let facts = lib::read_meta(&dir)[&id].clone();
    assert_eq!(
        (&facts["height"], &facts["thumb"]),
        (&json!(360), &json!(true))
    );
    assert!(facts["unprobed"].is_null(), "{facts}");
    assert_eq!(l.thumb(&id).unwrap(), b"jpeg");
    assert_eq!(l.no_worker(), None);
    l.refresh();
    assert_eq!(LOOKS.load(Ordering::SeqCst), 1);
    // One renamed since the library's last look at its folder: not kept as an item without
    // details, but looked at again after a wait.
    std::fs::write(dir.join("Before.mp4"), b"another talk").unwrap();
    s.rescan();
    let id = s.id_of("Before.mp4").unwrap();
    std::fs::rename(dir.join("Before.mp4"), dir.join("After.mp4")).unwrap();
    assert!(l.look_through());
    assert!(!lib::read_meta(&dir).contains_key(&id));
    assert!(!l.probe_waits.lock_ok().is_empty());
}
