use super::*;
use idn_common::pcm::Pcm;
use idn_common::testing::TempDir;
use idn_common::wav::WavWriter;

/// The track "Song" in `tracks`: 3 s of drums, click and bass.
fn song(tracks: &std::path::Path) {
    let dir = tracks.join("Song");
    std::fs::create_dir_all(&dir).unwrap();
    let tone: Vec<f32> = (0..48_000 * 3)
        .map(|k| 0.3 * (k as f32 * 0.13).sin())
        .collect();
    for f in ["drums", "click", "bass"] {
        let mut w = WavWriter::create(&dir.join(format!("{f}.wav")), Pcm::F32, 1, 48_000).unwrap();
        w.write_planar(std::slice::from_ref(&tone)).unwrap();
        w.sync().unwrap();
    }
}

/// The player on a desk (§M.32): stems on the channels the patch gives their roles, a
/// role not patched listed, a channel for the ears only left out of a recording, and the
/// player and a soundcheck refused to each other.
#[test]
fn the_player_plays_onto_the_patched_channels() {
    let tracks = TempDir::new("mixer-tracks");
    let recordings = TempDir::new("mixer-player-rec");
    song(tracks.path());
    let c = Console::start(ConsoleConfig {
        name: "Player test".into(),
        channels: 4,
        inputs: 4,
        mdns: Some(false),
        tracks: Some(tracks.path().to_owned()),
        recordings: Some(recordings.path().to_owned()),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(c.tracks()[0]["folder"], "Song", "{:?}", c.tracks());
    let stems = c.tracks()[0]["stems"].clone();
    assert!(
        stems
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["role"] == "drums" && s["file"] == "drums.wav"),
        "{stems}"
    );
    c.player_patch("Drums", Some(1)).unwrap();
    c.player_patch("click", Some(2)).unwrap();
    assert!(c.player_patch("bass", Some(9)).is_err());
    c.channel(2, &json!({"iem_only": true})).unwrap();
    assert!(c.player_play(None, None).is_err(), "nothing loaded");
    c.player_load(&["Song".to_owned()]).unwrap();
    assert_eq!(c.state()["player"]["unpatched"], json!(["bass"]));
    c.player_loop(None, true).unwrap();
    c.player_play(None, None).unwrap();
    let peak_in = |ch: usize| c.meters()["ch"][ch][0].as_f64().unwrap();
    let end = Instant::now() + Duration::from_secs(10);
    let heard = || peak_in(0) > -20.0 && peak_in(1) > -20.0;
    while !heard() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(heard(), "drums and click: {}", c.meters()["ch"]);
    assert!(
        peak_in(2) < -60.0 && peak_in(3) < -60.0,
        "{}",
        c.meters()["ch"]
    );
    assert_eq!(c.state()["player"]["playing"], true);
    // Recorded: drums, not the click (for the ears only), the quiet third.
    let folder = c.record_start(Some(vec![1, 2, 3]), Some("Take")).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    c.record_stop().unwrap();
    let files: Vec<String> = std::fs::read_dir(recordings.join(&folder))
        .unwrap()
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| n.ends_with(".wav"))
        .collect();
    assert_eq!(files.len(), 2, "{files:?}");
    assert!(!files.iter().any(|f| f.starts_with("02")), "{files:?}");
    // The player and a soundcheck, one at a time.
    let e = c.soundcheck(Some("Take")).unwrap_err();
    assert!(e.contains("track player"), "{e}");
    c.player_load(&[]).unwrap();
    assert!(c.state()["player"].is_null());
    c.soundcheck(Some("Take")).unwrap();
    let e = c.player_load(&["Song".to_owned()]).unwrap_err();
    assert!(e.contains("soundcheck"), "{e}");
    c.soundcheck(None).unwrap();
}

/// Sent at once on one push channel while a recording's end hangs: a soundcheck ended, tracks
/// loaded and played keep their order, though the end is waited for behind the channel. The
/// load isn't refused for the soundcheck sent away before it; a mute after them doesn't wait.
#[test]
fn the_player_overtakes_no_soundcheck_that_waits() {
    use crate::engine::iem_tests::{TestWs, events_client, events_server, next_of_type};
    const LONG: Duration = Duration::from_secs(20);
    let tracks = TempDir::new("mixer-order-tracks");
    let recordings = TempDir::new("mixer-order-rec");
    song(tracks.path());
    let c = Console::start(ConsoleConfig {
        name: "Player order test".into(),
        channels: 4,
        inputs: 4,
        mdns: Some(false),
        tracks: Some(tracks.path().to_owned()),
        recordings: Some(recordings.path().to_owned()),
        ..Default::default()
    });
    let c = Arc::new(c.unwrap());
    c.record_start(Some(vec![1]), Some("Take")).unwrap();
    idn_common::testing::wait_for("some sound", LONG, || {
        c.state()["record"]["seconds"]
            .as_f64()
            .is_some_and(|s| s > 0.1)
    });
    c.record_stop().unwrap();
    c.soundcheck(Some("Take")).unwrap();
    let (port, stop) = events_server(&c, |_| idn_web::Who::host(""));
    let mut ws = events_client(port, Duration::from_millis(20));
    let send = |ws: &mut TestWs, id: u64, cmd: &str, body: Value| {
        let m = json!({"id": id, "cmd": cmd, "body": body});
        ws.send(tungstenite::Message::text(m.to_string())).unwrap();
    };
    let hangs = c.hold_recording_starts();
    send(&mut ws, 1, "record_stop", json!({}));
    send(&mut ws, 2, "soundcheck", json!({"name": null}));
    send(&mut ws, 3, "player_load", json!({"tracks": ["Song"]}));
    send(&mut ws, 4, "player_play", json!({}));
    send(&mut ws, 5, "channel", json!({"n": 1, "mute": true}));
    let first = next_of_type(&mut ws, "reply");
    assert_eq!((&first["id"], &first["ok"]), (&json!(5), &json!(true)));
    drop(hangs);
    // (Nothing was being recorded: the end is refused, and the others go on.)
    for (id, ok) in [(1, false), (2, true), (3, true), (4, true)] {
        let r = next_of_type(&mut ws, "reply");
        assert_eq!((&r["id"], &r["ok"]), (&json!(id), &json!(ok)), "{r}");
    }
    stop.store(true, Ordering::Relaxed);
}
