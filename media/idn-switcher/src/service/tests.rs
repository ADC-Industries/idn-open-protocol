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
    let inside = root.join("service.mp4");
    let p = recording_path(&inside.to_string_lossy(), None, &roots)
        .unwrap()
        .keep();
    assert_eq!(p.file_name().unwrap(), "service.mp4");
    std::fs::write(&p, b"x").unwrap();
    let again = recording_path(&inside.to_string_lossy(), None, &roots)
        .unwrap()
        .keep();
    assert_eq!(again.file_name().unwrap(), "service (2).mp4");
    let e = recording_path(&other.join("x.mp4").to_string_lossy(), None, &roots).unwrap_err();
    assert!(e.contains("not in the switcher's"), "{e}");
    let up = root
        .join("..")
        .join(other.file_name().unwrap())
        .join("x.mp4");
    assert!(recording_path(&up.to_string_lossy(), None, &roots).is_err());
    assert!(recording_path("/", None, &roots).is_err());
    assert!(recording_path(" ", None, &roots).is_err());
    // A name alone, or with a folder below, goes in the recordings folder, made for it.
    let set = root.join("set");
    let p = recording_path("sunday/late.mkv", Some(&set), &roots)
        .unwrap()
        .keep();
    assert!(p.ends_with("set/sunday/late.mkv") && p.parent().unwrap().is_dir());
    // A recording that couldn't start leaves no empty file; one written to, or there
    // before, stays.
    let failed = recording_path("failed.mp4", Some(&set), &roots).unwrap();
    let path = failed.path().to_path_buf();
    assert!(path.is_file());
    drop(failed);
    assert!(!path.exists());
    let begun = recording_path("begun.mp4", Some(&set), &roots).unwrap();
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

/// A saved input that couldn't be made at the start is made when tried again, and its layer
/// is in its scene at its place.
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
    let svc = Service::start(ServiceConfig {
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
    .unwrap();
    let scene = svc.sw.input_by_uid("scene").unwrap();
    let ids = || -> Vec<u32> { svc.sw.scene(scene).unwrap().iter().map(|l| l.id).collect() };
    assert_eq!(ids(), [1, 3]);
    assert!(svc.sw.input_by_uid("late").is_none());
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
    assert_eq!((&p["label"], &p["uid"]), (&json!("Late"), &json!("late")));
    assert!(!p["error"].as_str().unwrap().is_empty(), "{p}");
    // Still not there: kept, in its place in the saved scene too.
    svc.retry_unrestored();
    assert_eq!(svc.unrestored.lock_ok().len(), 1);
    assert!(problem().is_some());
    svc.save_scenes();
    let saved: Value =
        serde_json::from_slice(&std::fs::read(dir.join(SCENES_FILE)).unwrap()).unwrap();
    assert_eq!(saved[0]["items"][1]["source"]["input"], "late", "{saved}");
    // Its folder is there now.
    let folder = super::files_dir_in(&dir).join("Late");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("a.png"), b"x").unwrap();
    svc.retry_unrestored();
    assert!(svc.sw.input_by_uid("late").is_some());
    assert_eq!(ids(), [1, 2, 3]);
    assert!(svc.unrestored.lock_ok().is_empty());
    assert!(problem().is_none());
    assert!(svc.unplaced_items.lock_ok().is_empty());
    // Without a Node, a front's token check refuses all, and there is none of its own.
    assert!(svc.token_check().is_none());
    assert!(!svc.token_check_to_come().available());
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
