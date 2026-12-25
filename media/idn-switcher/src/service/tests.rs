//! The service's unit tests: the starters, hidden passwords, formats.

use super::*;

#[test]
fn the_starters_are_titles_timers_and_a_show() {
    let all: Value = serde_json::from_str(STARTERS).unwrap();
    let list = all.as_array().unwrap();
    assert_eq!(
        starters_list(STARTERS).as_array().unwrap().len(),
        list.len()
    );
    for s in list {
        assert!(s["about"].as_str().is_some_and(|a| !a.is_empty()));
        for i in s["inputs"].as_array().unwrap() {
            crate::title::Title::from_json(&i["title"])
                .unwrap_or_else(|e| panic!("{}: {e}", i["label"]));
        }
        let show = crate::show::Show::from_json(&s["show"]).unwrap();
        assert!(!show.to_json()["cues"].as_array().unwrap().is_empty());
    }
}

#[test]
fn passwords_are_hidden() {
    assert_eq!(
        super::hide_password("rtsp://admin:secret@10.0.0.9:554/s1"),
        "rtsp://admin:***@10.0.0.9:554/s1"
    );
    assert_eq!(
        super::hide_password("srt://1.2.3.4:9000?mode=caller&passphrase=abc123&latency=200"),
        "srt://1.2.3.4:9000?mode=caller&passphrase=***&latency=200"
    );
    assert_eq!(
        super::hide_password("rtmp://0.0.0.0:1935/live/key"),
        "rtmp://0.0.0.0:1935/live/***"
    );
    // Other secret keys, any case, each of them.
    assert_eq!(
        super::hide_password("rtsp://10.0.0.5/live?token=abc123"),
        "rtsp://10.0.0.5/live?token=***"
    );
    assert_eq!(
        super::hide_password("srt://h:9000?passphrase=a&Password=b&passphrase=c&mode=caller"),
        "srt://h:9000?passphrase=***&Password=***&passphrase=***&mode=caller"
    );
}

/// An input's own label from an address: never its login or a key.
#[test]
fn a_label_from_an_address_has_no_secret() {
    for (url, label) in [
        ("rtsp://cam:hunter2@10.0.0.9:554/s1", "10.0.0.9 s1"),
        ("rtsp://cam:hunter2@10.0.0.9", "10.0.0.9"),
        ("https://h/x.m3u8?mail=a@b&key=hunter2", "h x.m3u8"),
        ("srt://:9000?mode=listener&passphrase=hunter2", "stream"),
        ("rtsp://cam:hun/ter2@h/s1", "cam s1"),
        ("rtmp://0.0.0.0:1935/live/hunter2", "0.0.0.0 live"),
        ("rtmps://h/live/hunter2/?a=b", "h live"),
        ("rtmp://h/hunter2", "h"),
    ] {
        assert_eq!(super::stream_label(url), label, "{url}");
    }
}

#[test]
fn formats() {
    assert_eq!(parse_format("1080p30"), Some((1920, 1080, (30, 1))));
    assert_eq!(parse_format("2160p30"), Some((3840, 2160, (30, 1))));
    assert_eq!(
        parse_format("1080p59.94"),
        Some((1920, 1080, (60000, 1001)))
    );
    assert_eq!(parse_format("1280x720@60"), Some((1280, 720, (60, 1))));
    assert_eq!(parse_format("1080p0"), None);
    assert_eq!(parse_colour("#000000"), Some(Ycc::BLACK));
}

/// Local files and folders only inside the allowed folders (§S.17a): a file or folder
/// there, one not there yet below a folder there; outside, by `..` or by a link, refused
#[test]
fn local_paths_only_in_the_allowed_folders() {
    let root = idn_common::testing::TempDir::new("switcher-roots-in");
    let other = idn_common::testing::TempDir::new("switcher-roots-out");
    std::fs::create_dir_all(root.join("Easter")).unwrap();
    std::fs::write(root.join("Easter/a.png"), b"x").unwrap();
    std::fs::write(other.join("secret.png"), b"x").unwrap();
    let roots = vec![root.to_path_buf()];
    assert!(within(&roots, &root.join("Easter/a.png")).is_some());
    assert!(within(&roots, &root.join("Easter")).is_some());
    // Not there yet (read when shown): its folder inside.
    assert!(within(&roots, &root.join("Easter/later.png")).is_some());
    assert!(within(&roots, &root.join("New/later.png")).is_some());
    assert!(within(&roots, &other.join("secret.png")).is_none());
    assert!(within(&roots, &other.join("missing.png")).is_none());
    let up = root
        .join("..")
        .join(other.file_name().unwrap())
        .join("secret.png");
    assert!(within(&roots, &up).is_none());
    assert!(within(&roots, &root.join("New/../../x.png")).is_none());
    assert!(within(&roots, std::path::Path::new("Easter/a.png")).is_none());
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(other.join("secret.png"), root.join("link.png")).unwrap();
        std::os::unix::fs::symlink(&other, root.join("out")).unwrap();
        assert!(within(&roots, &root.join("link.png")).is_none());
        assert!(within(&roots, &root.join("out")).is_none());
        assert!(within(&roots, &root.join("out/new.png")).is_none());
    }
    // No folders: nothing.
    assert!(within(&[], &root.join("Easter/a.png")).is_none());
    assert!(not_allowed("x.mp4").contains("media, recordings or files folder"));
}

/// A file input's address: network protocols only (`file://` would read any file).
#[test]
fn file_inputs_take_network_addresses_only() {
    for ok in [
        "rtsp://10.0.0.9:554/s1",
        "SRT://h:9000",
        "https://example.org/a.m3u8",
        "udp://239.0.0.1:5000",
    ] {
        assert_eq!(super::media::network_address(ok), Ok(()), "{ok}");
    }
    for no in ["file:///etc/passwd", "FILE://x", "concat://a|b", "x://y"] {
        assert!(super::media::network_address(no).is_err(), "{no}");
    }
}

/// A recording only inside the allowed folders, its folder existing there; a name taken
/// gets " (2)".
#[cfg(feature = "ffmpeg")]
#[test]
fn recordings_only_in_the_allowed_folders() {
    let root = idn_common::testing::TempDir::new("switcher-rec-in");
    let other = idn_common::testing::TempDir::new("switcher-rec-out");
    let roots = vec![root.to_path_buf()];
    let own = root.join("files");
    let inside = root.join("service.mp4");
    let p = recording_path(&inside.to_string_lossy(), &own, &roots)
        .unwrap()
        .keep();
    assert_eq!(p.file_name().unwrap(), "service.mp4");
    std::fs::write(&p, b"x").unwrap();
    let again = recording_path(&inside.to_string_lossy(), &own, &roots)
        .unwrap()
        .keep();
    assert_eq!(again.file_name().unwrap(), "service (2).mp4");
    let e = recording_path(&other.join("x.mp4").to_string_lossy(), &own, &roots).unwrap_err();
    assert!(e.contains("not in the switcher's"), "{e}");
    let up = root
        .join("..")
        .join(other.file_name().unwrap())
        .join("x.mp4");
    assert!(recording_path(&up.to_string_lossy(), &own, &roots).is_err());
    assert!(recording_path("/", &own, &roots).is_err());
    assert!(recording_path(" ", &own, &roots).is_err());
    // A name alone, or with a folder below, goes in the recordings folder, made for it.
    let set = root.join("set");
    let p = recording_path("sunday/late.mkv", &set, &roots)
        .unwrap()
        .keep();
    assert!(p.ends_with("set/sunday/late.mkv") && p.parent().unwrap().is_dir());
    // A recording that couldn't start leaves no empty file; one written to, or there
    // before, stays.
    let failed = recording_path("failed.mp4", &set, &roots).unwrap();
    let path = failed.path().to_path_buf();
    assert!(path.is_file());
    drop(failed);
    assert!(!path.exists());
    let begun = recording_path("begun.mp4", &set, &roots).unwrap();
    let path = begun.path().to_path_buf();
    std::fs::write(&path, b"x").unwrap();
    drop(begun);
    assert!(path.is_file());
}

/// A recording's container by its file name's ending, in any case.
#[cfg(feature = "ffmpeg")]
#[test]
fn a_recordings_container_by_its_name() {
    use idn_ffmpeg::gateway::Container;
    for (name, mkv) in [
        ("a.mkv", true),
        ("A.MKV", true),
        ("sunday/a.Mkv ", true),
        ("a.mp4", false),
        ("mkv", false),
    ] {
        let c = container_of(name);
        assert_eq!(matches!(c, Container::Mkv), mkv, "{name}");
    }
}

/// Layers waiting for their input go back over the layer they were over.
#[test]
fn waiting_layers_go_back_in_their_places() {
    let layer = |id: u64| json!({ "id": id });
    let waits = |id: u64, below: Option<u64>| super::saved::Unplaced {
        below,
        item: layer(id),
    };
    let put = |have: &[u64], waiting: &[super::saved::Unplaced]| -> Vec<u64> {
        let mut items: Vec<Value> = have.iter().map(|i| layer(*i)).collect();
        super::saved::put_back(&mut items, waiting);
        items.iter().filter_map(|i| i["id"].as_u64()).collect()
    };
    // 1 2 3 4 5 saved; 1, 3 and 4 wait.
    let waiting = [waits(1, None), waits(3, Some(2)), waits(4, Some(3))];
    assert_eq!(put(&[2, 5], &waiting), [1, 2, 3, 4, 5]);
    // The layer it was over is gone meanwhile: the lowest.
    assert_eq!(put(&[5], &waiting[1..2]), [3, 5]);
}

/// A small service in `dir`, with no Node.
fn small_service(dir: &std::path::Path) -> Arc<Service> {
    Service::start(ServiceConfig {
        switcher: SwitcherConfig {
            name: "RetryTest".into(),
            width: 320,
            height: 180,
            fps: (25, 1),
            mdns: Some(false),
            gpu: false,
            ..Default::default()
        },
        dir: Some(dir.to_path_buf()),
        inputs: Vec::new(),
        node: None,
        rate: Some(48_000),
        machine_rate: None,
        recordings: None,
    })
    .unwrap()
}

/// The saved inputs that couldn't be made tried again now, as their thread does.
fn retry(svc: &Arc<Service>) {
    Service::retry_unrestored(&Arc::downgrade(svc));
}

/// Whether the input saved as `uid` holds its place and is still to be made, as the state
/// says too.
fn waits(svc: &Service, uid: &str) -> bool {
    let Some(id) = svc.sw.input_by_uid(uid) else {
        return false;
    };
    let st = svc.state();
    let mut inputs = st["inputs"].as_array().unwrap().iter();
    let input = inputs.find(|i| i["id"] == id).unwrap();
    let said = input["source"]["waiting"]
        .as_str()
        .is_some_and(|why| !why.is_empty());
    let kept = svc.unrestored.lock_ok().iter().any(|u| u.id == id);
    assert_eq!(said, kept, "{input}");
    kept
}

/// The uids in the saved inputs, in their order.
fn saved_uids(svc: &Service) -> Vec<Value> {
    let saved = svc.store.list(SOURCES_FILE).unwrap_or_default();
    saved.iter().map(|x| x["uid"].clone()).collect()
}

/// A saved input that couldn't be made at the start holds its place, its layer in its scene
/// too, and comes in there when tried again.
#[test]
fn an_input_that_could_not_be_made_is_tried_again() {
    let dir = idn_common::testing::TempDir::new("switcher-retry");
    let write = |name: &str, v: Value| std::fs::write(dir.join(name), v.to_string()).unwrap();
    write(
        SOURCES_FILE,
        json!([
            {"uid": "low", "label": "Low", "colour": "#ff0000"},
            {"uid": "late", "label": "Late", "slideshow": {"folder": "Late", "every": 0.0}},
            {"uid": "top", "label": "Top", "colour": "#0000ff"},
        ]),
    );
    let layer = |id: u32, uid: &str| json!({"id": id, "source": {"input": uid}, "rect": [0.0, 0.0, 1.0, 1.0]});
    write(
        SCENES_FILE,
        json!([{"uid": "scene", "label": "Scene",
            "items": [layer(1, "low"), layer(2, "late"), layer(3, "top")]}]),
    );
    let svc = small_service(&dir);
    let scene = svc.sw.input_by_uid("scene").unwrap();
    let ids = || -> Vec<u32> { svc.sw.scene(scene).unwrap().iter().map(|l| l.id).collect() };
    assert_eq!(ids(), [1, 2, 3]);
    let late = svc.sw.input_by_uid("late").unwrap();
    assert!(waits(&svc, "late"));
    // Said in the state, not only in the log.
    let problem = || {
        svc.state()["problems"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["problem"] == "input_not_restored")
            .cloned()
    };
    let p = problem().expect("no problem said");
    assert_eq!(p["input"], late);
    assert_eq!((&p["label"], &p["uid"]), (&json!("Late"), &json!("late")));
    assert!(!p["error"].as_str().unwrap().is_empty(), "{p}");
    // Still not there: kept, in its place in the saved inputs and the saved scene.
    retry(&svc);
    assert_eq!(svc.unrestored.lock_ok().len(), 1);
    assert!(problem().is_some());
    svc.save_sources();
    assert_eq!(saved_uids(&svc), ["low", "late", "top"]);
    svc.save_scenes();
    let saved: Value =
        serde_json::from_slice(&std::fs::read(dir.join(SCENES_FILE)).unwrap()).unwrap();
    assert_eq!(saved[0]["items"][1]["source"]["input"], "late", "{saved}");
    // Its folder is there now.
    let folder = super::files_dir_in(&dir).join("Late");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("a.png"), b"x").unwrap();
    retry(&svc);
    assert_eq!(svc.sw.input_by_uid("late"), Some(late));
    assert!(!waits(&svc, "late"));
    assert_eq!(ids(), [1, 2, 3]);
    assert_eq!(saved_uids(&svc), ["low", "late", "top"]);
    assert!(svc.unrestored.lock_ok().is_empty());
    assert!(problem().is_none());
    assert!(svc.unplaced_items.lock_ok().is_empty());
    // Without a Node, a front's token check refuses all, and there is none of its own.
    assert!(svc.token_check().is_none());
    assert!(!svc.token_check_to_come().available());
    svc.close(Duration::from_secs(1));
}

/// A saved shot whose camera isn't here stays in the list and in the saved inputs, however
/// often it is looked at while the inputs are saved; it is made once its camera comes, and is
/// in its scene then.
#[test]
fn a_waiting_shot_is_never_out_of_the_saved_inputs() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let dir = idn_common::testing::TempDir::new("switcher-waiting-shot");
    let shot = json!([{"uid": "shot", "label": "Shot", "virtual": {"input": "cam", "view": null}}]);
    std::fs::write(dir.join(SOURCES_FILE), shot.to_string()).unwrap();
    let scene = json!([{"uid": "scene", "label": "Scene",
        "items": [{"id": 1, "source": {"input": "shot"}, "rect": [0.0, 0.0, 1.0, 1.0]}]}]);
    std::fs::write(dir.join(SCENES_FILE), scene.to_string()).unwrap();
    let svc = small_service(&dir);
    let scene = svc.sw.input_by_uid("scene").unwrap();
    assert!(svc.sw.scene(scene).unwrap().is_empty());
    assert_eq!(svc.pending_shots.lock_ok().len(), 1);
    let done = AtomicBool::new(false);
    let kept = std::thread::scope(|s| {
        s.spawn(|| {
            while !done.load(Ordering::Relaxed) {
                svc.make_pending_shots();
            }
        });
        let kept = (0..30).all(|_| {
            svc.save_sources();
            let saved = svc.store.list(SOURCES_FILE).unwrap_or_default();
            saved.iter().any(|x| x["uid"] == "shot")
        });
        done.store(true, Ordering::Relaxed);
        kept
    });
    assert!(kept, "saved without the waiting shot");
    svc.restore_input(&json!({"uid": "cam", "label": "Cam", "colour": "#ff0000"}))
        .unwrap();
    let until = std::time::Instant::now() + Duration::from_secs(10);
    while !svc.pending_shots.lock_ok().is_empty() {
        assert!(std::time::Instant::now() < until, "the shot wasn't made");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(svc.sw.input_by_uid("shot").is_some());
    assert!(idn_common::testing::wait_until(
        Duration::from_secs(10),
        || svc.sw.scene(scene).is_some_and(|l| l.len() == 1)
    ));
    svc.close(Duration::from_secs(1));
}

/// Every save of what the folder keeps waits for the one under way: none writes an older
/// look over a newer one.
#[test]
fn saves_wait_for_the_one_under_way() {
    let dir = idn_common::testing::TempDir::new("switcher-saves");
    let svc = small_service(&dir);
    type Save = (&'static str, fn(&Service));
    let saves: [Save; 8] = [
        ("multiview", Service::save_multiview),
        ("mixes", Service::save_mixes),
        ("sources", Service::save_sources),
        ("screens", Service::save_screens),
        ("monitor", Service::save_monitor),
        ("chroma", Service::save_chroma),
        ("clock", Service::save_clock),
        ("timers", Service::save_timers),
    ];
    std::thread::scope(|s| {
        let under_way = svc.store.saving();
        let svc = &svc;
        let all: Vec<_> = saves
            .iter()
            .map(|(name, save)| (*name, s.spawn(move || save(svc))))
            .collect();
        std::thread::sleep(Duration::from_millis(300));
        let early: Vec<&str> = all
            .iter()
            .filter(|(_, t)| t.is_finished())
            .map(|(name, _)| *name)
            .collect();
        drop(under_way);
        assert!(early.is_empty(), "didn't wait: {early:?}");
    });
    svc.close(Duration::from_secs(1));
}

/// The show's file is the show here: under the name it was saved by, and a setup's own
/// after it is loaded; shows saved at once are all kept.
#[test]
fn the_shows_files_are_the_shows_here() {
    let dir = idn_common::testing::TempDir::new("switcher-show-files");
    std::fs::create_dir_all(dir.join(SETUPS_DIR)).unwrap();
    std::fs::write(
        dir.join(SETUPS_DIR).join("Bare.json"),
        json!({"name": "Bare", "files": {}}).to_string(),
    )
    .unwrap();
    let svc = small_service(&dir);
    let cmd = |name: &str, v: Value| svc.command(name, &v).unwrap();
    let kept = || svc.store.value(SHOW_FILE).unwrap();
    cmd("show_new", json!({"name": "One"}));
    assert_eq!(kept()["name"], "One");
    cmd("show_save", json!({"name": "Two"}));
    assert_eq!(kept()["name"], "Two");
    std::thread::scope(|s| {
        for side in ["a", "b"] {
            let cmd = &cmd;
            s.spawn(move || {
                for k in 0..10 {
                    cmd("show_save", json!({"name": format!("{side}{k}")}));
                }
            });
        }
    });
    assert_eq!(svc.saved_shows().len(), 21);
    cmd("setup_load", json!({"name": "Bare"}));
    assert_eq!(kept(), svc.show.lock_ok().show.to_json());
    svc.close(Duration::from_secs(1));
}

/// Saved inputs tried again and scenes saved while a setup is loaded: the setup's scenes
/// come whole, here and in the file; an input tried twice at once is made once; why it
/// can't be made is said once.
#[test]
fn a_retry_never_runs_into_a_setup_being_loaded() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let dir = idn_common::testing::TempDir::new("switcher-retry-setup");
    let layer = |id: u32, uid: &str| json!({"id": id, "source": {"input": uid}, "rect": [0.0, 0.0, 1.0, 1.0]});
    let setup = json!({"name": "Sunday", "files": {
        SOURCES_FILE: [
            {"uid": "low", "label": "Low", "colour": "#ff0000"},
            {"uid": "late", "label": "Late", "slideshow": {"folder": "Late", "every": 0.0}},
            {"uid": "top", "label": "Top", "colour": "#0000ff"},
        ],
        SCENES_FILE: [
            {"uid": "one", "label": "One",
                "items": [layer(1, "low"), layer(2, "late"), layer(3, "top")]},
            {"uid": "two", "label": "Two", "items": [layer(1, "top")]},
        ],
    }});
    std::fs::create_dir_all(dir.join(SETUPS_DIR)).unwrap();
    std::fs::write(dir.join(SETUPS_DIR).join("Sunday.json"), setup.to_string()).unwrap();
    let svc = small_service(&dir);
    let layers = |uid: &str| -> Vec<u32> {
        let scene = svc.sw.input_by_uid(uid).and_then(|id| svc.sw.scene(id));
        scene.iter().flatten().map(|l| l.id).collect()
    };
    let saved_layers = || -> Vec<usize> {
        let saved = svc.store.list(SCENES_FILE).unwrap_or_default();
        let items = saved.iter().map(|s| s["items"].as_array());
        items.map(|i| i.map_or(0, Vec::len)).collect()
    };
    let done = AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(|| {
            while !done.load(Ordering::Relaxed) {
                svc.save_scenes();
                retry(&svc);
            }
        });
        let loads: Vec<_> = (0..5)
            .map(|_| {
                svc.setup_load("Sunday")
                    .map(|_| (layers("one"), layers("two"), saved_layers()))
            })
            .collect();
        // (Before any assert: a failed one would wait for that thread for ever.)
        done.store(true, Ordering::Relaxed);
        for l in loads {
            assert_eq!(l, Ok((vec![1, 2, 3], vec![1], vec![3, 1])));
        }
    });
    // Why it can't be made: said when it is another reason, once.
    let late = svc.unrestored.lock_ok()[0].id;
    assert!(svc.still_unmade(late, "another reason".into()));
    assert!(!svc.still_unmade(late, "another reason".into()));
    // Its folder is there: not made while a setup is loaded, then once by two tries.
    let folder = super::files_dir_in(&dir).join("Late");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("a.png"), b"x").unwrap();
    let made = || {
        let st = svc.sw.state();
        let all = st["inputs"].as_array().unwrap().iter();
        all.filter(|i| i["label"] == "Late" && i["source"]["slideshow"].is_object())
            .count()
    };
    std::thread::scope(|s| {
        let loading = svc.restoring.lock_ok();
        for _ in 0..2 {
            s.spawn(|| retry(&svc));
        }
        std::thread::sleep(Duration::from_millis(200));
        let early = made();
        drop(loading);
        assert_eq!(early, 0);
    });
    assert_eq!(made(), 1);
    assert_eq!(svc.sw.input_by_uid("late"), Some(late));
    assert_eq!(layers("one"), [1, 2, 3]);
    assert!(svc.unrestored.lock_ok().is_empty());
    svc.close(Duration::from_secs(1));
}

/// A folder's slideshow as `sources.json` keeps it: not made while the folder isn't there.
fn saved_folder(uid: &str) -> Value {
    json!({"uid": uid, "label": uid, "slideshow": {"folder": uid, "every": 0.0}})
}

/// Makes the folder [`saved_folder`] shows, with a picture in it.
fn make_folder(dir: &std::path::Path, uid: &str) {
    let folder = super::files_dir_in(dir).join(uid);
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("a.png"), b"x").unwrap();
}

/// A service dropped while a saved input is waited for goes at once, not when the wait is
/// over; the inputs after it aren't tried.
#[test]
fn a_service_dropped_during_a_retry_goes_at_once() {
    let dir = idn_common::testing::TempDir::new("switcher-retry-drop");
    let saved = json!([saved_folder("one"), saved_folder("two")]);
    std::fs::write(dir.join(SOURCES_FILE), saved.to_string()).unwrap();
    let svc = small_service(&dir);
    assert_eq!(svc.unrestored.lock_ok().len(), 2);
    let weak = Arc::downgrade(&svc);
    let (begin, began) = std::sync::mpsc::channel();
    let (go_on, wait) = std::sync::mpsc::channel::<()>();
    let service = weak.clone();
    let trying = std::thread::spawn(move || {
        let tries = std::cell::Cell::new(0);
        Service::retry_with(&service, |files, x| {
            tries.set(tries.get() + 1);
            let _ = begin.send(());
            // (Until `go_on` is dropped.)
            let _ = wait.recv_timeout(Duration::from_secs(60));
            files.make_ready(x, &|| false)
        });
        tries.get()
    });
    began.recv_timeout(Duration::from_secs(20)).unwrap();
    drop(svc);
    // (Its other threads hold it for a moment at a time.)
    let end = Instant::now() + Duration::from_secs(20);
    while weak.strong_count() > 0 && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(10));
    }
    let held = weak.strong_count();
    drop(go_on);
    assert_eq!(trying.join().unwrap(), 1);
    assert_eq!(held, 0, "held while an input was waited for");
}

/// A setup loaded while a saved input is waited for: the load doesn't wait, and the input
/// of the setup before isn't made in it. Nor is one made once the service is closed.
#[test]
fn a_retry_makes_nothing_of_an_older_setup_or_once_closed() {
    let dir = idn_common::testing::TempDir::new("switcher-retry-older");
    std::fs::write(
        dir.join(SOURCES_FILE),
        json!([saved_folder("old")]).to_string(),
    )
    .unwrap();
    let setup = json!({"name": "New", "files": {SOURCES_FILE: [saved_folder("new")]}});
    std::fs::create_dir_all(dir.join(SETUPS_DIR)).unwrap();
    std::fs::write(dir.join(SETUPS_DIR).join("New.json"), setup.to_string()).unwrap();
    let svc = small_service(&dir);
    let loaded = std::cell::Cell::new(None);
    Service::retry_with(&Arc::downgrade(&svc), |files, x| {
        assert_eq!(x["uid"], "old");
        make_folder(&dir, "old");
        loaded.set(Some(svc.setup_load("New")));
        files.make_ready(x, &|| false)
    });
    // (Its own is waited for, and the load's answer says so.)
    let missing = loaded.take().unwrap().unwrap();
    assert_eq!(missing.len(), 1, "{missing:?}");
    assert_eq!(
        (
            &missing[0]["part"],
            &missing[0]["name"],
            &missing[0]["waiting"]
        ),
        (&json!("input"), &json!("new"), &json!(true))
    );
    assert!(svc.sw.input_by_uid("old").is_none());
    let waiting: Vec<Value> = svc
        .unrestored
        .lock_ok()
        .iter()
        .map(|u| u.saved["uid"].clone())
        .collect();
    assert_eq!(waiting, ["new"]);
    // What is waited for stops being so between two files.
    let files = &svc.media.files;
    let list = json!({"list": {"items": [{"path": "library:a.mp4"}]}});
    let e = files.make_ready(&list, &|| true).err().unwrap();
    assert!(e.contains("no longer"), "{e}");
    // Closed: its folder there now, but no longer tried; still kept.
    make_folder(&dir, "new");
    svc.close(Duration::from_secs(1));
    retry(&svc);
    let new = svc.sw.input_by_uid("new").unwrap();
    let ids: Vec<u32> = svc.unrestored.lock_ok().iter().map(|u| u.id).collect();
    assert_eq!(ids, [new]);
}

/// An input still to be made is renamed, removed and brought back by an undo as any other;
/// one removed while it is tried isn't made.
#[test]
fn a_waiting_input_is_renamed_and_removed_as_any() {
    let dir = idn_common::testing::TempDir::new("switcher-waiting-edits");
    std::fs::write(
        dir.join(SOURCES_FILE),
        json!([saved_folder("one")]).to_string(),
    )
    .unwrap();
    let svc = small_service(&dir);
    let id = || svc.sw.input_by_uid("one").unwrap();
    let saved = || svc.store.list(SOURCES_FILE).unwrap_or_default();
    svc.command("rename_input", &json!({"id": id(), "label": "New"}))
        .unwrap();
    let mut renamed = saved_folder("one");
    renamed["label"] = json!("New");
    assert_eq!(saved(), std::slice::from_ref(&renamed));
    svc.command("remove_input", &json!({"id": id()})).unwrap();
    assert!(svc.unrestored.lock_ok().is_empty());
    assert!(saved().is_empty());
    svc.command("undo", &json!({})).unwrap();
    assert!(waits(&svc, "one"));
    assert_eq!(saved(), std::slice::from_ref(&renamed));
    // Removed while its files are waited for.
    Service::retry_with(&Arc::downgrade(&svc), |files, x| {
        svc.command("remove_input", &json!({"id": id()})).unwrap();
        make_folder(&dir, "one");
        files.make_ready(x, &|| false)
    });
    assert!(svc.sw.input_by_uid("one").is_none());
    assert!(svc.unrestored.lock_ok().is_empty() && saved().is_empty());
    svc.close(Duration::from_secs(1));
}

/// An input removed and brought back by an undo while it is tried is there after it, and
/// comes in; the undo puts it back only once an input being added is.
#[test]
fn an_input_brought_back_while_it_is_tried_stays() {
    let dir = idn_common::testing::TempDir::new("switcher-waiting-undo");
    std::fs::write(
        dir.join(SOURCES_FILE),
        json!([saved_folder("one")]).to_string(),
    )
    .unwrap();
    let svc = small_service(&dir);
    let id = || svc.sw.input_by_uid("one");
    let remove = || {
        svc.command("remove_input", &json!({"id": id().unwrap()}))
            .unwrap()
    };
    // Not while one is being added.
    remove();
    std::thread::scope(|s| {
        let adding = svc.restoring.lock_ok();
        let undo = s.spawn(|| svc.command("undo", &json!({})));
        std::thread::sleep(Duration::from_millis(200));
        let early = id();
        drop(adding);
        assert!(undo.join().unwrap().is_ok());
        assert_eq!(early, None);
    });
    let first = id().unwrap();
    assert!(waits(&svc, "one"));
    // Both while its files are waited for.
    Service::retry_with(&Arc::downgrade(&svc), |files, x| {
        remove();
        svc.command("undo", &json!({})).unwrap();
        make_folder(&dir, "one");
        files.make_ready(x, &|| false)
    });
    let now = id().expect("gone for good");
    assert_ne!(now, first);
    assert!(idn_common::testing::wait_until(
        Duration::from_secs(20),
        || {
            retry(&svc);
            svc.unrestored.lock_ok().is_empty()
        }
    ));
    assert_eq!(id(), Some(now));
    assert_eq!(saved_uids(&svc), ["one"]);
    svc.close(Duration::from_secs(1));
}

/// What was opened while an input was waited for is what it is made from: its address isn't
/// opened again as it is added (its server is gone by then).
#[cfg(feature = "ffmpeg")]
#[test]
fn an_address_is_opened_once() {
    let dir = idn_common::testing::TempDir::new("switcher-opened-once");
    let svc = small_service(&dir);
    let (server, url) = silent_server("a.jpg");
    let gone = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let picture = Frame::solid(64, 36, Ycc(120, 128, 128)).jpeg(90);
    answer_until(server, picture, gone.clone());
    let film = json!({"uid": "film", "label": "Film", "file": url});
    let logo = json!({"uid": "logo", "label": "Logo", "title": {"layers":
        [{"type": "picture", "file": url, "rect": [0.0, 0.0, 1.0, 1.0]}]}});
    let ready = [&film, &logo].map(|x| svc.media.files.make_ready(x, &|| false));
    gone.store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(
        idn_common::testing::wait_until(Duration::from_secs(10), || {
            let at = url.trim_start_matches("http://").trim_end_matches("/a.jpg");
            std::net::TcpStream::connect(at).is_err()
        }),
        "the server is still there"
    );
    for (x, ready) in [&film, &logo].into_iter().zip(ready) {
        let made = ready.and_then(|r| svc.restore_ready(x, r));
        assert!(matches!(made, Ok(Some(_))), "{made:?}");
    }
    svc.close(Duration::from_secs(1));
}

/// Trying the inputs again doesn't wait for one whose server never answers: another is made
/// at once, at the next try too, and the one waited for isn't tried twice at once.
#[cfg(feature = "ffmpeg")]
#[test]
fn a_try_under_way_holds_up_no_other() {
    let dir = idn_common::testing::TempDir::new("switcher-try-under-way");
    let (_server, url) = silent_server("a.mp4");
    let film = json!({"uid": "film", "label": "Film", "file": url});
    let saved = json!([film, saved_folder("one"), saved_folder("two")]);
    std::fs::write(dir.join(SOURCES_FILE), saved.to_string()).unwrap();
    let svc = small_service(&dir);
    let film = svc.sw.input_by_uid("film").unwrap();
    let trying = &svc.media.files.trying;
    assert!(idn_common::testing::wait_until(
        Duration::from_secs(30),
        || {
            retry(&svc);
            trying.begin(film).is_none()
        }
    ));
    for uid in ["one", "two"] {
        make_folder(&dir, uid);
        let t = Instant::now();
        // (The service's own thread may just be trying it.)
        assert!(idn_common::testing::wait_until(
            Duration::from_secs(5),
            || {
                retry(&svc);
                !waits(&svc, uid)
            }
        ));
        assert!(t.elapsed() < Duration::from_secs(8), "{:?}", t.elapsed());
    }
    assert!(waits(&svc, "film"));
    svc.close(Duration::from_secs(1));
}

/// A server that takes connections and never answers one, for as long as it is kept, and
/// the address of its file `name`. (They wait in its queue, taken by the system.)
#[cfg(feature = "ffmpeg")]
fn silent_server(name: &str) -> (std::net::TcpListener, String) {
    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/{name}", server.local_addr().unwrap());
    (server, url)
}

/// A [`silent_server`] answers from now on, those that wait first: each with `body`.
#[cfg(feature = "ffmpeg")]
fn answer(server: std::net::TcpListener, body: Vec<u8>) {
    answer_until(server, body, Arc::default());
}

/// As [`answer`], until `gone` is set: the server is gone with the next connection.
#[cfg(feature = "ffmpeg")]
fn answer_until(
    server: std::net::TcpListener,
    body: Vec<u8>,
    gone: Arc<std::sync::atomic::AtomicBool>,
) {
    use std::io::{Read, Write};
    std::thread::spawn(move || {
        for mut c in server.incoming().flatten() {
            if gone.load(std::sync::atomic::Ordering::Relaxed) {
                return;
            }
            let _ = c.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = c.read(&mut [0u8; 4096]);
            let _ = write!(
                c,
                "HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = c.write_all(&body);
        }
    });
}

/// Saved inputs whose server takes the connection and never answers hold up nothing: not
/// the start, the state, an input that can be made, a setup's load nor the stop. Each is
/// there in its place, with why it waits.
#[cfg(feature = "ffmpeg")]
#[test]
fn a_silent_server_holds_up_nothing() {
    // (Less than one such server is waited for.)
    let quick = Duration::from_secs(8);
    let dir = idn_common::testing::TempDir::new("switcher-silent-server");
    let (_server, url) = silent_server("a.mp4");
    let logo = json!({"layers": [{"type": "picture", "file": format!("{url}.png")}]});
    let saved = json!([
        {"uid": "film", "label": "Film", "file": url},
        {"uid": "logo", "label": "Logo", "title": logo},
        {"uid": "red", "label": "Red", "colour": "#ff0000"},
    ]);
    std::fs::write(dir.join(SOURCES_FILE), saved.to_string()).unwrap();
    let setup = json!({"name": "Other", "files": {SOURCES_FILE: [
        {"uid": "other", "label": "Other", "file": url},
        {"uid": "blue", "label": "Blue", "colour": "#0000ff"},
    ]}});
    std::fs::create_dir_all(dir.join(SETUPS_DIR)).unwrap();
    std::fs::write(dir.join(SETUPS_DIR).join("Other.json"), setup.to_string()).unwrap();
    let t = Instant::now();
    let svc = small_service(&dir);
    assert!(t.elapsed() < quick, "the start: {:?}", t.elapsed());
    // Tried by now: the state answers at once all the same.
    std::thread::sleep(Duration::from_millis(300));
    let t = Instant::now();
    let st = svc.state();
    assert!(
        t.elapsed() < Duration::from_secs(2),
        "the state: {:?}",
        t.elapsed()
    );
    let labels = |of: &Value| -> Vec<Value> {
        let all = of.as_array().unwrap().iter();
        all.map(|x| x["label"].clone()).collect()
    };
    assert_eq!(labels(&st["inputs"]), ["Film", "Logo", "Red"]);
    assert!(waits(&svc, "film") && waits(&svc, "logo") && !waits(&svc, "red"));
    let problems = st["problems"].as_array().unwrap().iter();
    let said: Vec<&Value> = problems
        .filter(|p| p["problem"] == "input_not_restored")
        .map(|p| &p["label"])
        .collect();
    assert_eq!(said, ["Film", "Logo"]);
    // Saved meanwhile: as they were, in their places.
    svc.save_sources();
    let kept = svc.store.list(SOURCES_FILE).unwrap_or_default();
    assert_eq!(kept[..2], saved.as_array().unwrap()[..2]);
    assert_eq!(saved_uids(&svc), ["film", "logo", "red"]);
    // A setup with such an input.
    let t = Instant::now();
    let missing = svc.setup_load("Other").unwrap();
    assert!(t.elapsed() < quick, "the load: {:?}", t.elapsed());
    assert!(
        missing
            .iter()
            .any(|m| m["part"] == "input" && m["waiting"] == true),
        "{missing:?}"
    );
    assert!(svc.sw.input_by_uid("film").is_none());
    assert!(waits(&svc, "other") && !waits(&svc, "blue"));
    assert_eq!(svc.unrestored.lock_ok().len(), 1);
    // Stopped while it is tried.
    let t = Instant::now();
    svc.close(Duration::from_secs(1));
    let weak = Arc::downgrade(&svc);
    drop(svc);
    while weak.strong_count() > 0 && t.elapsed() < quick {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(t.elapsed() < quick, "the stop: {:?}", t.elapsed());
}

/// Everything that names an input whose server answers late names it while it waits and
/// once it is here: a scene's layer, a global layer, a multiview tile, the program's and a
/// mix's luma wipe, a stinger, the sound. A setup saved while it waits has it all.
#[cfg(feature = "ffmpeg")]
#[test]
fn an_input_whose_server_answers_late_comes_in_at_its_place() {
    let dir = idn_common::testing::TempDir::new("switcher-late-server");
    let write = |name: &str, v: &Value| std::fs::write(dir.join(name), v.to_string()).unwrap();
    let (server, url) = silent_server("a.jpg");
    let film = json!({"uid": "film", "label": "Film", "file": url});
    write(
        SOURCES_FILE,
        &json!([film, {"uid": "red", "label": "Red", "colour": "#ff0000"}]),
    );
    let whole = [0.0, 0.0, 1.0, 1.0];
    write(
        SCENES_FILE,
        &json!([{"uid": "scene", "label": "Scene", "items": [
            {"id": 1, "source": {"input": "film"}, "rect": whole},
            {"id": 2, "source": {"input": "red"}, "rect": whole},
        ]}]),
    );
    write(
        GLOBALS_FILE,
        &json!([{"id": 1, "name": "Corner", "source": {"input": "film"}, "rect": whole}]),
    );
    write(
        MULTIVIEW_FILE,
        &json!({"output": false, "tiles": [
            {"kind": "program", "id": null, "rect": [0.0, 0.0, 0.5, 0.5]},
            {"kind": "input", "id": "film", "rect": [0.5, 0.0, 0.5, 0.5]},
        ]}),
    );
    let luma = json!({"pattern": "film", "soft": 0.25, "invert": true});
    write(
        MIXES_FILE,
        &json!([{"name": "Second", "width": 320, "height": 180, "follow": false,
            "kind": "luma", "duration": 1.0, "luma": luma}]),
    );
    write(
        "program.json",
        &json!({
            "transition": {"kind": "luma", "duration": 1.0, "luma": luma},
            "stingers": [{"input": "film", "duration": 1.0, "cut": 0.5}],
            "audio": {"source": {"input": "film"}, "gain_db": 0.0, "delay_ms": 0},
        }),
    );
    let svc = small_service(&dir);
    let id = svc.sw.input_by_uid("film").unwrap();
    let all_name_it = |when: &str| {
        let st = svc.state();
        let scene = svc.sw.input_by_uid("scene").unwrap();
        let mut inputs = st["inputs"].as_array().unwrap().iter();
        let scene = inputs.find(|i| i["id"] == scene).unwrap();
        for (what, at) in [
            ("the first input", &st["inputs"][0]["id"]),
            ("the scene", &scene["source"]["scene"]["items"][0]["source"]),
            ("the global layer", &st["global_layers"][0]["source"]),
            ("the tile", &st["multiview"]["tiles"][1]["id"]),
            ("the wipe", &st["transition"]["luma"]["pattern"]),
            (
                "the mix's wipe",
                &st["mixes"][0]["transition"]["luma"]["pattern"],
            ),
            ("the stinger", &st["stingers"][0]["input"]),
            ("the sound", &st["audio"]["source"]["input"]),
        ] {
            assert_eq!(*at, id, "{when}: {what}");
        }
    };
    assert!(waits(&svc, "film"));
    all_name_it("waiting");
    assert_eq!(svc.setup_save("Kept"), Ok(()));
    let kept: Value =
        serde_json::from_slice(&std::fs::read(dir.join(SETUPS_DIR).join("Kept.json")).unwrap())
            .unwrap();
    let files = &kept["files"];
    assert_eq!(files[SOURCES_FILE][0], film);
    for (what, at) in [
        (
            "the scene",
            &files[SCENES_FILE][0]["items"][0]["source"]["input"],
        ),
        (
            "the global layer",
            &files[GLOBALS_FILE][0]["source"]["input"],
        ),
        ("the tile", &files[MULTIVIEW_FILE]["tiles"][1]["id"]),
        ("the mix's wipe", &files[MIXES_FILE][0]["luma"]["pattern"]),
        ("the wipe", &kept["transition"]["luma"]["pattern"]),
        ("the stinger", &kept["stingers"][0]["input"]),
    ] {
        assert_eq!(*at, "film", "saved: {what}");
    }
    // It answers: the try under way has its picture, or the next one does.
    answer(server, Frame::solid(64, 36, Ycc(120, 128, 128)).jpeg(90));
    assert!(
        idn_common::testing::wait_until(Duration::from_secs(60), || {
            svc.unrestored.lock_ok().is_empty()
        }),
        "{:?}",
        svc.unrestored_problems()
    );
    assert_eq!(svc.sw.input_by_uid("film"), Some(id));
    all_name_it("here");
    let st = svc.state();
    let source = &st["inputs"][0]["source"];
    assert!(source["picture"].is_string(), "{source}");
    assert!(source["waiting"].is_null(), "{source}");
    assert!(svc.unrestored_problems().is_empty());
    svc.save_sources();
    assert_eq!(saved_uids(&svc), ["film", "red"]);
    svc.close(Duration::from_secs(1));
}

/// Saved inputs just like one here (the same source and label) but with uids of their own
/// are inputs of their own: each is made, with its scene's layer, and stays saved.
#[test]
fn inputs_that_look_the_same_are_each_made() {
    use super::saved::is_made;
    let x = |uid: &str| json!({"uid": uid, "label": "Same", "file": "a.mp4"});
    let none = json!({"label": "Same", "file": "a.mp4"});
    assert!(is_made(&x("a"), &[x("b"), x("a")]));
    assert!(!is_made(&x("a"), &[x("b")]));
    // Without a uid: by what it is made from.
    assert!(is_made(&none, &[x("b")]));
    assert!(is_made(&x("a"), std::slice::from_ref(&none)));
    assert!(!is_made(
        &none,
        &[json!({"uid": "b", "label": "Other", "file": "a.mp4"})]
    ));

    let dir = idn_common::testing::TempDir::new("switcher-retry-same");
    let write = |name: &str, v: Value| std::fs::write(dir.join(name), v.to_string()).unwrap();
    let uids = ["a", "b", "c"];
    let folder = |uid: &str| json!({"uid": uid, "label": "Same", "slideshow": {"folder": "Same", "every": 0.0}});
    write(SOURCES_FILE, uids.iter().map(|u| folder(u)).collect());
    let layer = |id: u32, uid: &str| json!({"id": id, "source": {"input": uid}, "rect": [0.0, 0.0, 1.0, 1.0]});
    write(
        SCENES_FILE,
        json!([{"uid": "scene", "label": "Scene",
            "items": [layer(1, "a"), layer(2, "b"), layer(3, "c")]}]),
    );
    let svc = small_service(&dir);
    // Kept in the file while they wait.
    svc.save_sources();
    assert!(uids.iter().all(|uid| waits(&svc, uid)));
    assert_eq!(saved_uids(&svc), uids);
    make_folder(&dir, "Same");
    retry(&svc);
    assert!(svc.unrestored.lock_ok().is_empty());
    assert!(
        uids.iter()
            .all(|uid| svc.sw.input_by_uid(uid).is_some() && !waits(&svc, uid))
    );
    assert_eq!(saved_uids(&svc), uids);
    let scene = svc.sw.input_by_uid("scene").unwrap();
    let ids: Vec<u32> = svc.sw.scene(scene).unwrap().iter().map(|l| l.id).collect();
    assert_eq!(ids, [1, 2, 3]);
    svc.close(Duration::from_secs(1));
}

/// The settings that say where the switcher connects (destinations, Planning Center):
/// this machine and the switcher's password, never a site token; other
/// commands as before.
#[test]
fn admin_settings_need_more_than_a_token() {
    use idn_web::{Request, Via, Who};
    let r = Request {
        method: "POST".into(),
        path: "/api/v1/destination_save".into(),
        query: String::new(),
        headers: Default::default(),
        body: Vec::new(),
        peer: [127, 0, 0, 1].into(),
        tls: false,
    };
    let local = Who::local(&r);
    let mut token = Who::local(&r);
    token.via = Via::Token;
    for cmd in super::http::ADMIN_COMMANDS {
        assert_eq!(super::http::admin_permits(&local, cmd), Ok(()));
        assert_eq!(super::http::admin_permits(&Who::host(""), cmd), Ok(()));
        assert_eq!(
            super::http::admin_permits(&Who::lan_password(&r), cmd),
            Ok(())
        );
        let e = super::http::admin_permits(&token, cmd).unwrap_err();
        assert!(e.contains("not a site token"), "{e}");
    }
    assert_eq!(super::http::admin_permits(&token, "cut"), Ok(()));
    assert_eq!(super::http::admin_permits(&token, "stream_add"), Ok(()));
}

/// Who may run each command, written out: an administrator's (never a site token's, nor a
/// cue's), those no cue runs (the show's own and Planning Center's), and those a cue may. A
/// new command is put here by hand.
#[test]
fn who_may_run_each_command() {
    const ADMIN: &[&str] = &[
        "destination_save",
        "destination_remove",
        "address_whole",
        "pco_login",
        "pco_logout",
    ];
    const NOT_IN_CUES: &[&str] = &[
        "cue_go",
        "cue_back",
        "cue_standby",
        "cue_fire",
        "show_set",
        "cue_add",
        "cue_update",
        "cue_delete",
        "cue_move",
        "show_new",
        "show_load",
        "show_save",
        "show_delete",
        "pco_plans",
        "pco_import",
    ];
    const IN_CUES: &[&str] = &[
        "starter",
        "undo",
        "redo",
        "add_input",
        "list",
        "list_items",
        "media",
        "filters",
        "camera",
        "ptz",
        "virtual_view",
        "slideshow",
        "slide",
        "keep_active",
        "remove_input",
        "rename_input",
        "input_delay",
        "title",
        "title_fields",
        "title_row",
        "title_field_add",
        "title_template",
        "timer",
        "scene_item_sound",
        "scene_items",
        "scene_layer_visible",
        "global_layer",
        "global_layer_remove",
        "scene_snapshot",
        "multiview_layout",
        "multiview",
        "publish_program",
        "compositor_chroma",
        "clock",
        "preview",
        "program",
        "cut",
        "auto",
        "tbar",
        "transition",
        "stinger",
        "ftb",
        "caption",
        "captions",
        "add_mix",
        "remove_mix",
        "mix_program",
        "mix_preview",
        "mix_cut",
        "mix_auto",
        "mix_transition",
        "audio",
        "monitor",
        "monitor_solo",
        "screen",
        "stream_add",
        "format",
        "go_live",
        "iso_add",
        "stream_pause",
        "stream_remove",
        "setup_save",
        "setup_load",
        "setup_delete",
    ];
    let mut told: Vec<&str> = [ADMIN, NOT_IN_CUES, IN_CUES].concat();
    told.sort_unstable();
    let mut names = Command::NAMES.to_vec();
    names.sort_unstable();
    assert_eq!(told, names);
    for cmd in Command::NAMES {
        let admin = crate::show::ADMIN_COMMANDS.contains(cmd);
        assert_eq!(admin, ADMIN.contains(cmd), "{cmd}: an administrator's");
        let cue = crate::show::cue_may_run(cmd);
        assert_eq!(cue.is_ok(), IN_CUES.contains(cmd), "{cmd}: in a cue");
        if let Err(e) = cue {
            assert_eq!(
                e,
                format!("a cue can't run {cmd} (the show's own or an administrator's command)")
            );
        }
    }
    assert_eq!(crate::show::ADMIN_COMMANDS.len(), ADMIN.len());
}

/// The program's transition and a mix's are read alike, a luma's pattern by label too; a
/// kind there isn't is refused by each with what it takes.
#[test]
fn transitions_are_read_alike() {
    let dir = idn_common::testing::TempDir::new("switcher-transitions");
    let svc = small_service(&dir);
    let cmd = |name: &str, v: Value| svc.command(name, &v);
    let wipe =
        cmd("add_input", json!({"colour": "#808080", "label": "Wipe"})).unwrap()["id"].clone();
    let mix = cmd(
        "add_mix",
        json!({"width": 320, "height": 180, "name": "Side"}),
    )
    .unwrap()["id"]
        .clone();
    for body in [
        json!({}),
        json!({"kind": "wipe-left", "soft": 0.2, "duration": 2.0}),
        json!({"kind": "luma", "pattern": wipe, "soft": 3.0, "invert": true, "duration": 0.5}),
    ] {
        cmd("transition", body.clone()).unwrap();
        let mut of_mix = body.clone();
        of_mix["mix"] = mix.clone();
        cmd("mix_transition", of_mix).unwrap();
        let st = svc.state();
        let keys = ["kind", "duration", "soft", "luma"];
        assert!(st["transition"]["kind"].is_string(), "{}", st["transition"]);
        for k in keys {
            assert_eq!(
                st["transition"][k], st["mixes"][0]["transition"][k],
                "{body}: {k}"
            );
        }
    }
    let no = json!({"kind": "swirl", "mix": mix});
    let e = cmd("transition", no.clone()).unwrap_err();
    assert!(e.contains("stinger-1…8"), "{e}");
    let e = cmd("mix_transition", no).unwrap_err();
    assert_eq!(e, "kind: cut, mix, fade, wipe-…, luma");
    svc.close(Duration::from_secs(1));
}

/// Undo covers the setup's edits and nothing of the live show (§S.28), as each command's
/// entry in the table says (one list of names apart from the table before).
#[test]
fn undo_covers_the_setups_edits() {
    let names: Vec<&str> = super::commands::undoable_names().collect();
    for n in [
        "add_input",
        "remove_input",
        "rename_input",
        "title",
        "scene_items",
        "global_layer",
        "filters",
        "show_set",
        "cue_add",
        "cue_update",
        "cue_delete",
        "cue_move",
    ] {
        assert!(names.contains(&n), "{n}");
    }
    for n in [
        "cut",
        "auto",
        "program",
        "preview",
        "transition",
        "scene_layer_visible",
    ] {
        assert!(!names.contains(&n), "{n}");
    }
    assert_eq!(names.len(), 12);
}

/// The long poll's look at the streams and media players: taken at most every
/// `EVERY`, shared by every client asking meanwhile; its count moves only when what is
/// seen changes.
#[test]
fn the_outside_look_is_shared_and_counts_changes() {
    use std::cell::Cell;
    let look = super::http::OutsideLook::default();
    let every = super::http::OutsideLook::EVERY;
    let looks = Cell::new(0u32);
    let position = Cell::new(0u64);
    let seen = || {
        looks.set(looks.get() + 1);
        (json!([]), json!([{"id": 1, "position": position.get()}]))
    };
    let t0 = Instant::now();
    // The first look; then, within `EVERY`, the same count without a look, however many
    // clients ask.
    assert_eq!(look.version(t0, seen), 0);
    for _ in 0..10 {
        assert_eq!(look.version(t0 + every / 2, seen), 0);
    }
    assert_eq!(looks.get(), 1);
    // Looked at again once it is older: nothing changed, the same count.
    assert_eq!(look.version(t0 + every, seen), 0);
    assert_eq!(looks.get(), 2);
    // A file plays on: the next look counts it, once.
    position.set(1);
    assert_eq!(look.version(t0 + every + every / 2, seen), 0);
    assert_eq!(look.version(t0 + every * 2, seen), 1);
    assert_eq!(look.version(t0 + every * 2, seen), 1);
    assert_eq!(look.version(t0 + every * 3, seen), 1);
    assert_eq!(looks.get(), 4);
}

/// A recording as the gateway reports it, live and well.
#[cfg(feature = "ffmpeg")]
fn a_recording() -> idn_ffmpeg::gateway::DestinationStatus {
    idn_ffmpeg::gateway::DestinationStatus {
        id: 1,
        target: "/recordings/program.mp4".into(),
        state: idn_ffmpeg::gateway::State::Live,
        bytes: 1_000_000,
        reconnects: 0,
        dropped: 0,
        disk_cuts: 0,
        skipped_pictures: 0,
        skipping: false,
        paused: false,
        adaptive: false,
        target_kbps: 6000,
        video_kbps: 6000,
        sent_kbps: 6000,
        lag_ms: 0,
        via: None,
    }
}

/// No encoder isn't a connection made again, and a disk that couldn't keep up is said for
/// as long as the recording runs.
#[cfg(feature = "ffmpeg")]
#[test]
fn a_recordings_health_says_what_is_wrong() {
    use idn_ffmpeg::gateway::State;
    let of = |change: fn(&mut idn_ffmpeg::gateway::DestinationStatus)| {
        let mut d = a_recording();
        change(&mut d);
        health(&d)
    };
    assert_eq!(of(|_| ()), ("ok", String::new()));
    assert_eq!(
        of(|d| d.state = State::Retrying("no encoder".into())),
        ("error", "Retrying (no encoder)".to_owned())
    );
    assert_eq!(
        of(|d| d.state = State::Retrying("refused".into())),
        ("error", "reconnecting (refused)".to_owned())
    );
    let (level, why) = of(|d| d.disk_cuts = 2);
    assert_eq!(level, "warning");
    assert!(why.contains("disk") && why.contains('2'), "{why}");
    // Nothing written at all is worse.
    let (level, _) = of(|d| (d.disk_cuts, d.sent_kbps) = (2, 0));
    assert_eq!(level, "error");
}

/// A stream's size is one every encoder takes: even, and not a few pixels.
#[test]
fn a_stream_size_an_encoder_cant_take_is_refused() {
    let of = |s: &str| stream_size(&json!({"size": s}));
    assert_eq!(of("1280x720"), Ok(Some((1280, 720))));
    assert_eq!(of("64x64"), Ok(Some((64, 64))));
    assert_eq!(stream_size(&json!({})), Ok(None));
    for bad in [
        "31x17", "62x64", "1280x32", "1281x720", "1280x721", "9000x720", "big",
    ] {
        let e = of(bad).unwrap_err();
        assert!(e.contains("even number from 64"), "{bad}: {e}");
    }
}

/// Two services in one process: each has its own folder, for its files and what it shows of
/// them.
#[test]
fn two_services_each_have_their_own_folder() {
    let (a_dir, b_dir) = (
        idn_common::testing::TempDir::new("switcher-two-a"),
        idn_common::testing::TempDir::new("switcher-two-b"),
    );
    let (a, b) = (small_service(&a_dir), small_service(&b_dir));
    assert_eq!(
        (a.dir(), b.dir()),
        (a_dir.to_path_buf(), b_dir.to_path_buf())
    );
    let timer = |svc: &Service, name: &str| {
        svc.command(
            "timer",
            &json!({"name": name, "action": "set", "mode": "up"}),
        )
        .unwrap();
    };
    timer(&a, "First");
    timer(&b, "Second");
    a.command("setup_save", &json!({"name": "Mine"})).unwrap();
    let names = |svc: &Service| svc.store.list(TIMERS_FILE).unwrap()[0]["name"].clone();
    assert_eq!((names(&a), names(&b)), (json!("First"), json!("Second")));
    let setups = |svc: &Service| svc.state()["setups"]["list"].clone();
    assert_eq!((setups(&a), setups(&b)), (json!(["Mine"]), json!([])));
    a.close(Duration::from_secs(1));
    b.close(Duration::from_secs(1));
}

/// A file that can't be saved is among the problems until it is.
#[test]
fn a_save_that_fails_is_a_problem_until_one_works() {
    let dir = idn_common::testing::TempDir::new("switcher-save-fails");
    let svc = small_service(&dir);
    // (A folder in the file's place, not empty: nothing can take its name.)
    std::fs::create_dir_all(dir.join(TIMERS_FILE).join("in-the-way")).unwrap();
    let set = |name: &str| {
        let v = json!({"name": name, "action": "set", "mode": "up"});
        svc.command("timer", &v).unwrap();
        let st = svc.state();
        let problems = st["problems"].as_array().unwrap().iter();
        problems
            .filter(|p| p["problem"] == "state_not_saved")
            .map(|p| p["file"].clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(set("One"), [TIMERS_FILE]);
    assert_eq!(set("Two"), [TIMERS_FILE]);
    std::fs::remove_dir_all(dir.join(TIMERS_FILE)).unwrap();
    assert!(set("Three").is_empty());
    assert_eq!(svc.store.list(TIMERS_FILE).unwrap().len(), 3);
    svc.close(Duration::from_secs(1));
}

/// The state shows what the files have now, whichever command wrote them.
#[test]
fn the_state_follows_the_saved_files() {
    let dir = idn_common::testing::TempDir::new("switcher-state-files");
    let svc = small_service(&dir);
    let cmd = |name: &str, v: Value| svc.command(name, &v).unwrap();
    let shown = || {
        let st = svc.state();
        json!([
            st["setups"]["list"],
            st["setups"]["current"],
            st["show"]["saved"],
            st["destinations"].as_array().unwrap().len()
        ])
    };
    assert_eq!(shown(), json!([[], null, [], 0]));
    cmd("setup_save", json!({"name": "Sunday"}));
    cmd("show_save", json!({"name": "Early"}));
    let body = json!({"url": "rtmp://h/live/key"});
    let id = cmd("destination_save", json!({"name": "Church", "body": body}))["id"].clone();
    assert_eq!(shown(), json!([["Sunday"], "Sunday", ["Early"], 1]));
    cmd("setup_delete", json!({"name": "Sunday"}));
    cmd("show_delete", json!({"name": "Early"}));
    cmd("destination_remove", json!({"id": id}));
    assert_eq!(shown(), json!([[], "Sunday", [], 0]));
    // The show's version: of the show as it is.
    let version = |svc: &Service| svc.state()["show"]["version"].clone();
    let was = version(&svc);
    cmd("cue_add", json!({}));
    assert_ne!(version(&svc), was);
    let now = svc.show.lock_ok().show.version();
    assert_eq!(version(&svc), json!(now));
    svc.close(Duration::from_secs(1));
}

/// A setup's load answers each part that isn't here as it was saved, and whether it may
/// still come; a whole one, nothing.
#[test]
fn a_setups_load_answers_what_is_missing() {
    let dir = idn_common::testing::TempDir::new("switcher-setup-missing");
    let layer =
        |uid: &str| json!({"id": 1, "source": {"input": uid}, "rect": [0.0, 0.0, 1.0, 1.0]});
    let red = json!({"uid": "red", "label": "Red", "colour": "#ff0000"});
    let whole = json!({"name": "Whole", "files": {
        SOURCES_FILE: [red],
        SCENES_FILE: [{"uid": "one", "label": "One", "items": [layer("red")]}],
        TIMERS_FILE: [{"name": "Start", "mode": "up"}],
    }});
    let part = json!({"name": "Part", "files": {
        SOURCES_FILE: [red, saved_folder("late")],
        SCENES_FILE: [{"uid": "one", "label": "One", "items": [layer("gone")]}],
        MIXES_FILE: [{"name": "Tiny", "width": 1, "height": 1}],
        TIMERS_FILE: [{"name": "a:b", "mode": "up"}],
        FILTERS_FILE: {"red": [{"type": "lut", "file": dir.join("nope.cube")}]},
    }});
    std::fs::create_dir_all(dir.join(SETUPS_DIR)).unwrap();
    for (name, setup) in [("Whole.json", whole), ("Part.json", part)] {
        std::fs::write(dir.join(SETUPS_DIR).join(name), setup.to_string()).unwrap();
    }
    let svc = small_service(&dir);
    let load = |name: &str| svc.command("setup_load", &json!({"name": name})).unwrap();
    assert_eq!(load("Whole"), json!({"missing": []}));
    let answer = load("Part");
    let missing = answer["missing"].as_array().unwrap();
    for (part, name, waiting) in [
        ("input", "late", true),
        ("scene", "One", true),
        ("mix", "Tiny", false),
        ("timer", "a:b", false),
    ] {
        let found = missing.iter().find(|m| m["part"] == part);
        let found = found.unwrap_or_else(|| panic!("no {part}: {answer}"));
        assert_eq!(found["name"], name);
        assert_eq!(found["waiting"], waiting, "{found}");
        assert!(!found["error"].as_str().unwrap().is_empty());
    }
    // (Its filter is given on a thread: in the answer, or a problem soon after.)
    let noted = || {
        let st = svc.state();
        let mut problems = st["problems"].as_array().unwrap().iter();
        problems.any(|p| p["problem"] == "setting_not_restored" && p["label"] == "Red")
    };
    let end = Instant::now() + Duration::from_secs(20);
    while !noted() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(noted());
    assert_eq!(load("Whole"), json!({"missing": []}));
    svc.close(Duration::from_secs(1));
}

/// A setup saved has the filters just set, and no longer those just cleared, without a
/// wait for the thread that keeps them.
#[test]
fn a_setup_saved_has_the_settings_just_made() {
    let dir = idn_common::testing::TempDir::new("switcher-setup-flush");
    let svc = small_service(&dir);
    let cmd = |name: &str, v: Value| svc.command(name, &v).unwrap();
    let id = cmd("add_input", json!({"label": "Red", "colour": "#ff0000"}))["id"].clone();
    let uid = svc.sw.uid_of(id.as_u64().unwrap() as u32).unwrap();
    for k in 0..5 {
        for filters in [json!([{"type": "correct"}]), json!([])] {
            cmd("filters", json!({"id": id, "filters": filters}));
            cmd("setup_save", json!({"name": "Now"}));
            let setup: Value = svc.store.load("setups/Now.json").unwrap();
            let kept = &setup["files"][FILTERS_FILE][uid.as_str()];
            assert_eq!(
                kept.as_array().map_or(0, Vec::len),
                filters.as_array().unwrap().len(),
                "{k}: {setup}"
            );
        }
    }
    svc.close(Duration::from_secs(1));
}

/// A setup not to be read whole isn't saved in part: a file of it that is there but can't be
/// read is the answer, and the setup saved before under that name stays.
#[test]
fn a_setup_is_not_saved_without_a_file_that_cannot_be_read() {
    let dir = idn_common::testing::TempDir::new("switcher-setup-unread");
    let svc = small_service(&dir);
    let save = || svc.command("setup_save", &json!({"name": "Now"}));
    save().unwrap();
    let setup = dir.join(SETUPS_DIR).join("Now.json");
    let before = std::fs::read(&setup).unwrap();
    // (A folder in the file's place, not empty: neither written nor read.)
    let _ = std::fs::remove_file(dir.join(SCENES_FILE));
    std::fs::create_dir_all(dir.join(SCENES_FILE).join("in-the-way")).unwrap();
    let e = save().unwrap_err();
    assert!(e.contains(SCENES_FILE), "{e}");
    assert_eq!(std::fs::read(&setup).unwrap(), before);
    std::fs::remove_dir_all(dir.join(SCENES_FILE)).unwrap();
    save().unwrap();
    svc.close(Duration::from_secs(1));
}

/// Loading a setup without a control for a camera that stays takes the control away, and
/// says nothing of the inputs that can't have one of the settings.
#[test]
fn a_setup_without_a_cameras_control_clears_it() {
    let dir = idn_common::testing::TempDir::new("switcher-setup-camera");
    let svc = small_service(&dir);
    let cmd = |name: &str, v: Value| svc.command(name, &v).unwrap();
    let add = |label: &str| cmd("add_input", json!({"label": label, "colour": "#ff0000"}));
    let id = add("Cam")["id"].clone();
    add("Other");
    cmd("setup_save", json!({"name": "Plain"}));
    let control = json!({"visca": "udp", "address": "127.0.0.1:9"});
    cmd("camera", json!({"id": id, "control": control}));
    let camera = || {
        let st = svc.sw.state();
        let mut inputs = st["inputs"].as_array().unwrap().iter();
        inputs.find(|i| i["id"] == id).unwrap()["camera"].clone()
    };
    assert!(!camera().is_null());
    let answer = cmd("setup_load", json!({"name": "Plain"}));
    assert_eq!(answer, json!({"missing": []}));
    // (Given and cleared on threads, a moment after.)
    let end = Duration::from_secs(20);
    assert!(idn_common::testing::wait_until(end, || camera().is_null()));
    let kept = || svc.store.load::<Value>(CAMERAS_FILE);
    let empty = || kept().is_none_or(|v| v == json!({}));
    assert!(idn_common::testing::wait_until(end, empty));
    assert!(svc.unapplied.lock_ok().is_empty());
    svc.close(Duration::from_secs(1));
}

/// A change made just before the close is in the files when it returns: the inputs'
/// settings and the mixes.
#[test]
fn a_change_just_before_the_close_is_saved() {
    let dir = idn_common::testing::TempDir::new("switcher-close-saves");
    let svc = small_service(&dir);
    let cmd = |name: &str, v: Value| svc.command(name, &v).unwrap();
    let id = cmd("add_input", json!({"label": "Red", "colour": "#ff0000"}))["id"].clone();
    let uid = svc.sw.uid_of(id.as_u64().unwrap() as u32).unwrap();
    for k in 1..=4 {
        cmd("input_delay", json!({"id": id, "sound_ms": k * 10}));
        svc.sw.add_mix(&format!("Mix {k}"), 320, 180).unwrap();
        svc.close(Duration::from_secs(1));
        let delays: Value = svc.store.load(AUDIO_OFFSETS_FILE).unwrap();
        assert_eq!(delays[uid.as_str()]["sound_ms"], k * 10, "{delays}");
        assert_eq!(svc.store.list(MIXES_FILE).unwrap().len(), k as usize);
    }
}
