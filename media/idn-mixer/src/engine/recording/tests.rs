//! The recordings' places, desk settings, waveform data and moves on a desk (§M.34).

use super::*;
use idn_common::testing::TempDir;

/// A two-channel desk recording into `folder`, with the library at `library`.
fn desk(name: &str, library: Option<&std::path::Path>, folder: &std::path::Path) -> Console {
    Console::start(ConsoleConfig {
        name: name.into(),
        channels: 2,
        inputs: 2,
        mdns: Some(false),
        recordings: Some(folder.to_owned()),
        library: library.map(std::path::Path::to_owned),
        ..Default::default()
    })
    .unwrap()
}

/// A short recording of both channels, named `name`: its folder's name.
fn take(c: &Console, name: &str) -> String {
    let t = c.record_start(Some(vec![1, 2]), Some(name)).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    c.record_stop().unwrap();
    t
}

/// The `n`th event `name` for recording `recording`, waited for.
fn wait_event(c: &Console, name: &str, recording: &str, n: usize) -> Value {
    let end = Instant::now() + Duration::from_secs(20);
    loop {
        let found: Vec<Value> = c
            .failure_events()
            .newest(100)
            .into_iter()
            .filter(|e| e["event"] == name && e["recording"] == recording)
            .collect();
        if found.len() >= n {
            return found[0].clone();
        }
        assert!(Instant::now() < end, "no {name} for {recording}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn place_of(c: &Console, name: &str) -> Value {
    c.recordings()
        .into_iter()
        .find(|r| r["name"] == name)
        .map_or(Value::Null, |r| r["place"].clone())
}

/// With a library, recordings go in its `Recordings` (marked growing while they record),
/// else in the desk's folder; `recordings_place` chooses; both are listed, each with its
/// place.
#[test]
fn recordings_go_to_the_library_by_default() {
    let (lib, folder) = (TempDir::new("mixer-lib"), TempDir::new("mixer-lib-folder"));
    let c = desk("Places test", Some(lib.path()), folder.path());
    let in_lib = lib.join(idn_library::recording::FOLDER);
    assert_eq!(c.recordings_dir(), in_lib);
    let t = c.record_start(Some(vec![1, 2]), Some("Sunday")).unwrap();
    let lock = in_lib.join(&t).join(idn_library::recording::LOCK);
    assert!(lock.is_file(), "growing while it records");
    std::thread::sleep(Duration::from_millis(300));
    c.record_stop().unwrap();
    assert!(!lock.exists(), "let go at the stop");
    assert!(in_lib.join(&t).join(crate::record::SESSION).is_file());
    c.desk(&json!({"recordings_place": "folder"})).unwrap();
    assert_eq!(c.recordings_dir(), folder.path().to_path_buf());
    let f = take(&c, "Rehearsal");
    assert!(folder.join(&f).join(crate::record::SESSION).is_file());
    assert_eq!(
        (place_of(&c, &t), place_of(&c, &f)),
        (json!("library"), json!("folder"))
    );
    assert!(c.desk(&json!({"recordings_place": "cloud"})).is_err());
    // A snapshot recalled leaves the place as the desk has it.
    c.snapshot_save("S").unwrap();
    c.desk(&json!({"recordings_place": "library", "record_format": "pcm24"}))
        .unwrap();
    c.snapshot_recall("S").unwrap();
    let s = c.settings();
    assert_eq!(
        (s.recordings_place.as_str(), s.record_format.as_str()),
        ("library", "pcm24")
    );
    // Without a library: the folder, whatever the setting; only its recordings listed.
    c.use_library(None);
    assert_eq!(c.recordings_dir(), folder.path().to_path_buf());
    assert_eq!(c.recordings().len(), 1);
    c.use_library(Some(lib.path().to_owned()));
    assert_eq!(c.recordings().len(), 2);
    // Each found wherever it is.
    assert!(c.markers(&t).is_ok() && c.markers(&f).is_ok());
    let pcm = take(&c, "In 24 bits");
    let session: Value = serde_json::from_slice(
        &std::fs::read(in_lib.join(&pcm).join(crate::record::SESSION)).unwrap(),
    )
    .unwrap();
    assert_eq!(
        (session["format"].as_str(), session["desk"].as_str()),
        (Some("pcm24"), Some("Places test"))
    );
}

/// The desk's settings as it started and as it stopped, kept with the recording, read
/// back (while locked too) and saved as a snapshot equal to one saved from the desk.
#[test]
fn desk_settings_kept_with_a_recording() {
    let folder = TempDir::new("mixer-rec-desk");
    let c = desk("Desk settings test", None, folder.path());
    c.set_fader(1, -10.0).unwrap();
    let t = c.record_start(Some(vec![1, 2]), Some("Take")).unwrap();
    assert!(folder.join(&t).join(crate::record::DESK).is_file());
    std::thread::sleep(Duration::from_millis(200));
    c.set_fader(1, -3.0).unwrap();
    c.record_stop().unwrap();
    assert!(folder.join(&t).join(crate::record::DESK_END).is_file());
    let start = c.recording_desk(&t, false).unwrap();
    let end = c.recording_desk(&t, true).unwrap();
    assert_eq!(start["channels"][0]["fader"], json!(-10.0));
    assert_eq!(end["channels"][0]["fader"], json!(-3.0));
    c.snapshot_save_with("Now", true).unwrap();
    c.snapshot_from_recording(&t, "From end", true, true)
        .unwrap();
    c.snapshot_from_recording(&t, "From start", false, false)
        .unwrap();
    let snaps = c.shared.snapshots.lock_ok().clone();
    // (But where each channel is placed: the desk places a channel by itself the first
    // time its input is routed, which may come between the stop and the save.)
    let json_of = |n: &str| {
        let mut s = snaps[n].clone();
        s.channels.iter_mut().for_each(|c| c.shown = None);
        serde_json::to_value(&s).unwrap()
    };
    assert_eq!(json_of("From end"), json_of("Now"));
    assert_eq!(snaps["From start"].channels[0].fader, -10.0);
    assert!(!snaps["From start"].includes_iem);
    // Asked over the API (its answer), while locked too.
    c.lock(true);
    let a = c
        .command_answer_as(
            &idn_web::Who::host("Booth"),
            "recording_desk",
            &json!({"recording": t}),
        )
        .unwrap();
    assert_eq!(a["desk"]["channels"][0]["fader"], json!(-10.0));
    let e = c
        .command_as(
            &idn_web::Who::host("Booth"),
            "snapshot_from_recording",
            &json!({"recording": t, "name": "X"}),
        )
        .unwrap_err();
    assert!(e.contains("locked"), "{e}");
    c.lock(false);
    assert!(c.recording_desk("Nope", false).is_err());
    assert!(c.recording_desk("../Take", false).is_err());
    assert!(c.snapshot_from_recording(&t, "", false, false).is_err());
}

/// Peaks read while it records (growing) and after; a range; made again when gone, and
/// made for a folder of other WAVs; refused for the recording being made.
#[test]
fn peaks_of_a_recording() {
    let folder = TempDir::new("mixer-rec-peaks");
    let c = desk("Peaks test", None, folder.path());
    let t = c.record_start(Some(vec![1, 2]), Some("Take")).unwrap();
    assert!(c.peaks_make(&t).is_err(), "written as it records");
    let end = Instant::now() + Duration::from_secs(10);
    let growing = loop {
        // (Flushed about once a second's worth.)
        if let Ok(p) = c.peaks(&t, 1, None, None, None)
            && p["frames"].as_u64() > Some(0)
        {
            break p;
        }
        assert!(Instant::now() < end, "no peaks while recording");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(growing["growing"], true);
    c.record_stop().unwrap();
    let p = c.peaks(&t, 1, None, None, None).unwrap();
    let frames = p["frames"].as_u64().unwrap();
    assert!(frames >= 1000);
    assert_eq!(
        (&p["growing"], &p["level"], &p["from"]),
        (&json!(false), &json!(4096), &json!(0))
    );
    assert_eq!(
        p["min"].as_array().unwrap().len() as u64,
        frames.div_ceil(4096)
    );
    let r = c.peaks(&t, 2, Some(256), Some(300), Some(1000)).unwrap();
    assert_eq!((&r["level"], &r["from"]), (&json!(256), &json!(256)));
    assert_eq!(r["max"].as_array().unwrap().len(), 3);
    assert!(c.peaks(&t, 9, None, None, None).is_err(), "no track 9");
    assert_eq!(c.recordings()[0]["peaks"], true);
    // Gone: said, and made again as they were.
    let files = crate::record::track_files(&folder.join(&t)).unwrap();
    for (_, f) in &files {
        std::fs::remove_file(crate::record::peaks::path_for(f)).unwrap();
    }
    let e = c.peaks(&t, 1, None, None, None).unwrap_err();
    assert!(e.contains("peaks_make"), "{e}");
    c.peaks_make(&t).unwrap();
    wait_event(&c, "peaks_done", &t, 1);
    assert_eq!(c.peaks(&t, 1, None, None, None).unwrap(), p);
    // A folder of other WAVs: numbered by name, made in the background.
    let other = folder.join("Imported");
    std::fs::create_dir_all(&other).unwrap();
    for (f, ch) in [("a.wav", 1u16), ("b.wav", 2)] {
        let mut w = idn_common::wav::WavWriter::create(
            &other.join(f),
            idn_common::pcm::Pcm::I24,
            ch,
            48_000,
        )
        .unwrap();
        w.write(&vec![0.25; 9600 * usize::from(ch)]).unwrap();
        w.sync().unwrap();
    }
    let listed = |name: &str| {
        c.recordings()
            .into_iter()
            .find(|r| r["name"] == name)
            .unwrap()
    };
    assert_eq!(listed("Imported")["peaks"], false);
    c.peaks_make("Imported").unwrap();
    wait_event(&c, "peaks_done", "Imported", 1);
    assert_eq!(listed("Imported")["peaks"], true);
    let b = c.peaks("Imported", 2, Some(65_536), None, None).unwrap();
    assert_eq!((&b["frames"], &b["max"]), (&json!(9600), &json!([32])));
    assert!(c.peaks_make("Nope").is_err());
}

/// A finished recording moved to the folder and back (events at each end); refused when
/// the other place has its name, and while it records.
#[test]
fn recordings_move_between_places() {
    let (lib, folder) = (
        TempDir::new("mixer-move-lib"),
        TempDir::new("mixer-move-folder"),
    );
    let c = desk("Move test", Some(lib.path()), folder.path());
    let in_lib = lib.join(idn_library::recording::FOLDER);
    let t = take(&c, "Take");
    assert!(c.recording_move(&t, "library").is_err(), "there already");
    assert!(c.recording_move(&t, "cloud").is_err());
    c.recording_move(&t, "folder").unwrap();
    let e = wait_event(&c, "recording_moved", &t, 1);
    assert_eq!(e["to"], "folder");
    assert!(folder.join(&t).join(crate::record::SESSION).is_file());
    assert!(!in_lib.join(&t).exists());
    assert_eq!(place_of(&c, &t), json!("folder"));
    std::fs::create_dir_all(in_lib.join(&t)).unwrap();
    let e = c.recording_move(&t, "library").unwrap_err();
    assert!(e.contains("already"), "{e}");
    std::fs::remove_dir(in_lib.join(&t)).unwrap();
    c.recording_move(&t, "library").unwrap();
    wait_event(&c, "recording_moved", &t, 2);
    assert!(in_lib.join(&t).join(crate::record::SESSION).is_file());
    assert_eq!(place_of(&c, &t), json!("library"));
    assert!(
        c.peaks(&t, 1, None, None, None).is_ok(),
        "its peaks went with it"
    );
    let live = c.record_start(Some(vec![1, 2]), Some("Live")).unwrap();
    let e = c.recording_move(&live, "folder").unwrap_err();
    assert!(e.contains("being made"), "{e}");
    c.record_stop().unwrap();
}

/// The soundcheck's section loop by markers or by seconds, shown in the state and let go;
/// a range backwards or too short to loop, a marker the recording hasn't and a speed out
/// of range refused.
#[test]
fn soundcheck_loop_by_markers_or_seconds() {
    use crate::record::markers::MarkerFields;
    let folder = TempDir::new("mixer-sc-loop");
    let c = desk("Loop test", None, folder.path());
    let e = c
        .soundcheck_loop(&json!({"from": 0.02, "to": 0.1}))
        .unwrap_err();
    assert!(e.contains("no soundcheck"), "{e}");
    let t = take(&c, "Loop take");
    let a = c
        .marker_add(&t, 0.02, MarkerFields::default(), None)
        .unwrap();
    let b = c
        .marker_add(&t, 0.1, MarkerFields::default(), None)
        .unwrap();
    c.soundcheck(Some(&t)).unwrap();
    c.command(
        "soundcheck_loop",
        &json!({"from": {"marker": a.id}, "to": {"marker": b.id}, "speed": 0.75}),
    )
    .unwrap();
    let st = c.state();
    let s = &st["soundcheck"]["section"];
    assert_eq!(s["speed"], 0.75);
    let near = |v: &Value, want: f64| v.as_f64().is_some_and(|x| (x - want).abs() < 1e-6);
    assert!(near(&s["from"], 0.02) && near(&s["to"], 0.1), "{s}");
    for bad in [
        json!({"from": 0.1, "to": 0.02}),
        json!({"from": 0.02, "to": 0.03}),
        json!({"from": {"marker": 99}, "to": 0.1}),
        json!({"from": 0.02, "to": 0.1, "speed": 2.0}),
        json!({"to": 0.1}),
        json!({"from": -1.0, "to": 0.1}),
    ] {
        assert!(c.command("soundcheck_loop", &bad).is_err(), "{bad}");
    }
    assert_eq!(c.state()["soundcheck"]["section"]["speed"], 0.75, "kept");
    // An end past the recording's: its end.
    c.command("soundcheck_loop", &json!({"from": 0.02, "to": 99.0}))
        .unwrap();
    let st = c.state();
    let sc = &st["soundcheck"];
    assert_eq!(sc["section"]["to"], sc["seconds"]);
    assert_eq!(sc["section"]["speed"], 1.0);
    c.command("soundcheck_loop", &json!({"on": false})).unwrap();
    assert!(c.state()["soundcheck"]["section"].is_null());
    // Locked, as the transport is.
    assert_eq!(
        crate::engine::works_locked("soundcheck_loop"),
        crate::engine::works_locked("soundcheck_transport")
    );
    c.soundcheck(None).unwrap();
}
