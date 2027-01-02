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
pub(super) fn small_service(dir: &std::path::Path) -> Arc<Service> {
    small_service_waiting(dir, SwitcherConfig::default().stop_wait)
}

/// As [`small_service`], its stop waiting `stop_wait` for the engine's end.
fn small_service_waiting(dir: &std::path::Path, stop_wait: Duration) -> Arc<Service> {
    Service::start(small_config(dir, stop_wait)).unwrap()
}

/// How they are started.
fn small_config(dir: &std::path::Path, stop_wait: Duration) -> ServiceConfig {
    ServiceConfig {
        no_node: true,
        switcher: SwitcherConfig {
            name: "RetryTest".into(),
            stop_wait,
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
        clips_in_process: true,
        ..Default::default()
    }
}

/// The saved inputs that couldn't be made tried again now, as their thread does.
/// (Each on its own thread: waited for here, but for those at an address.)
fn retry(svc: &Arc<Service>) {
    let ids: Vec<u32> = {
        let all = svc.unrestored.lock_ok();
        let here = all.iter().filter(|u| !MediaFiles::opens_address(&u.saved));
        here.map(|u| u.id).collect()
    };
    Service::retry_unrestored(&Arc::downgrade(svc));
    let trying = &svc.media.files.trying;
    idn_common::testing::wait_until(Duration::from_secs(10), || {
        !ids.iter().any(|id| trying.has(id))
    });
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

/// How the program is mixed: what is asked for is said in the state and kept for the next
/// start, where what the host gives wins over it; what can't be is refused, and nothing of it
/// taken. Without a GPU the mix stays on the coded samples, and says why.
#[test]
fn the_mixing_setting_is_kept_and_said() {
    let dir = idn_common::testing::TempDir::new("switcher-mixing");
    let svc = small_service(&dir);
    let said = |svc: &Service| svc.state()["mixing"].clone();
    let m = said(&svc);
    assert_eq!(
        (&m["setting"], &m["mode"]),
        (&json!("auto"), &json!("coded"))
    );
    assert_eq!((&m["knee"], &m["peak_nits"]), (&json!(1.0), &json!(1000.0)));
    assert!(
        m["why"].as_str().is_some_and(|w| w.contains("the CPU")),
        "{m}"
    );
    assert!(m["waiting"].is_null() && m["trial_ms"].is_null(), "{m}");
    let set = |v: Value| svc.command("compositor_mixing", &v);
    set(json!({"setting": "linear", "knee": 0.75, "peak_nits": 4000.0})).unwrap();
    for bad in [
        json!({"setting": "light"}),
        json!({"setting": 1}),
        json!({"setting": "coded", "knee": 2.0}),
        json!({"peak_nits": 100.0}),
    ] {
        assert!(set(bad.clone()).is_err(), "{bad}");
    }
    let m = said(&svc);
    assert_eq!(
        (&m["setting"], &m["mode"]),
        (&json!("linear"), &json!("coded"))
    );
    assert_eq!(
        (&m["knee"], &m["peak_nits"]),
        (&json!(0.75), &json!(4000.0))
    );
    svc.close(Duration::from_secs(1));
    drop(svc);
    // The next start has it before its engine does.
    let svc = small_service(&dir);
    let m = said(&svc);
    assert_eq!(
        (&m["setting"], &m["knee"]),
        (&json!("linear"), &json!(0.75))
    );
    svc.close(Duration::from_secs(1));
    drop(svc);
    let svc = Service::start(ServiceConfig {
        mixing: Some(crate::mixing::MixingSetting::Coded),
        ..small_config(&dir, SwitcherConfig::default().stop_wait)
    })
    .unwrap();
    let m = said(&svc);
    assert_eq!((&m["setting"], &m["knee"]), (&json!("coded"), &json!(0.75)));
    svc.close(Duration::from_secs(1));
}

/// Every save of what the folder keeps waits for the one under way: none writes an older
/// look over a newer one.
#[test]
fn saves_wait_for_the_one_under_way() {
    let dir = idn_common::testing::TempDir::new("switcher-saves");
    let svc = small_service(&dir);
    type Save = (&'static str, fn(&Service));
    let saves: [Save; 12] = [
        ("multiview", Service::save_multiview),
        ("mixes", Service::save_mixes),
        ("sources", Service::save_sources),
        ("screens", Service::save_screens),
        ("monitor", Service::save_monitor),
        ("chroma", Service::save_chroma),
        ("mixing", Service::save_mixing),
        ("clock", Service::save_clock),
        ("delay memory", Service::save_delay_memory),
        ("network", Service::save_network),
        ("recordings", Service::save_recordings),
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

/// A stopped service has ended: its engine too, which the threads that save its settings
/// keep for a moment at a time (a drop alone returned with the outputs still on the
/// network). What was set just before is there at the next start, at once.
#[test]
fn a_stopped_service_has_ended() {
    let dir = idn_common::testing::TempDir::new("switcher-stop");
    for k in 1..=3usize {
        let svc = small_service_waiting(&dir, Duration::from_secs(60));
        assert_eq!(svc.sw.state()["mixes"].as_array().unwrap().len(), k - 1);
        svc.sw.add_mix(&format!("Mix {k}"), 320, 180).unwrap();
        let (engine, end) = (Arc::downgrade(&svc.sw), svc.sw.end());
        let service = Arc::downgrade(&svc);
        assert!(!end.ended());
        assert!(svc.stop(Duration::from_secs(1)), "ended in its time");
        assert!(end.ended());
        assert_eq!((service.strong_count(), engine.strong_count()), (0, 0));
    }
}

/// A stop waits no longer than it may: here the program still holds the engine, which ends
/// once that is let go.
#[test]
fn a_stop_is_waited_for_a_limited_time() {
    let dir = idn_common::testing::TempDir::new("switcher-stop-limit");
    let svc = small_service_waiting(&dir, Duration::from_millis(50));
    let (held, end) = (svc.sw.clone(), svc.sw.end());
    assert!(!svc.stop(Duration::from_millis(50)), "still held");
    assert!(!end.ended());
    drop(held);
    assert!(end.wait(Duration::from_secs(60)), "ended once let go");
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

/// A file input at an address this side listens at is there at once, waiting for its sender,
/// which is no problem; removed, the wait ends and the port is free; put back by an undo it
/// waits again, and its sender has it made in its place. (`add_input` answered only when a
/// sender had come, and nothing ended the wait.)
#[cfg(feature = "ffmpeg")]
#[test]
fn an_input_waits_for_its_sender_in_its_place() {
    use idn_common::testing::wait_until;
    use std::io::Write as _;
    let dir = idn_common::testing::TempDir::new("switcher-waits-for-sender");
    let svc = small_service(&dir);
    let port = idn_common::testing::test_port();
    let url = format!("tcp://127.0.0.1:{port}?listen=1");
    let add = json!({"file": url, "label": "Clip"});
    let within = Duration::from_secs(10);
    // The port is taken: refused, and nothing is left of it.
    let taken = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
    svc.command("add_input", &add)
        .expect_err("the port is taken");
    assert!(svc.unrestored.lock_ok().is_empty());
    drop(taken);
    let start = Instant::now();
    let id = svc.command("add_input", &add).unwrap()["id"].clone();
    assert!(start.elapsed() < within, "{:?}", start.elapsed());
    let source = || {
        let st = svc.state();
        let mut inputs = st["inputs"].as_array().unwrap().iter();
        inputs
            .find(|i| i["label"] == "Clip")
            .map(|i| i["source"].clone())
    };
    assert_eq!(source(), Some(json!({"waiting": WAITS_FOR_SENDER})));
    assert!(svc.unrestored_problems().is_empty());
    // Listened at: nobody else has the port. Removed: free again.
    let bind = || std::net::TcpListener::bind(("127.0.0.1", port));
    assert!(bind().is_err());
    svc.command("remove_input", &json!({"id": id})).unwrap();
    assert!(wait_until(within, || bind().is_ok()), "still listened at");
    assert_eq!(source(), None);
    // Back by an undo: it waits again, and its sender comes.
    svc.command("undo", &json!({})).unwrap();
    assert_eq!(source(), Some(json!({"waiting": WAITS_FOR_SENDER})));
    let size = 96_000u32;
    let mut wav = b"RIFF".to_vec();
    wav.extend_from_slice(&(36 + size).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    // (16 bytes of format: PCM, mono, 48 kHz, 96 000 bytes a second, 2 a sample, 16 bits.)
    for v in [16u32, 1 | 1 << 16, 48_000, 96_000, 2 | 16 << 16] {
        wav.extend_from_slice(&v.to_le_bytes());
    }
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&size.to_le_bytes());
    wav.resize(wav.len() + size as usize, 0);
    let mut sender = None;
    wait_until(within, || {
        sender = std::net::TcpStream::connect(("127.0.0.1", port)).ok();
        sender.is_some()
    });
    // (Closed after it: the clip's end.)
    sender.expect("not listened at").write_all(&wav).unwrap();
    assert!(wait_until(within, || svc.unrestored.lock_ok().is_empty()));
    let made = source().expect("gone");
    assert!(made["waiting"].is_null(), "{made}");
    svc.close(Duration::from_secs(1));
}

/// A new input whose file isn't opened in time (its server takes the connection and never
/// answers; a share whose server is gone does the same) holds up neither its command nor the
/// next: it has its id and its place, says what it waits for, and comes in there once the
/// server answers.
#[cfg(feature = "ffmpeg")]
#[test]
fn a_new_input_whose_file_doesnt_open_in_time_waits_in_its_place() {
    use idn_common::testing::wait_until;
    let dir = idn_common::testing::TempDir::new("switcher-open-wait");
    let svc = Service::start(ServiceConfig {
        open_wait: Some(Duration::from_millis(100)),
        ..small_config(&dir, SwitcherConfig::default().stop_wait)
    })
    .unwrap();
    let (server, url) = silent_server("a.jpg");
    let begun = Instant::now();
    let added = svc.command("add_input", &json!({"file": url})).unwrap();
    assert!(
        begun.elapsed() < Duration::from_secs(8),
        "{:?}",
        begun.elapsed()
    );
    assert_eq!(added["waiting"], NOT_ANSWERED);
    let source = || {
        let st = svc.state();
        let mut inputs = st["inputs"].as_array().unwrap().iter();
        let input = inputs.find(|i| i["id"] == added["id"]).expect("no input");
        assert_eq!(input["label"], stream_label(&url));
        input["source"].clone()
    };
    assert_eq!(source(), json!({"waiting": NOT_ANSWERED}));
    svc.command("add_input", &json!({"colour": "#ff0000"}))
        .unwrap();
    // Kept with the setup meanwhile, and it comes in at the same id.
    let kept = svc.store.list(SOURCES_FILE).unwrap_or_default();
    assert_eq!(kept[0]["file"], url);
    answer(server, Frame::solid(64, 36, Ycc(120, 128, 128)).jpeg(90));
    assert!(wait_until(Duration::from_secs(60), || {
        retry(&svc);
        svc.unrestored.lock_ok().is_empty()
    }));
    assert!(source()["waiting"].is_null());
    svc.close(Duration::from_secs(1));
}

/// A title whose picture doesn't answer in time holds up no command: a new one has its place
/// and waits there, one on air keeps its layers and is changed once the picture is there, a
/// field set meanwhile kept.
#[cfg(feature = "ffmpeg")]
#[test]
fn a_title_whose_picture_doesnt_answer_in_time_changes_later() {
    use idn_common::testing::wait_until;
    let dir = idn_common::testing::TempDir::new("switcher-title-wait");
    let svc = Service::start(ServiceConfig {
        open_wait: Some(Duration::from_millis(100)),
        ..small_config(&dir, SwitcherConfig::default().stop_wait)
    })
    .unwrap();
    let (server, url) = silent_server("a.jpg");
    let plain = json!({"layers": [], "fields": {"name": "before"}});
    let add = json!({"label": "Name", "title": plain});
    let id = svc.command("add_input", &add).unwrap()["id"].clone();
    let number = id.as_u64().unwrap() as u32;
    let with_logo = json!({"id": id, "layers": [{"type": "picture", "file": url}],
        "fields": {"name": "before"}});
    let begun = Instant::now();
    let said = svc.command("title", &with_logo).unwrap();
    assert_eq!(said, json!({"waiting": NOT_ANSWERED}));
    let new = json!({"label": "Logo", "title": {"layers": with_logo["layers"]}});
    let added = svc.command("add_input", &new).unwrap();
    assert_eq!(added["waiting"], NOT_ANSWERED);
    assert!(
        begun.elapsed() < Duration::from_secs(8),
        "{:?}",
        begun.elapsed()
    );
    let set = json!({"id": id, "fields": {"name": "after"}});
    svc.command("title_fields", &set).unwrap();
    assert_eq!(svc.sw.title_to_keep(number)["layers"], json!([]));
    answer(server, Frame::solid(64, 36, Ycc(120, 128, 128)).jpeg(90));
    let changed = wait_until(Duration::from_secs(60), || {
        svc.sw.title_to_keep(number)["layers"][0]["file"] == url
    });
    assert!(changed, "{}", svc.sw.title_to_keep(number));
    assert_eq!(svc.sw.title_to_keep(number)["fields"]["name"], "after");
    assert!(wait_until(Duration::from_secs(60), || {
        retry(&svc);
        svc.unrestored.lock_ok().is_empty()
    }));
    // Not a title: refused at once, with nothing read.
    let colour = svc
        .command("add_input", &json!({"colour": "#ff0000"}))
        .unwrap();
    let wrong = json!({"id": colour["id"], "layers": with_logo["layers"]});
    assert!(svc.command("title", &wrong).is_err());
    svc.close(Duration::from_secs(1));
}

/// Work on a disk that hangs is given up at the limit and told so; work that ends in time
/// gives what it found.
#[test]
fn what_waits_for_a_disk_is_waited_for_so_long_only() {
    let dir = idn_common::testing::TempDir::new("switcher-within");
    let svc = small_service(&dir);
    let files = &svc.media.files;
    let long = Duration::from_secs(60);
    assert_eq!(files.within(long, |_, _| Ok(1)), Some(Ok(1)));
    let (go, wait) = std::sync::mpsc::channel::<()>();
    let (told, tells) = std::sync::mpsc::channel();
    let given = files.within(Duration::from_millis(1), move |_, gone| {
        let _ = wait.recv();
        let _ = told.send(gone());
        Ok(2)
    });
    assert_eq!(given, None);
    drop(go);
    assert_eq!(tells.recv_timeout(long), Ok(true));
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
        "input_fields",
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
        "compositor_mixing",
        "clock",
        "delay_memory",
        "mdns_fallback",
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
        "last_stage",
        "monitor",
        "monitor_solo",
        "screen",
        "stream_add",
        "format",
        "go_live",
        "iso_add",
        "recordings",
        "stream_pause",
        "stream_remove",
        "start_again_cancel",
        "put_back",
        "put_back_cancel",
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
    let e = cmd("transition", json!({"kind": "swirl"})).unwrap_err();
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
        "global_layer_remove",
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
    assert_eq!(names.len(), 13);
}

/// The state's version is the count the long poll compares with, the streams' changes in it
/// (without them every poll was answered at once after the first stream or recording).
#[test]
fn the_states_version_is_the_long_polls() {
    let dir = idn_common::testing::TempDir::new("switcher-version");
    let svc = small_service(&dir);
    *svc.streams.version.lock_ok() += 1000;
    let before = svc.quick_version();
    let said = svc.state()["version"].as_u64().unwrap();
    let after = svc.quick_version();
    assert!(before >= 1000, "{before}");
    assert!((before..=after).contains(&said), "{before} {said} {after}");
    svc.close(Duration::from_secs(1));
}

/// `audio` takes null for `net_wait` and `net_wait_ms` as the desk does: unchanged, alone,
/// beside the other one and with the source.
#[test]
fn a_null_wait_for_the_network_is_unchanged() {
    let dir = idn_common::testing::TempDir::new("switcher-net-wait-null");
    let svc = small_service(&dir);
    let wait = |given: Value| {
        svc.command("audio", &given)
            .unwrap_or_else(|e| panic!("{given}: {e}"));
        let audio = svc.state()["audio"].clone();
        (audio["net_wait"].clone(), audio["net_wait_ms"].clone())
    };
    let fixed = (json!("fixed"), json!(40));
    assert_eq!(wait(json!({"net_wait": "fixed", "net_wait_ms": 40})), fixed);
    for nulls in [
        json!({"net_wait": null}),
        json!({"net_wait_ms": null}),
        json!({"net_wait": null, "net_wait_ms": null}),
        json!({"source": "none", "net_wait": null, "net_wait_ms": null}),
    ] {
        assert_eq!(wait(nulls), fixed);
    }
    let ceiling = (json!("ceiling"), json!(40));
    let one = json!({"net_wait": "ceiling", "net_wait_ms": null});
    assert_eq!(wait(one), ceiling);
    let ceiling = (json!("ceiling"), json!(12));
    assert_eq!(wait(json!({"net_wait": null, "net_wait_ms": 12})), ceiling);
    svc.close(Duration::from_secs(1));
}

/// `audio` takes how much of its own way's delay a source is waited for on top, alone and with the
/// source; null is unchanged, and what is no such share is refused and changes nothing.
#[test]
fn the_share_on_top_of_the_sounds_delay_is_set_and_told() {
    let dir = idn_common::testing::TempDir::new("switcher-net-safety");
    let svc = small_service(&dir);
    let told = || svc.state()["audio"]["net_safety_pct"].clone();
    assert_eq!(told(), json!(5));
    for (given, then) in [
        (json!({"net_safety_pct": 0}), 0),
        (json!({"net_safety_pct": 12}), 12),
        (json!({"net_safety_pct": null}), 12),
        (json!({"source": "none", "net_safety_pct": 50}), 50),
    ] {
        svc.command("audio", &given)
            .unwrap_or_else(|e| panic!("{given}: {e}"));
        assert_eq!(told(), json!(then), "{given}");
    }
    for wrong in [json!(51), json!(-1), json!(2.5), json!("5")] {
        let given = json!({"source": "program", "net_safety_pct": wrong});
        assert!(svc.command("audio", &given).is_err(), "{given}");
        assert_eq!(told(), json!(50), "{given}");
        assert_eq!(svc.state()["audio"]["source"], json!("none"), "{given}");
    }
    svc.close(Duration::from_secs(1));
}

/// A new global layer undone, redone and undone again takes itself away, never the input
/// whose number is the layer's; one removed comes back in the scenes it was in, in its place.
#[test]
fn undoing_a_global_layer_leaves_the_inputs_alone() {
    let dir = idn_common::testing::TempDir::new("switcher-global-undo");
    let layer = |id: u32, uid: &str| json!({"id": id, "source": {"input": uid}, "rect": [0.0, 0.0, 1.0, 1.0]});
    std::fs::write(
        dir.join(SOURCES_FILE),
        json!([
            {"uid": "red", "label": "Red", "colour": "#ff0000"},
            {"uid": "blue", "label": "Blue", "colour": "#0000ff"},
        ])
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        dir.join(SCENES_FILE),
        json!([{"uid": "scene", "label": "Scene", "items": [layer(1, "red")]}]).to_string(),
    )
    .unwrap();
    let svc = small_service(&dir);
    let cmd = |name: &str, v: Value| svc.command(name, &v).unwrap();
    let red = svc.sw.input_by_uid("red").unwrap();
    let blue = svc.sw.input_by_uid("blue").unwrap();
    let scene = svc.sw.input_by_uid("scene").unwrap();
    // (The layer's id is an input's too.)
    let made = cmd(
        "global_layer",
        json!({"layer": {"id": red, "name": "Logo", "source": blue}, "add_to_scenes": true}),
    );
    assert_eq!(made["id"], red);
    let globals = || svc.sw.global_layers().len();
    let copies = || -> Vec<Option<u32>> {
        let items = svc.sw.scene(scene).unwrap();
        items.iter().map(|i| i.global).collect()
    };
    assert_eq!((globals(), copies()), (1, vec![None, Some(red)]));
    for _ in 0..2 {
        cmd("undo", json!({}));
        assert_eq!((globals(), copies()), (0, vec![None]));
        assert_eq!(svc.sw.input_by_uid("red"), Some(red));
        cmd("redo", json!({}));
        assert_eq!((globals(), copies()), (1, vec![None, Some(red)]));
    }
    // Below the scene's own layer, then removed and brought back: there again.
    let mut items: Vec<Value> = svc
        .sw
        .scene(scene)
        .unwrap()
        .iter()
        .map(crate::scene::Item::to_json)
        .collect();
    items.reverse();
    cmd("scene_items", json!({"id": scene, "items": items}));
    assert_eq!(copies(), [Some(red), None]);
    cmd("global_layer_remove", json!({"id": red}));
    assert_eq!((globals(), copies()), (0, vec![None]));
    cmd("undo", json!({}));
    assert_eq!((globals(), copies()), (1, vec![Some(red), None]));
    assert_eq!(svc.sw.input_by_uid("red"), Some(red));
    svc.close(Duration::from_secs(1));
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
        encode: 1,
        bytes: 1_000_000,
        reconnects: 0,
        dropped: 0,
        disk_cuts: 0,
        skipped_pictures: 0,
        skipping: false,
        sound_move_us: 0,
        sound_left_out: 0,
        sound_moved: 0,
        paused: false,
        adaptive: false,
        target_kbps: 6000,
        video_kbps: 6000,
        sent_kbps: 6000,
        lag_ms: 0,
        via: None,
        start: None,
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

/// An input's own recording: one whose input is gone says so at every level, one that takes no
/// pictures for now is well, and one whose input has no picture says that nothing is recorded.
#[cfg(feature = "ffmpeg")]
#[test]
fn an_inputs_own_recording_says_when_nothing_feeds_it() {
    use idn_ffmpeg::gateway::State;
    let feed = |ended, no_picture, takes_none| IsoFeed {
        ended,
        no_picture,
        takes_none,
    };
    let mut d = a_recording();
    d.sent_kbps = 0;
    // (At `half`, then at `paused`: with its input, and with it removed.)
    assert_eq!(iso_health(&d, &feed(false, false, false)).0, "error");
    assert_eq!(iso_health(&d, &feed(false, false, true)).0, "ok");
    for takes_none in [false, true] {
        let (level, why) = iso_health(&d, &feed(true, false, takes_none));
        assert_eq!(level, "error");
        assert!(why.contains("nothing to send"), "{why}");
    }
    // Paused by hand: well.
    d.paused = true;
    assert_eq!(iso_health(&d, &feed(true, false, true)).0, "ok");
    // Not begun: its first picture hasn't come.
    let mut d = a_recording();
    (d.state, d.bytes, d.sent_kbps) = (State::Connecting, 0, 0);
    assert_eq!(iso_health(&d, &feed(false, false, false)).0, "ok");
    let (level, why) = iso_health(&d, &feed(false, true, false));
    assert_eq!(level, "warning");
    assert!(why.contains("no picture"), "{why}");
    assert_eq!(iso_health(&d, &feed(true, true, false)).0, "error");
}

/// The recording of an input that has no picture warns that nothing is recorded, until the
/// first one comes; its input removed, it is an error.
#[cfg(feature = "ffmpeg")]
#[test]
fn an_input_without_a_picture_recorded_on_its_own_warns() {
    let dir = idn_common::testing::TempDir::new("switcher-iso-no-picture");
    let svc = small_service(&dir);
    let input = svc.sw.add_input("Desk", Source::Feed).unwrap();
    let file = dir.join(FILES_DIR).join("desk.mkv");
    let body = json!({"input": input, "file": file.to_string_lossy()});
    let added = match svc.command("iso_add", &body) {
        Err(e) if e.contains("encoder on this machine") => {
            idn_common::testing::skip("ffmpeg", e);
            return;
        }
        r => r.unwrap(),
    };
    let health = || {
        let all = streams_shown(&svc);
        let found = all.into_iter().find(|s| s["id"] == added["id"]);
        found.expect("the recording is there")["health"].clone()
    };
    let within = Duration::from_secs(30);
    assert_eq!(health(), "ok", "just begun");
    idn_common::testing::wait_for("the warning", within, || health() == "warning");
    let white = Arc::new(Frame::solid(320, 180, Ycc::WHITE));
    svc.sw.feed(input, white).unwrap();
    idn_common::testing::wait_for("pictures recorded", within, || health() == "ok");
    svc.sw.remove_input(input).unwrap();
    idn_common::testing::wait_for("its input gone", within, || health() == "error");
    svc.close(Duration::from_secs(5));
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

/// An empty media library's folder: its hidden folder tells it from an empty mount point.
fn a_library(name: &str) -> idn_common::testing::TempDir {
    let dir = idn_common::testing::TempDir::new(name);
    std::fs::create_dir(dir.join(idn_library::META_DIR)).unwrap();
    dir
}

/// While the library's disk isn't there nothing is made in its mount point: the recording
/// goes in the switcher's own folder, and one named in the library is refused.
#[cfg(feature = "ffmpeg")]
#[test]
fn nothing_is_recorded_in_an_empty_mount_point() {
    let dir = idn_common::testing::TempDir::new("switcher-rec-away");
    let library = a_library("switcher-rec-away-library");
    let svc = small_service(&dir);
    svc.use_library(Some(library.to_path_buf()));
    std::fs::remove_dir_all(library.join(idn_library::META_DIR)).unwrap();
    std::fs::remove_dir_all(library.join("Recordings")).unwrap();
    let made = svc.streams.new_recording("away.mp4").unwrap();
    assert!(!made.path().starts_with(library.canonicalize().unwrap()));
    drop(made);
    let inside = library.join("Recordings/away.mp4");
    let e = svc
        .streams
        .new_recording(&inside.to_string_lossy())
        .unwrap_err();
    assert_eq!(e, idn_common::code::LIBRARY_AWAY);
    assert_eq!(std::fs::read_dir(library.path()).unwrap().count(), 0);
    svc.close(Duration::from_secs(1));
}

/// A switcher started while the disk of its own recordings folder is away records nothing in
/// the empty mount point; it does once something is put there.
#[cfg(feature = "ffmpeg")]
#[test]
fn a_recordings_disk_away_at_the_start_is_known() {
    use idn_library::recording::DISKS_FILE;
    let (dir, disk) = (
        idn_common::testing::TempDir::new("switcher-disk-away"),
        idn_common::testing::TempDir::new("switcher-disk-away-mount"),
    );
    let takes = disk.join("takes");
    // (As kept while a disk was mounted at `disk`, where none is.)
    let kept = json!({takes.to_str().unwrap(): disk.path().to_str().unwrap()});
    std::fs::write(dir.join(DISKS_FILE), kept.to_string()).unwrap();
    let svc = Service::start(ServiceConfig {
        no_node: true,
        switcher: SwitcherConfig {
            name: "Disk away".into(),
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
        recordings: Some(takes.clone()),
        clips_in_process: true,
        ..Default::default()
    })
    .unwrap();
    let e = svc.streams.new_recording("lost.mp4").unwrap_err();
    assert!(e.contains(idn_common::code::FOLDER_AWAY), "{e}");
    assert!(!takes.exists());
    std::fs::create_dir_all(takes.join("here")).unwrap();
    drop(svc.streams.new_recording("found.mp4").unwrap());
    svc.close(Duration::from_secs(1));
}

/// Recordings go in the library's `Recordings` while there is one and the setting says so,
/// else in the switcher's own folder; the setting is kept.
#[test]
fn recordings_go_in_the_place_set() {
    let dir = idn_common::testing::TempDir::new("switcher-rec-place");
    let library = a_library("switcher-rec-library");
    let svc = small_service(&dir);
    let shown = |svc: &Service| {
        let s = svc.state();
        let of = |k: &str| s[k].as_str().unwrap_or_default().to_owned();
        (of("recordings_place"), of("recordings_dir"))
    };
    // No library here: the own folder, whatever the setting.
    let (place, own) = shown(&svc);
    assert_eq!(place, "library");
    let in_library = library.join("Recordings").to_string_lossy().into_owned();
    assert_ne!(own, in_library);
    svc.use_library(Some(library.to_path_buf()));
    assert_eq!(shown(&svc), ("library".to_owned(), in_library.clone()));
    assert!(library.join("Recordings").is_dir());
    let set = |place: &str| svc.command("recordings", &json!({"recordings_place": place}));
    let answer = json!({"recordings_place": "folder", "recordings_dir": own,
        "recordings": svc.state()["recordings"]});
    assert_eq!(set("folder"), Ok(answer));
    assert_eq!(shown(&svc), ("folder".to_owned(), own.clone()));
    let e = "recordings_place: \"library\" or \"folder\"";
    assert_eq!(set("cloud").unwrap_err(), e);
    let e = svc.command("recordings", &json!({})).unwrap_err();
    assert!(e.starts_with("recordings: give recordings_place"), "{e}");
    // The timecode's base, kept like the place, and set without it.
    let timecode = |svc: &Service| svc.state()["recordings"]["timecode"].clone();
    assert_eq!(timecode(&svc), "time_of_day");
    svc.command("recordings", &json!({"timecode": "utc"}))
        .unwrap();
    svc.command("recordings", &json!({"iso_back_after_s": 45}))
        .unwrap();
    let e = svc.command("recordings", &json!({"iso_back_after_s": 0}));
    assert_eq!(e.unwrap_err(), "iso_back_after_s: 1 to 3600 seconds");
    assert_eq!(svc.state()["recordings"]["own_encoder"], Value::Null);
    let e = svc.command("recordings", &json!({"own_encoder": "yes"}));
    assert_eq!(e.unwrap_err(), "recordings: own_encoder: true or false");
    svc.command("recordings", &json!({"own_encoder": true}))
        .unwrap();
    let both = json!({"recordings_place": "library", "timecode": "drop"});
    assert!(svc.command("recordings", &both).is_err());
    assert_eq!(shown(&svc).0, "folder", "nothing set by a refused command");
    svc.close(Duration::from_secs(1));
    drop(svc);
    let svc = small_service(&dir);
    assert_eq!(shown(&svc).0, "folder");
    let kept = json!({"timecode": "utc", "iso_gives_way": true,
        "iso_gives_way_after_s": 2.0, "iso_back_after_s": 45.0, "own_encoder": true,
        "start_again": true,
        "back_on_air": true});
    assert_eq!(svc.state()["recordings"], kept);
    svc.command("recordings", &json!({"recordings_place": "library"}))
        .unwrap();
    // A library that can't be written in: the own folder, and the state says so.
    let file = dir.join("no-folder");
    std::fs::write(&file, b"x").unwrap();
    svc.use_library(Some(file));
    assert_eq!(svc.streams.learn_library(), None);
    assert_eq!(shown(&svc), ("library".to_owned(), own.clone()));
    // One that can be written in again is named again.
    svc.use_library(Some(library.to_path_buf()));
    assert_eq!(shown(&svc).1, in_library);
    svc.use_library(None);
    assert_eq!(shown(&svc), ("library".to_owned(), own));
    svc.close(Duration::from_secs(1));
}

/// A recording begun in the library is marked as being written until it ends, and one that
/// couldn't start leaves neither file nor mark.
#[cfg(feature = "ffmpeg")]
#[test]
fn a_recording_in_the_library_is_marked_while_written() {
    use idn_library::recording::file_growing;
    let dir = idn_common::testing::TempDir::new("switcher-rec-mark");
    let library = a_library("switcher-rec-mark-library");
    let svc = small_service(&dir);
    svc.use_library(Some(library.to_path_buf()));
    let recordings = library.join("Recordings");
    let made = svc.streams.new_recording("sunday/cam.mp4").unwrap();
    let path = made.path().to_path_buf();
    assert_eq!(
        path,
        recordings.canonicalize().unwrap().join("sunday/cam.mp4")
    );
    assert!(file_growing(&path) && file_growing(&path.with_file_name("cam-2.mp4")));
    drop(made);
    assert!(!path.exists());
    let left = std::fs::read_dir(path.parent().unwrap()).unwrap().count();
    assert_eq!(left, 0, "its mark gone too");
    // One that runs: said in the answer and the list; let go of once it has ended.
    let made = svc.streams.new_recording("sunday/cam.mp4").unwrap();
    let mut reply = json!({"id": 7});
    svc.streams.keep_recording(7, made, &mut reply);
    assert_eq!(reply["place"], "library");
    assert_eq!(reply["file"], json!(path.to_string_lossy()));
    // (No stream or recording has that id: ended, for the watch too.)
    svc.streams.keep_marks(&[]);
    assert!(svc.streams.marks.finish(Duration::from_secs(10)));
    assert!(!file_growing(&path) && path.is_file());
    // Not into the folder of a desk's recording.
    let desk = recordings.join("Desk");
    std::fs::create_dir_all(&desk).unwrap();
    std::fs::write(desk.join("session.json"), b"{}").unwrap();
    let e = svc.streams.new_recording("Desk/cam.mp4").unwrap_err();
    assert!(e.contains("sound desk's recording"), "{e}");
    assert!(!desk.join("cam.mp4").exists());
    svc.close(Duration::from_secs(1));
}

/// The recordings listed and found are those of both places, the library's first.
#[test]
fn recordings_are_found_in_both_places() {
    let dir = idn_common::testing::TempDir::new("switcher-rec-both");
    let library = a_library("switcher-rec-both-library");
    let own = idn_common::testing::TempDir::new("switcher-rec-both-own");
    let svc = Service::start(ServiceConfig {
        no_node: true,
        switcher: SwitcherConfig {
            name: "BothTest".into(),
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
        recordings: Some(own.to_path_buf()),
        clips_in_process: true,
        ..Default::default()
    })
    .unwrap();
    svc.use_library(Some(library.to_path_buf()));
    let recordings = library.join("Recordings");
    std::fs::create_dir_all(recordings.join("Desk")).unwrap();
    for (file, body) in [
        (recordings.join("cam.mp4"), "library"),
        (recordings.join("Desk/session.json"), "{}"),
        (recordings.join("Desk/inside.mp4"), "no"),
        (own.join("cam.mp4"), "own"),
        (own.join("old.MKV"), "old"),
        (own.join("notes.txt"), "no"),
    ] {
        std::fs::write(file, body).unwrap();
    }
    idn_library::recording::mark_file_growing(&recordings.join("cam.mp4")).unwrap();
    let list = svc.recordings();
    let of = |i: usize| {
        let r = &list[i];
        (r["place"].as_str().unwrap(), r["name"].as_str().unwrap())
    };
    assert_eq!(list.len(), 3, "{list:?}");
    assert_eq!(of(0), ("library", "cam.mp4"));
    assert_eq!(
        (&list[0]["growing"], &list[0]["bytes"]),
        (&json!(true), &json!(7))
    );
    let mut rest = [of(1), of(2)];
    rest.sort_unstable();
    assert_eq!(rest, [("folder", "cam.mp4"), ("folder", "old.MKV")]);
    assert_eq!(list[1]["growing"], false);
    let read = |name: &str| svc.recording_file(name).map(|p| std::fs::read(p).unwrap());
    assert_eq!(read("cam.mp4").as_deref(), Some(&b"library"[..]));
    assert_eq!(read("old.MKV").as_deref(), Some(&b"old"[..]));
    assert_eq!(read("../secret.mp4"), None);
    svc.close(Duration::from_secs(1));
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
    // Nor is a setup saved without it.
    let e = svc
        .command("setup_save", &json!({"name": "Now"}))
        .unwrap_err();
    assert!(e.contains(TIMERS_FILE), "{e}");
    std::fs::remove_dir_all(dir.join(TIMERS_FILE)).unwrap();
    // Written again by itself once it can be.
    svc.save_unsaved();
    assert_eq!(svc.store.list(TIMERS_FILE).unwrap().len(), 2);
    assert!(set("Three").is_empty());
    assert_eq!(svc.store.list(TIMERS_FILE).unwrap().len(), 3);
    svc.close(Duration::from_secs(1));
}

/// The monitor's saved sound card that isn't there now is a problem, and stays saved with
/// the volume beside it, until a command sets the card.
#[test]
fn the_monitors_card_away_stays_saved() {
    let dir = idn_common::testing::TempDir::new("switcher-monitor-card");
    let saved = json!({"card": "No Such Card", "volume_db": -6.0, "mute": true});
    std::fs::write(dir.join(MONITOR_FILE), saved.to_string()).unwrap();
    let svc = small_service(&dir);
    let away = || {
        let st = svc.state();
        assert_eq!(st["monitor"]["volume_db"], -6.0, "{}", st["monitor"]);
        let mut problems = st["problems"].as_array().unwrap().iter();
        problems.any(|p| p["problem"] == "sound_card_lost" && p["part"] == "monitor")
    };
    assert!(away());
    svc.command("monitor", &json!({"mute": false})).unwrap();
    let kept = svc.store.value(MONITOR_FILE).unwrap();
    assert_eq!(
        (&kept["card"], &kept["mute"]),
        (&json!("No Such Card"), &json!(false))
    );
    svc.command("monitor", &json!({"card": null})).unwrap();
    assert!(!away());
    assert!(svc.store.value(MONITOR_FILE).unwrap()["card"].is_null());
    svc.close(Duration::from_secs(1));
}

/// A switcher that ended while it loaded a setup says so at its next start, until a setup is
/// saved or loaded.
#[test]
fn a_setup_half_loaded_is_said() {
    let dir = idn_common::testing::TempDir::new("switcher-half-loaded");
    std::fs::write(dir.join(SETUP_LOADING), "Sunday").unwrap();
    let svc = small_service(&dir);
    let said = || {
        let st = svc.state();
        let mut problems = st["problems"].as_array().unwrap().iter();
        problems.any(|p| p["problem"] == "setup_half_loaded" && p["setup"] == "Sunday")
    };
    assert!(said());
    let save = || {
        svc.command("setup_save", &json!({"name": "Now"})).unwrap();
    };
    save();
    assert!(!said());
    svc.command("setup_load", &json!({"name": "Now"})).unwrap();
    assert!(!said() && !dir.join(SETUP_LOADING).exists());
    svc.close(Duration::from_secs(1));
}

/// Going live with a list of destinations that can't be read says that, not that there are
/// none of those names.
#[test]
fn going_live_says_a_list_that_cannot_be_read() {
    let dir = idn_common::testing::TempDir::new("switcher-live-unread");
    // (A folder in the file's place, not empty: neither written nor read.)
    std::fs::create_dir_all(dir.join(destinations::DESTINATIONS_FILE).join("in-the-way")).unwrap();
    let svc = small_service(&dir);
    assert!(svc.command("go_live", &json!({"ids": ["d1"]})).is_err());
    std::fs::remove_dir_all(dir.join(destinations::DESTINATIONS_FILE)).unwrap();
    svc.close(Duration::from_secs(1));
}

/// What a stream command can't do is refused, not passed over: a file beside an address,
/// tracks for a mix's recording, and a pause or removal of what isn't there.
#[cfg(feature = "ffmpeg")]
#[test]
fn stream_commands_refuse_what_they_cannot_do() {
    let dir = idn_common::testing::TempDir::new("switcher-stream-refusals");
    let svc = small_service(&dir);
    for (cmd, body, why) in [
        (
            "stream_add",
            json!({"url": "rtmp://h/live/key", "file": "a.mp4"}),
            "not both",
        ),
        (
            "stream_add",
            json!({"file": "a.mp4", "tracks": [1], "mix": 1}),
            "tracks",
        ),
        (
            "stream_add",
            json!({"file": "a.mp4", "tracks": "1"}),
            "tracks",
        ),
        ("stream_pause", json!({"id": 99}), "no stream 99"),
        ("stream_remove", json!({"id": 99}), "no stream 99"),
    ] {
        let e = svc.command(cmd, &body).unwrap_err();
        assert!(e.contains(why), "{cmd} {body}: {e}");
    }
    svc.close(Duration::from_secs(1));
}

/// A service being closed answers a long poll at once and says its push channels end.
#[test]
fn a_close_ends_the_waits() {
    use idn_web::engine::Engine as _;
    let dir = idn_common::testing::TempDir::new("switcher-close-waits");
    let svc = small_service(&dir);
    assert!(!svc.closing());
    svc.close(Duration::from_secs(1));
    assert!(svc.closing());
    let begun = Instant::now();
    svc.wait_change(u64::MAX, Duration::from_secs(60));
    assert!(begun.elapsed() < Duration::from_secs(30));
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

/// Waits up to 20 s for `done`.
fn wait_for(what: &str, done: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < end, "{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A thread of the service that panics is started again, and is a problem and an event until
/// it did its work; one that panics every time ends with the service.
#[test]
fn a_thread_that_panics_is_started_again_and_said() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let dir = idn_common::testing::TempDir::new("switcher-threads");
    let svc = small_service(&dir);
    let works = Arc::new(AtomicBool::new(false));
    let (w, mut first) = (works.clone(), true);
    svc.keep_thread(
        "test-once",
        "once",
        "the test's thread",
        move |service, rounds| {
            if std::mem::take(&mut first) {
                panic!("a bug in the test's thread");
            }
            while service.strong_count() > 0 {
                if w.load(Ordering::Relaxed) {
                    rounds.done();
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        },
    )
    .unwrap();
    let said = || {
        let st = svc.state();
        let mut all = st["problems"].as_array().into_iter().flatten();
        all.any(|p| p["problem"] == "thread_failed" && p["part"] == "once")
    };
    let events = || {
        let all = svc.events.newest(100).into_iter();
        all.filter(|e| e["event"] == "thread_failed" && e["part"] == "once")
            .count()
    };
    wait_for("a problem", said);
    wait_for("an event", || events() == 1);
    works.store(true, Ordering::Relaxed);
    wait_for("the problem over", || !said());
    wait_for("the event of its end", || events() == 2);

    let held = Arc::new(());
    let h = held.clone();
    svc.keep_thread(
        "test-always",
        "always",
        "the test's other thread",
        move |_, _| {
            let _held = &h;
            panic!("every time");
        },
    )
    .unwrap();
    wait_for("its problem", || {
        svc.failed_threads().iter().any(|p| p["part"] == "always")
    });
    svc.close(Duration::from_secs(1));
    drop(svc);
    wait_for("the thread's end", || Arc::strong_count(&held) == 1);
}

/// A command with a field it doesn't have, or one of another kind, does nothing; a cue's
/// input by label reaches the field the command has for it.
#[test]
fn a_command_with_a_wrong_field_is_refused() {
    let dir = idn_common::testing::TempDir::new("switcher-fields");
    let svc = small_service(&dir);
    let cam = json!({"colour": "#808080", "label": "Cam"});
    let id = svc.command("add_input", &cam).unwrap()["id"].clone();
    for (cmd, body) in [
        ("keep_active", json!({"id": id, "on": "no"})),
        ("rename_input", json!({"id": id, "lable": "Other"})),
        ("transition", json!({"duration": "2"})),
    ] {
        let e = svc.command(cmd, &body).unwrap_err();
        assert!(e.starts_with(&format!("{cmd}: ")), "{e}");
    }
    assert_eq!(svc.sw.input_by_label("Cam").map(|i| json!(i)), Some(id));
    for (cmd, body) in [
        ("monitor_solo", json!({"input": "Cam"})),
        ("rename_input", json!({"camera": "Cam", "label": "New"})),
    ] {
        assert_eq!(svc.run_switcher_action(cmd, body), Ok(()), "{cmd}");
    }
    assert!(svc.sw.input_by_label("New").is_some());
    svc.close(Duration::from_secs(1));
}

/// A file among the setups that is JSON but no setup is refused and set aside, and nothing
/// here changes. (It was loaded as a setup with nothing in it: every input, scene and mix went.)
/// One whose `files` is empty is a setup.
#[test]
fn a_setup_file_that_is_no_setup_is_refused() {
    let dir = idn_common::testing::TempDir::new("switcher-setup-none");
    let svc = small_service(&dir);
    let cmd = |name: &str, v: Value| svc.command(name, &v).unwrap();
    cmd("add_input", json!({"label": "Red", "colour": "#ff0000"}));
    cmd("add_input", json!({"label": "Wide", "scene": true}));
    cmd("add_mix", json!({"name": "Side", "format": "320x180"}));
    // (Saved with everything as it is: the mixes' thread has nothing left to write.)
    cmd("setup_save", json!({"name": "Now"}));
    let setups = dir.join(SETUPS_DIR);
    let files =
        || [SOURCES_FILE, SCENES_FILE, MIXES_FILE].map(|f| std::fs::read(dir.join(f)).unwrap());
    let labels = || -> Vec<String> {
        let inputs = svc.sw.input_names().into_iter();
        inputs.map(|i| i.label).collect()
    };
    let before = (files(), labels(), svc.sw.mix_names());
    let path = setups.join("Empty.json");
    let bad = [
        json!({}),
        json!([]),
        Value::Null,
        json!({"files": []}),
        json!({"files": {"sources.json": {}}}),
        json!({"files": {"sources.json": [], "mixes.json": null}}),
    ];
    for (k, doc) in bad.iter().enumerate() {
        std::fs::write(&path, doc.to_string()).unwrap();
        let e = svc
            .command("setup_load", &json!({"name": "Empty"}))
            .unwrap_err();
        assert!(e.contains("set aside"), "{doc}: {e}");
        assert!(!path.exists(), "{doc}");
        let aside = idn_common::fsutil::set_aside_copies(&path).len();
        assert_eq!(
            aside,
            (k + 1).min(idn_common::fsutil::KEEP_SET_ASIDE),
            "{doc}"
        );
        assert!(
            (files(), labels(), svc.sw.mix_names()) == before,
            "changed by {doc}"
        );
    }
    std::fs::write(&path, json!({"files": {}}).to_string()).unwrap();
    cmd("setup_load", json!({"name": "Empty"}));
    assert!(!labels().iter().any(|l| l == "Red" || l == "Wide"));
    assert!(svc.sw.mix_names().is_empty());
    svc.close(Duration::from_secs(1));
}

/// One file of the setup that couldn't be written, though it can be read as it was: no setup
/// is saved with that in it. A setup that was saved is answered so, even when the name of the
/// current one couldn't be kept.
#[test]
fn a_setup_is_not_saved_from_a_file_that_could_not_be_written() {
    let dir = idn_common::testing::TempDir::new("switcher-setup-unsaved");
    let svc = small_service(&dir);
    let save = |name: &str| svc.command("setup_save", &json!({ "name": name }));
    let setup = |name: &str| dir.join(SETUPS_DIR).join(format!("{name}.json"));
    let refuse = |name: &str| svc.store.refused.lock_ok().insert(name.to_owned());
    save("Before").unwrap();
    refuse(SOURCES_FILE);
    svc.command("add_input", &json!({"label": "Red", "colour": "#ff0000"}))
        .unwrap();
    assert!(dir.join(SOURCES_FILE).is_file(), "readable as it was");
    let e = save("Now").unwrap_err();
    assert!(e.contains(SOURCES_FILE), "{e}");
    assert!(!setup("Now").exists());
    svc.store.refused.lock_ok().clear();
    save("Now").unwrap();
    let saved: Value = serde_json::from_slice(&std::fs::read(setup("Now")).unwrap()).unwrap();
    assert_eq!(saved["files"][SOURCES_FILE][0]["label"], "Red");

    // The name of the current one: a problem of its own.
    let said = || {
        let st = svc.state();
        let mut problems = st["problems"].as_array().unwrap().iter();
        problems.any(|p| p["problem"] == "state_not_saved" && p["file"] == SETUP_CURRENT)
    };
    refuse(SETUP_CURRENT);
    save("Later").unwrap();
    assert!(setup("Later").is_file() && said());
    svc.store.refused.lock_ok().clear();
    save("Later").unwrap();
    assert!(!said());
    svc.close(Duration::from_secs(1));
}

/// Signed out of Planning Center, no file of the folder has the token; while one can't be
/// removed, that is the answer.
#[test]
fn a_sign_out_leaves_no_token() {
    let dir = idn_common::testing::TempDir::new("switcher-pco-out");
    let svc = small_service(&dir);
    let out = || svc.command("pco_logout", &json!({}));
    let (file, copy) = (
        dir.join(PCO_FILE),
        dir.join(format!("{PCO_FILE}.bad-1-2-3")),
    );
    let token = json!({"app_id": "me", "secret": "hush"}).to_string();
    for f in [&file, &copy] {
        std::fs::write(f, &token).unwrap();
    }
    assert_eq!(out(), Ok(json!({})));
    assert!(!file.exists() && !copy.exists());
    // (None there: signed out.)
    assert_eq!(out(), Ok(json!({})));
    // (A folder in the file's place, not empty: it can't be removed.)
    for stays in [&file, &copy] {
        std::fs::create_dir_all(stays.join("in-the-way")).unwrap();
        for f in [&file, &copy].into_iter().filter(|f| *f != stays) {
            std::fs::write(f, &token).unwrap();
        }
        let e = out().unwrap_err();
        assert!(e.contains("forgetting the token"), "{e}");
        assert!(!e.contains("hush"), "{e}");
        // (The other one went all the same.)
        assert_eq!(
            (file.exists(), copy.exists()),
            (stays == &file, stays == &copy)
        );
        std::fs::remove_dir_all(stays).unwrap();
    }
    assert_eq!(out(), Ok(json!({})));
    svc.close(Duration::from_secs(1));
}

/// Each show read only in part is kept whole beside it: a second one doesn't go over the copy
/// of the first, and one read again is copied once.
#[test]
fn each_show_left_short_is_kept() {
    let dir = idn_common::testing::TempDir::new("switcher-show-short");
    let path = dir.join(SHOW_FILE);
    let show = |name: &str| {
        json!({"name": name, "cues": [{"name": "Lights", "actions": [{"do": "nonsense"}]}]})
            .to_string()
    };
    let (one, two) = (show("One"), show("Two"));
    for text in [&one, &two, &two] {
        std::fs::write(&path, text).unwrap();
        let svc = small_service(&dir);
        assert_eq!(svc.show.lock_ok().show.cues.len(), 1);
        assert!(svc.stop(Duration::from_secs(1)));
    }
    let copies: Vec<String> = idn_common::fsutil::set_aside_copies(&path)
        .iter()
        .map(|p| std::fs::read_to_string(p).unwrap())
        .collect();
    assert_eq!(copies.len(), 2);
    assert!(copies.contains(&one) && copies.contains(&two));
}

/// Two items of a list shown alike: with the first removed, the other keeps its own password;
/// sent back without its id, it is asked for whole.
#[cfg(feature = "ffmpeg")]
#[test]
fn an_item_removed_leaves_the_others_their_own_address() {
    let dir = idn_common::testing::TempDir::new("switcher-list-alike");
    let svc = small_service(&dir);
    // (Nobody answers at port 9.)
    let whole = |k: &str| format!("http://me:{k}@127.0.0.1:9/x.mp4");
    let list = json!({"items": [whole("hush-1"), whole("hush-2")]});
    let id = svc
        .command("add_input", &json!({"label": "List", "list": list}))
        .unwrap()["id"]
        .clone();
    let shown = || {
        let st = svc.state();
        assert!(!st.to_string().contains("hush"), "{st}");
        st["media"][id.to_string()]["list"]["items"].clone()
    };
    let kept = || {
        let id = id.as_u64().unwrap() as u32;
        svc.media.to_keep(id)["list"]["items"].clone()
    };
    let items = shown();
    assert_eq!(items[0]["path"], items[1]["path"]);
    let e = svc
        .command(
            "list_items",
            &json!({"id": id, "items": [items[1]["path"]]}),
        )
        .unwrap_err();
    assert!(e.contains("whole") && !e.contains("hush"), "{e}");
    assert_eq!(kept().as_array().unwrap().len(), 2);
    svc.command("list_items", &json!({"id": id, "items": [items[1]]}))
        .unwrap();
    let left = kept();
    assert_eq!(left.as_array().unwrap().len(), 1);
    assert_eq!(left[0]["path"], json!(whole("hush-2")));
    svc.close(Duration::from_secs(1));
}

/// A copy of a cue read from the state has the key of the cue it is a copy of, not of another
/// one shown alike; changed so that nothing tells which it is, its address is asked for whole.
#[test]
fn a_copied_cue_has_its_own_key() {
    let dir = idn_common::testing::TempDir::new("switcher-cue-copy");
    let svc = small_service(&dir);
    let url = |k: &str| format!("rtmp://h.example/live/{k}");
    let cue = |name: &str, k: &str| {
        json!({"name": name, "actions": [
            {"do": "switcher", "command": "stream_add", "body": {"url": url(k)}},
        ]})
    };
    let show = json!({"name": "Sunday", "cues": [cue("One", "HUSH1"), cue("Two", "HUSH2")]});
    svc.command("show_set", &json!({ "show": show })).unwrap();
    let mut two = svc.state()["show"]["show"]["cues"][1].clone();
    assert!(!two.to_string().contains("HUSH"), "{two}");
    svc.command("cue_add", &json!({ "cue": two })).unwrap();
    let kept = svc.show.lock_ok().show.to_json();
    assert_eq!(
        kept["cues"][2]["actions"][0]["body"]["url"],
        json!(url("HUSH2"))
    );
    two["name"] = json!("Three");
    let e = svc.command("cue_add", &json!({ "cue": two })).unwrap_err();
    assert!(e.contains("whole") && !e.contains("HUSH"), "{e}");
    svc.close(Duration::from_secs(1));
}

/// A cue's failed web request is said without its address's secrets, and no more once the cue
/// is changed, by a new address too; a cue beside it keeps its error.
#[test]
fn a_changed_cue_loses_its_error() {
    let dir = idn_common::testing::TempDir::new("switcher-cue-error");
    let svc = small_service(&dir);
    // (Refused as this machine's own: nothing is sent.)
    let act = |k: &str| {
        let url = format!("http://127.0.0.1:9/x?token={k}");
        json!([{"do": "http", "method": "GET", "url": url}])
    };
    let show = json!({"name": "Sunday", "cues": [
        {"name": "One", "actions": act("HUSH1")}, {"name": "Two", "actions": act("HUSH2")}]});
    svc.command("show_set", &json!({ "show": show })).unwrap();
    let error = || {
        svc.state()["show"]["error"]
            .as_str()
            .unwrap_or("")
            .to_owned()
    };
    for (n, name) in [(1, "1. One:"), (2, "2. Two:")] {
        svc.command("cue_fire", &json!({ "n": n })).unwrap();
        wait_for("its error", || error().contains(name));
    }
    let kept = format!("{:?}", svc.show_errors.lock_ok().list);
    assert!(
        kept.contains("token=***") && !kept.contains("HUSH"),
        "{kept}"
    );
    // An edit that changes nothing of a cue leaves its error.
    svc.command("cue_update", &json!({"n": 1, "cue": {"name": "One"}}))
        .unwrap();
    assert!(error().contains("1. One:"), "{}", error());
    svc.command(
        "cue_update",
        &json!({"n": 1, "cue": {"actions": act("HUSH3")}}),
    )
    .unwrap();
    let left = error();
    assert!(
        !left.contains("One") && left.starts_with("2. Two:"),
        "{left}"
    );
    svc.command("cue_delete", &json!({"n": 2})).unwrap();
    assert_eq!(error(), "");
    svc.close(Duration::from_secs(1));
}

/// `cmd` over the API, from this machine: the status and the answer.
fn post(svc: &Arc<Service>, cmd: &str, body: &Value) -> (String, Value) {
    let r = svc.handle(idn_web::Request {
        method: "POST".into(),
        path: format!("/api/v1/{cmd}"),
        query: String::new(),
        headers: [("x-idn-switcher".to_owned(), "1".to_owned())].into(),
        body: body.to_string().into_bytes(),
        peer: [127, 0, 0, 1].into(),
        tls: false,
    });
    (
        r.status.to_string(),
        serde_json::from_slice(&r.body).unwrap(),
    )
}

/// A saved file that can't be read now is answered as busy, to be tried again; nothing such is
/// `not_found`.
#[test]
fn an_unread_file_answers_busy() {
    let dir = idn_common::testing::TempDir::new("switcher-unread-busy");
    let file = dir.join(destinations::DESTINATIONS_FILE);
    // (A folder in the file's place, not empty: neither written nor read.)
    std::fs::create_dir_all(file.join("in-the-way")).unwrap();
    let svc = small_service(&dir);
    let save = json!({"name": "Live", "body": {"url": "rtmp://h.example/app/hush"}});
    for (cmd, body) in [
        ("destination_save", save.clone()),
        ("go_live", json!({"ids": ["d1"]})),
    ] {
        let (status, r) = post(&svc, cmd, &body);
        assert!(status.starts_with("503"), "{cmd}: {status} {r}");
        assert_eq!(r["code"], "busy", "{cmd}: {r}");
        assert!(!r.to_string().contains("hush"), "{r}");
        assert!(file.join("in-the-way").is_dir());
    }
    std::fs::remove_dir_all(&file).unwrap();
    let (status, r) = post(&svc, "destination_save", &save);
    assert!(status.starts_with("200"), "{status} {r}");
    for cmd in ["stream_pause", "stream_remove"] {
        let (status, r) = post(&svc, cmd, &json!({"id": 99}));
        assert!(status.starts_with("404"), "{cmd}: {status} {r}");
        assert_eq!(r["code"], "not_found", "{cmd}: {r}");
    }
    svc.close(Duration::from_secs(1));
}

/// A saved destination changed by its id stays that one; what is refused changes nothing.
#[test]
fn a_destination_is_changed_in_place() {
    let dir = idn_common::testing::TempDir::new("switcher-destination-change");
    let svc = small_service(&dir);
    let save = |v: Value| svc.command("destination_save", &v);
    let kept = || svc.store.list(destinations::DESTINATIONS_FILE).unwrap();
    let body = |k: &str| json!({"url": format!("rtmp://h.example/app/{k}"), "size": "1280x720"});
    let id = save(json!({"name": "Live", "body": body("one")})).unwrap()["id"].clone();
    let again = save(json!({"id": id, "name": "Sunday", "body": body("two")})).unwrap();
    assert_eq!(again["id"], id);
    assert_eq!(
        kept(),
        [json!({"id": id, "name": "Sunday", "body": body("two")})]
    );
    let refused = |v: Value, why: &str| {
        let before = std::fs::read(dir.join(destinations::DESTINATIONS_FILE)).unwrap();
        let e = save(v).unwrap_err();
        assert!(e.contains(why), "{e}");
        assert!(!e.contains("app/"), "{e}");
        let after = std::fs::read(dir.join(destinations::DESTINATIONS_FILE)).unwrap();
        assert!(before == after, "changed: {why}");
    };
    let with = |k: &str, v: Value| {
        let mut b = body("three");
        b[k] = v;
        json!({"id": id, "name": "Sunday", "body": b})
    };
    refused(
        json!({"id": "d-none", "name": "Other", "body": body("three")}),
        "no destination",
    );
    refused(with("width", json!(1)), "width");
    refused(with("size", json!("31x17")), "even number");
    refused(
        json!({"id": id, "name": " ", "body": body("three")}),
        "name",
    );
    refused(json!({"id": id, "name": "Sunday", "body": {}}), "body");
    for k in 1..32 {
        save(json!({"name": format!("Live {k}"), "body": body("more")})).unwrap();
    }
    refused(
        json!({"name": "Live 33", "body": body("three")}),
        "at most 32",
    );
    // (A change of one there is no new one.)
    save(json!({"id": id, "name": "Last", "body": body("four")})).unwrap();
    assert_eq!((kept().len(), &kept()[0]["name"]), (32, &json!("Last")));
    svc.close(Duration::from_secs(1));
}

/// Go, Back and the follow-on through the service: a header is passed over both ways, a Go
/// for a cue that isn't the next any more fires nothing, and a cue follows on once.
#[test]
fn go_back_and_follow_on_fire_the_right_cue() {
    let dir = idn_common::testing::TempDir::new("switcher-go-back");
    let svc = small_service(&dir);
    let timer = |n: usize| {
        json!([{"do": "switcher", "command": "timer",
            "body": {"name": format!("T{n}"), "action": "set", "mode": "up"}}])
    };
    let show = json!({"name": "Sunday", "cues": [
        {"name": "One", "actions": timer(0)},
        {"name": "Worship", "kind": "header"},
        {"name": "Two", "actions": timer(2)},
        {"name": "Three", "follow": 0.2, "actions": timer(3)},
        {"name": "Four", "actions": timer(4)},
        {"name": "Five", "actions": timer(5)},
    ]});
    let cmd = |name: &str, v: Value| svc.command(name, &v).unwrap();
    cmd("show_set", json!({ "show": show }));
    let at = || svc.show.lock_ok().current.map(|(k, _)| k);
    // Whether cue `n` fired since the last look.
    let fired = |n: usize| {
        let name = format!("T{n}");
        let there = svc.sw.timer_names().contains(&name);
        if there {
            cmd("timer", json!({"name": name, "action": "remove"}));
        }
        there
    };
    assert!(svc.command("cue_back", &json!({})).is_err(), "none before");
    assert_eq!(cmd("cue_go", json!({})), json!({"errors": []}));
    assert!(at() == Some(0) && fired(0));
    assert_eq!(cmd("cue_go", json!({"if_next": 0})), json!({"errors": []}));
    assert!(at() == Some(0) && !fired(0) && !fired(2));
    cmd("cue_go", json!({"if_next": 2}));
    assert!(at() == Some(2) && fired(2));
    cmd("cue_back", json!({}));
    assert!(at() == Some(0) && fired(0));
    cmd("cue_go", json!({}));
    assert!(at() == Some(2) && fired(2));
    cmd("cue_go", json!({}));
    assert!(fired(3));
    idn_common::testing::wait_for("the cue that follows on", Duration::from_secs(10), || {
        at() == Some(4) && fired(4)
    });
    // (Longer than its time and some rounds of the thread that looks.)
    std::thread::sleep(Duration::from_millis(500));
    assert!(at() == Some(4) && !fired(4) && !fired(5));
    cmd("cue_go", json!({}));
    assert!(at() == Some(5) && fired(5));
    assert!(svc.command("cue_go", &json!({})).is_err(), "at its end");
    svc.close(Duration::from_secs(1));
}

/// A cue made the next one after the follow time has passed isn't fired by itself: stood by on
/// at the show's end, added there, or the follow time set once it is past.
#[test]
fn a_cue_ready_after_the_follow_time_waits_for_go() {
    let dir = idn_common::testing::TempDir::new("switcher-follow-spent");
    let svc = small_service(&dir);
    let cmd = |name: &str, v: Value| svc.command(name, &v).unwrap();
    let at = || svc.show.lock_ok().current.map(|(k, _)| k);
    // (Longer than the follow time and some rounds of the thread that looks.)
    let later = || std::thread::sleep(Duration::from_millis(500));
    cmd(
        "show_set",
        json!({"show": {"name": "Sunday", "cues": [
            {"name": "One"},
            {"name": "Two", "follow": 0.1},
        ]}}),
    );
    cmd("cue_fire", json!({"n": 2}));
    later();
    cmd("cue_standby", json!({"n": 1}));
    later();
    assert_eq!(at(), Some(1), "stood by on, not fired");

    cmd("cue_fire", json!({"n": 2}));
    later();
    cmd("cue_add", json!({"cue": {"name": "Three"}}));
    later();
    assert_eq!(at(), Some(1), "added, not fired");

    cmd("cue_fire", json!({"n": 1}));
    later();
    cmd("cue_update", json!({"n": 1, "cue": {"follow": 0.1}}));
    later();
    assert_eq!(at(), Some(0), "set once past, not fired");
    // Fired again, it follows on, and the one after too.
    cmd("cue_fire", json!({"n": 1}));
    idn_common::testing::wait_for("the cues that follow on", Duration::from_secs(10), || {
        at() == Some(2)
    });
    svc.close(Duration::from_secs(1));
}

/// A saved show comes back as it was saved, its addresses whole, and undo doesn't go back past
/// it; what this build can't run of it is named and left out, the saved one as it was. Shows
/// that can't be read now are not taken for none.
#[test]
fn a_saved_show_comes_back() {
    let dir = idn_common::testing::TempDir::new("switcher-show-load");
    let svc = small_service(&dir);
    let cmd = |name: &str, v: Value| svc.command(name, &v).unwrap();
    let show = json!({"name": "Draft", "cues": [
        {"name": "Welcome", "actions": [{"do": "switcher", "command": "cut"}]},
        {"name": "Live", "actions": [{"do": "switcher", "command": "stream_add",
            "body": {"url": "rtmp://h.example/live/HUSH"}}]},
    ]});
    let here = || svc.show.lock_ok().show.to_json();
    cmd("show_set", json!({ "show": show }));
    cmd("show_save", json!({"name": "Sunday"}));
    let saved = here();
    assert_eq!(saved["name"], "Sunday");
    assert!(saved.to_string().contains("live/HUSH"));
    cmd("show_new", json!({"name": "Other"}));
    assert_eq!(here()["cues"], json!([]));
    cmd("cue_add", json!({"cue": {"name": "Only"}}));
    assert!(!svc.undo.lock_ok().back.is_empty());
    assert_eq!(cmd("show_load", json!({"name": "Sunday"})), json!({}));
    assert_eq!(here(), saved);
    assert_eq!(svc.store.value(SHOW_FILE).unwrap(), saved);
    assert!(svc.undo.lock_ok().back.is_empty());
    assert!(!svc.state()["show"].to_string().contains("HUSH"));
    let e = svc
        .command("show_load", &json!({"name": "None"}))
        .unwrap_err();
    assert!(e.contains("no show"), "{e}");

    let mut all = svc.store.value(SHOWS_FILE).unwrap();
    let actions = all["Sunday"]["cues"][0]["actions"].as_array_mut().unwrap();
    actions.push(json!({"do": "nonsense"}));
    svc.store.write(SHOWS_FILE, &all).unwrap();
    cmd("show_new", json!({"name": "Other"}));
    let answer = cmd("show_load", json!({"name": "Sunday"}));
    let left_out = answer["left_out"].as_array().unwrap();
    assert_eq!(left_out.len(), 1, "{answer}");
    let what = left_out[0].as_str().unwrap();
    assert!(
        what.contains("cue 1") && what.contains("nonsense"),
        "{answer}"
    );
    assert_eq!(here(), saved);
    assert_eq!(svc.store.value(SHOWS_FILE).unwrap(), all);

    // (A folder in the file's place, not empty: neither written nor read.)
    let file = dir.join(SHOWS_FILE);
    std::fs::remove_file(&file).unwrap();
    std::fs::create_dir_all(file.join("in-the-way")).unwrap();
    let e = svc
        .command("show_load", &json!({"name": "Sunday"}))
        .unwrap_err();
    assert!(!e.contains("no show"), "{e}");
    assert_eq!(here(), saved);
    svc.close(Duration::from_secs(1));
}

/// `stream_add`'s answer; `None` (counted as skipped) where this machine has no encoder.
#[cfg(feature = "ffmpeg")]
fn stream_added(svc: &Service, v: &Value) -> Option<Value> {
    match svc.command("stream_add", v) {
        Err(e) if e.contains("encoder on this machine") => {
            idn_common::testing::skip("ffmpeg", e);
            None
        }
        r => Some(r.unwrap()),
    }
}

/// The streams and recordings in the state.
#[cfg(feature = "ffmpeg")]
fn streams_shown(svc: &Service) -> Vec<Value> {
    svc.state()["streams"].as_array().unwrap().clone()
}

/// The format isn't changed under a stream, one still trying to connect too: nothing is kept
/// for the next start until it is removed.
#[cfg(feature = "ffmpeg")]
#[test]
fn the_format_waits_for_a_stream() {
    let dir = idn_common::testing::TempDir::new("switcher-format-live");
    let svc = small_service(&dir);
    // (Nobody answers at port 9.)
    let Some(added) = stream_added(&svc, &json!({"url": "rtmp://127.0.0.1:9/app/hush"})) else {
        return;
    };
    let format = || svc.command("format", &json!({"format": "1080p60"}));
    let e = format().unwrap_err();
    assert!(e.contains("not while it streams or records"), "{e}");
    assert!(!dir.join(super::format::FORMAT_FILE).exists());
    svc.command("stream_remove", &json!({"id": added["id"]}))
        .unwrap();
    idn_common::testing::wait_for("the stream's end", Duration::from_secs(20), || {
        streams_shown(&svc).is_empty()
    });
    assert_eq!(format().unwrap(), json!({"restart_needed": true}));
    assert!(dir.join(super::format::FORMAT_FILE).is_file());
    svc.close(Duration::from_secs(1));
}

/// A platform given one key twice can refuse both streams: a destination whose address a
/// stream started by hand has already isn't started, nor a second destination with it.
#[cfg(feature = "ffmpeg")]
#[test]
fn one_key_is_never_sent_twice() {
    let dir = idn_common::testing::TempDir::new("switcher-one-key");
    let svc = small_service(&dir);
    let url = |k: &str| json!({"url": format!("rtmp://127.0.0.1:9/app/{k}")});
    let save = |name: &str, k: &str| {
        let v = json!({"name": name, "body": url(k)});
        let id = svc.command("destination_save", &v).unwrap()["id"].clone();
        id.as_str().unwrap().to_owned()
    };
    let (a, b, c) = (
        save("A", "hush-1"),
        save("B", "hush-2"),
        save("C", "hush-2"),
    );
    if stream_added(&svc, &url("hush-1")).is_none() {
        return;
    }
    let r = svc.command("go_live", &json!({"ids": [a, b, c]})).unwrap();
    assert_eq!(r["errors"][&a], "already running", "{r}");
    assert!(r["started"][&b].is_u64(), "{r}");
    assert_eq!(r["errors"][&c], "already running", "{r}");
    assert!(!r.to_string().contains("hush"), "{r}");
    assert_eq!(streams_shown(&svc).len(), 2);
    svc.close(Duration::from_secs(5));
}

/// A stream with a backup and its recording: three in the state, each saying whose it is; the
/// recording is paused, the stream isn't; and with the stream removed all three end. A backup
/// that is refused leaves no stream.
#[cfg(feature = "ffmpeg")]
#[test]
fn a_stream_with_a_record_and_a_backup_ends_as_one() {
    let dir = idn_common::testing::TempDir::new("switcher-stream-three");
    let svc = small_service(&dir);
    let file = dir.join(FILES_DIR).join("sent.mkv");
    let url = |k: &str| format!("rtmp://127.0.0.1:9/app/{k}");
    let e = svc
        .command(
            "stream_add",
            &json!({"url": url("hush-1"), "backup": "http://h.example/hush-2"}),
        )
        .unwrap_err();
    assert!(e.contains("backup") && !e.contains("hush"), "{e}");
    assert!(streams_shown(&svc).is_empty());
    let Some(added) = stream_added(
        &svc,
        &json!({"url": url("hush-1"), "backup": url("hush-2"), "record": file.to_string_lossy()}),
    ) else {
        return;
    };
    let all = streams_shown(&svc);
    assert_eq!(all.len(), 3, "{all:?}");
    let of = |id: &Value| {
        let all = streams_shown(&svc);
        let found = all.into_iter().find(|s| s["id"] == *id);
        found.unwrap_or_else(|| panic!("no stream {id}"))
    };
    let (main, backup, recording) = (&added["id"], &added["backup"], &added["recording"]);
    assert_eq!(of(backup)["backup_of"], *main);
    assert_eq!(of(recording)["recording_of"], *main);
    assert_eq!(of(recording)["kind"], "recording");
    assert!(of(main)["backup_of"].is_null() && of(main)["recording_of"].is_null());
    let pause = |id: &Value, on: bool| {
        svc.command("stream_pause", &json!({"id": id, "paused": on}))
            .map(|_| ())
    };
    pause(recording, true).unwrap();
    assert_eq!(of(recording)["paused"], true);
    pause(recording, false).unwrap();
    assert_eq!(of(recording)["paused"], false);
    assert!(pause(main, true).unwrap_err().contains("only a recording"));
    // (The recording has what the stream's encoder makes, connected or not.)
    idn_common::testing::wait_for("the recording's pictures", Duration::from_secs(30), || {
        of(recording)["bytes"].as_u64() > Some(1000)
    });
    svc.command("stream_remove", &json!({ "id": main }))
        .unwrap();
    idn_common::testing::wait_for("the end of all three", Duration::from_secs(20), || {
        streams_shown(&svc).is_empty()
    });
    // (Its file is finished after it left the list.)
    idn_common::testing::wait_for("the file, kept", Duration::from_secs(20), || {
        std::fs::metadata(&file).is_ok_and(|m| m.len() > 0)
    });
    svc.close(Duration::from_secs(1));
}

/// A setup loaded makes its mixes again: a recording of one goes on with the mix now of that
/// name. (It stopped writing for good, with nothing said.)
#[cfg(feature = "ffmpeg")]
#[test]
fn a_mixs_recording_goes_on_after_a_setup_load() {
    let dir = idn_common::testing::TempDir::new("switcher-mix-goes-on");
    let svc = small_service(&dir);
    let cmd = |name: &str, v: Value| svc.command(name, &v).unwrap();
    let mix = cmd("add_mix", json!({"name": "Side", "format": "320x180"}))["id"].clone();
    let file = dir.join(FILES_DIR).join("side.mkv");
    let body = json!({"file": file.to_string_lossy(), "mix": mix});
    let Some(added) = stream_added(&svc, &body) else {
        return;
    };
    let now = || {
        let all = streams_shown(&svc);
        let found = all.into_iter().find(|s| s["id"] == added["id"]);
        found.expect("the recording is there")
    };
    let bytes = || now()["bytes"].as_u64().unwrap();
    let within = Duration::from_secs(30);
    idn_common::testing::wait_for("its first pictures", within, || bytes() > 1000);
    cmd("setup_save", json!({"name": "Now"}));
    cmd("setup_load", json!({"name": "Now"}));
    let mixes = svc.sw.mix_names();
    assert_eq!(mixes.len(), 1);
    assert_ne!(json!(mixes[0].0), mix, "made again");
    idn_common::testing::wait_for("the mix made again taken up", within, || {
        now()["mix"] == json!(mixes[0].0)
    });
    let then = bytes();
    // (Far more than what was still on its way.)
    idn_common::testing::wait_for("more of the recording", within, || bytes() > then + 3000);
    svc.close(Duration::from_secs(5));
}

/// A recording begun while the switcher waits for its Node goes on as its outputs take the
/// Node's encryption: the same recording, its file whole and without a gap.
#[cfg(feature = "ffmpeg")]
#[test]
fn a_recording_goes_on_as_the_node_answers() {
    use idn_open_protocol::secure::SecureConfig;
    let dir = idn_common::testing::TempDir::new("switcher-late-node");
    let svc = Service::start(ServiceConfig {
        no_node: true,
        switcher: SwitcherConfig {
            name: "LateNodeRec".into(),
            width: 320,
            height: 180,
            fps: (25, 1),
            mdns: Some(false),
            gpu: false,
            secure: Some(SecureConfig::refusing()),
            ..Default::default()
        },
        dir: Some(dir.to_path_buf()),
        inputs: Vec::new(),
        node: None,
        rate: Some(48_000),
        machine_rate: None,
        recordings: None,
        clips_in_process: true,
        ..Default::default()
    })
    .unwrap();
    assert_eq!(svc.state()["waiting_for_node"], true);
    let file = dir.join(FILES_DIR).join("late.mkv");
    let Some(added) = stream_added(&svc, &json!({"file": file.to_string_lossy()})) else {
        return;
    };
    let now = || {
        let all = streams_shown(&svc);
        let found = all.into_iter().find(|s| s["id"] == added["id"]);
        found.expect("the recording is there")
    };
    let bytes = || now()["bytes"].as_u64().unwrap();
    let within = Duration::from_secs(30);
    idn_common::testing::wait_for("its first pictures", within, || bytes() > 1000);
    svc.sw
        .secure_outputs_with(SecureConfig::new("St Mark's AV").unwrap())
        .unwrap();
    assert_eq!(svc.state()["waiting_for_node"], false);
    let then = bytes();
    // (Far more than what was still on its way.)
    idn_common::testing::wait_for("more of the recording", within, || bytes() > then + 3000);
    // (And long enough for a gap to show, on a busy machine too.)
    std::thread::sleep(Duration::from_millis(800));
    assert_eq!(now()["state"], "live");
    assert_eq!(streams_shown(&svc).len(), 1);
    svc.close(Duration::from_secs(5));
    let probed = std::process::Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "v:0"])
        .args(["-show_entries", "packet=pts_time", "-of", "csv=p=0"])
        .arg(&file)
        .output();
    let Ok(probed) = probed else {
        idn_common::testing::skip("ffmpeg", "no ffprobe here");
        return;
    };
    assert!(probed.stderr.is_empty(), "{probed:?}");
    let mut at: Vec<f64> = String::from_utf8_lossy(&probed.stdout)
        .lines()
        .filter_map(|l| l.trim_end_matches(',').parse().ok())
        .collect();
    at.sort_by(f64::total_cmp);
    assert!(at.len() > 10, "{at:?}");
    assert!(at.windows(2).all(|w| w[1] - w[0] < 1.0), "a gap: {at:?}");
}

/// A clip and a list's item played by hand while their disk doesn't answer hold up nothing: the
/// commands answer, and so do the state, another clip and the removal of an input.
#[cfg(all(feature = "ffmpeg", unix))]
#[test]
fn a_disk_that_doesnt_answer_holds_up_no_command() {
    use crate::clips::tests::{DiskAway, clips, needs_software, opens};
    use crate::clips::{ClipPlayer, FilePlays, ListPlays};
    use idn_ffmpeg::player::{ListConfig, ListItem};

    let dir = idn_common::testing::TempDir::new("idn-sw-disk-away");
    let svc = small_service(&dir.join("state"));
    let file = |name: &str| {
        let file = dir.join(name);
        std::fs::write(&file, "good\n").unwrap();
        file.to_string_lossy().into_owned()
    };
    let (away, here) = (file("away"), file("here"));
    let script = opens(&dir.join("here"), "while read -r l; do :; done");
    let clips = clips(&dir, &script, 3);
    // (Nothing is looked at where nothing is known of a file.)
    needs_software(&clips, &away);
    let input = |label: &str| {
        let made = svc.command("add_input", &json!({"colour": "#808080", "label": label}));
        made.unwrap()["id"].as_u64().unwrap() as u32
    };
    let [clip, other, list] = ["Clip", "Other", "List"].map(input);
    for (id, path) in [(clip, &away), (other, &here)] {
        let p = ClipPlayer::open(clips.clone(), "Clip".into(), false, path, false, &|| false);
        let p = FilePlays::Own(p.expect("opened"));
        svc.media.players.lock_ok().insert(id, (path.clone(), p));
    }
    let item = ListItem {
        path: away.clone(),
        seconds: 1.0,
        id: None,
    };
    let cfg = ListConfig::default();
    let p = ClipPlayer::list(clips, "List".into(), false, vec![item], cfg).unwrap();
    let made = json!({"items": [{"file": away}]});
    svc.media
        .lists
        .lock_ok()
        .insert(list, (made, ListPlays::Own(p)));

    let disk = DiskAway::of(&away);
    // (On a thread of its own: one that is held up fails here, and not by never ending.)
    let answers = |what: &str, ask: Box<dyn FnOnce(&Service) + Send>| {
        let (tx, rx) = std::sync::mpsc::channel();
        let svc = svc.clone();
        std::thread::spawn(move || {
            ask(&svc);
            drop(svc);
            let _ = tx.send(());
        });
        let answer = rx.recv_timeout(Duration::from_secs(1));
        assert!(answer.is_ok(), "{what}: {answer:?}");
    };
    let command = |cmd: &'static str, v: Value| {
        let what = format!("{cmd} {v}");
        let ask = move |svc: &Service| {
            svc.command(cmd, &v).unwrap();
        };
        answers(&what, Box::new(ask));
    };
    let state = || {
        let ask = |svc: &Service| {
            svc.state();
        };
        answers("the state", Box::new(ask));
    };
    command("media", json!({"id": clip, "action": "play"}));
    command("list", json!({"id": list, "action": "goto", "n": 0}));
    let looks = Duration::from_secs(20);
    idn_common::testing::wait_for("both looks", looks, || disk.waiting() >= 2);
    state();
    // Again, while the first look isn't over.
    command("media", json!({"id": clip, "action": "restart"}));
    command("list", json!({"id": list, "action": "goto", "n": 0}));
    command("media", json!({"id": other, "action": "pause"}));
    command("media", json!({"id": other, "action": "play"}));
    command("remove_input", json!({"id": other}));
    command("remove_input", json!({"id": clip}));
    state();
    drop(disk);
    svc.close(Duration::from_secs(5));
}
