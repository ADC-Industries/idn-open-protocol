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
        "rtmp://0.0.0.0:1935/live/key"
    );
    // Other secret keys, any case, each of them (bug run 2026-12).
    assert_eq!(
        super::hide_password("rtsp://10.0.0.5/live?token=abc123"),
        "rtsp://10.0.0.5/live?token=***"
    );
    assert_eq!(
        super::hide_password("srt://h:9000?passphrase=a&Password=b&passphrase=c&mode=caller"),
        "srt://h:9000?passphrase=***&Password=***&passphrase=***&mode=caller"
    );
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
/// (consistency round 2026-12-02).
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
/// gets " (2)" (consistency round 2026-12-02).
#[cfg(feature = "ffmpeg")]
#[test]
fn recordings_only_in_the_allowed_folders() {
    let root = idn_common::testing::TempDir::new("switcher-rec-in");
    let other = idn_common::testing::TempDir::new("switcher-rec-out");
    let roots = vec![root.to_path_buf()];
    let inside = root.join("service.mp4");
    let p = recording_path(&inside.to_string_lossy(), &roots).unwrap();
    assert_eq!(p.file_name().unwrap(), "service.mp4");
    std::fs::write(&p, b"x").unwrap();
    let again = recording_path(&inside.to_string_lossy(), &roots).unwrap();
    assert_eq!(again.file_name().unwrap(), "service (2).mp4");
    let e = recording_path(&other.join("x.mp4").to_string_lossy(), &roots).unwrap_err();
    assert!(e.contains("not in the switcher's"), "{e}");
    let up = root
        .join("..")
        .join(other.file_name().unwrap())
        .join("x.mp4");
    assert!(recording_path(&up.to_string_lossy(), &roots).is_err());
    assert!(recording_path("/", &roots).is_err());
    assert!(recording_path(" ", &roots).is_err());
}

/// The settings that say where the switcher connects (destinations, Planning Center):
/// this machine and the switcher's password, never a site token; other
/// commands as before (consistency round 2026-12-02).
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
