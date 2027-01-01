//! The recordings' places, desk settings, waveform data and moves on a desk (§M.34).

use super::*;
use idn_common::testing::TempDir;

/// A two-channel desk recording into `folder`, with the library at `library`.
fn desk(name: &str, library: Option<&std::path::Path>, folder: &std::path::Path) -> Console {
    if let Some(l) = library {
        // (A library's folder has its hidden one: an empty mount point none.)
        std::fs::create_dir_all(l.join(idn_library::META_DIR)).unwrap();
    }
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

/// While the library's disk isn't there a recording, a move and its place's problem say
/// so, and nothing is made in the empty mount point; back, it records again.
#[test]
fn nothing_is_recorded_in_an_empty_mount_point() {
    use idn_common::code::LIBRARY_AWAY;
    let (lib, folder) = (
        TempDir::new("mixer-away"),
        TempDir::new("mixer-away-folder"),
    );
    let c = desk("Away test", Some(lib.path()), folder.path());
    c.desk(&json!({"recordings_place": "folder"})).unwrap();
    let own = take(&c, "Own");
    c.desk(&json!({"recordings_place": "library"})).unwrap();
    let meta = lib.join(idn_library::META_DIR);
    std::fs::remove_dir(&meta).unwrap();
    let e = c.record_start(Some(vec![1]), Some("Lost")).unwrap_err();
    assert_eq!(e, LIBRARY_AWAY);
    assert_eq!(c.recording_move(&own, "library").unwrap_err(), LIBRARY_AWAY);
    assert_eq!(std::fs::read_dir(lib.path()).unwrap().count(), 0);
    let look = problems::look(&c.shared);
    let (path, why) = look.record_away.unwrap();
    assert_eq!(path, c.recordings_dir().to_string_lossy());
    assert_eq!(why, LIBRARY_AWAY);
    std::fs::create_dir(&meta).unwrap();
    assert!(problems::look(&c.shared).record_away.is_none());
    take(&c, "Found");
}

/// A desk started while the disk of its recordings folder is away refuses to record in the
/// empty mount point, and says it as its problem; it records once something is put there.
#[test]
fn a_disk_away_since_before_the_start_is_known() {
    use idn_common::code::FOLDER_AWAY;
    let (state, disk) = (
        TempDir::new("mixer-disk-away"),
        TempDir::new("mixer-disk-away-mount"),
    );
    let takes = disk.join("takes");
    // (As kept while a disk was mounted at `disk`, where none is.)
    let kept = json!({takes.to_str().unwrap(): disk.path().to_str().unwrap()});
    let file = state.join(idn_library::recording::DISKS_FILE);
    std::fs::write(file, kept.to_string()).unwrap();
    let c = Console::start(ConsoleConfig {
        name: "Disk away test".into(),
        channels: 2,
        inputs: 2,
        mdns: Some(false),
        recordings: Some(takes.clone()),
        state_dir: Some(state.to_path_buf()),
        ..Default::default()
    })
    .unwrap();
    let e = c.record_start(Some(vec![1]), Some("Lost")).unwrap_err();
    assert!(e.ends_with(FOLDER_AWAY), "{e}");
    assert!(!takes.exists());
    let (path, why) = problems::look(&c.shared).record_away.unwrap();
    assert_eq!((path.as_str(), why), (takes.to_str().unwrap(), e));
    std::fs::create_dir_all(takes.join("here")).unwrap();
    assert!(problems::look(&c.shared).record_away.is_none());
    take(&c, "Found");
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
        if let Ok(p) = c.peaks(&t, 1, None, None, None, None)
            && p["frames"].as_u64() > Some(0)
        {
            break p;
        }
        assert!(Instant::now() < end, "no peaks while recording");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(growing["growing"], true);
    c.record_stop().unwrap();
    let p = c.peaks(&t, 1, None, None, None, None).unwrap();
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
    let r = c
        .peaks(&t, 2, Some(256), Some(300), Some(1000), None)
        .unwrap();
    assert_eq!((&r["level"], &r["from"]), (&json!(256), &json!(256)));
    assert_eq!(r["max"].as_array().unwrap().len(), 3);
    assert!(
        c.peaks(&t, 9, None, None, None, None).is_err(),
        "no track 9"
    );
    assert_eq!(c.recordings()[0]["peaks"], true);
    // Gone: said, and made again as they were.
    let files = idn_library::recording::RecordingFolder::new(&folder.join(&t))
        .track_files()
        .unwrap();
    for (_, f) in &files {
        std::fs::remove_file(crate::record::peaks::path_for(f)).unwrap();
    }
    let e = c.peaks(&t, 1, None, None, None, None).unwrap_err();
    assert!(e.contains("peaks_make"), "{e}");
    c.peaks_make(&t).unwrap();
    wait_event(&c, "peaks_done", &t, 1);
    assert_eq!(c.peaks(&t, 1, None, None, None, None).unwrap(), p);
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
    let b = c
        .peaks("Imported", 2, Some(65_536), None, None, None)
        .unwrap();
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
        c.peaks(&t, 1, None, None, None, None).is_ok(),
        "its peaks went with it"
    );
    let live = c.record_start(Some(vec![1, 2]), Some("Live")).unwrap();
    let e = c.recording_move(&live, "folder").unwrap_err();
    assert!(e.contains("being made"), "{e}");
    c.record_stop().unwrap();
}

/// A name is one recording's, whichever place each is in: a new one asked for with a name
/// the other place has gets the next.
#[test]
fn a_name_taken_in_the_other_place_is_not_given_again() {
    let (lib, folder) = (
        TempDir::new("mixer-name-lib"),
        TempDir::new("mixer-name-folder"),
    );
    let c = desk("Name test", Some(lib.path()), folder.path());
    assert_eq!(take(&c, "Take"), "Take");
    c.desk(&json!({"recordings_place": "folder"})).unwrap();
    let live = c.record_start(Some(vec![1, 2]), Some("Take")).unwrap();
    assert_eq!(live, "Take (2)");
    // (The one being made is the one its name finds.)
    assert_eq!(c.recording_dir(&live).unwrap(), folder.join(&live));
    c.record_stop().unwrap();
}

/// A desk that closes while it records ends the recording as a stop does: with its settings
/// as it stopped.
#[test]
fn a_desk_closed_while_it_records_keeps_its_end_settings() {
    let folder = TempDir::new("mixer-rec-closed");
    let c = desk("Closed test", None, folder.path());
    let t = c.record_start(Some(vec![1, 2]), Some("Take")).unwrap();
    c.set_fader(1, -3.0).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    drop(c);
    let dir = folder.join(&t);
    let end: Value =
        serde_json::from_slice(&std::fs::read(dir.join(crate::record::DESK_END)).unwrap()).unwrap();
    assert_eq!(end["channels"][0]["fader"], json!(-3.0));
    assert!(!dir.join(idn_library::recording::LOCK).exists());
}

/// The mixes and edits a desk keeps for a recording are that one's by its id: they stay
/// with it when it is renamed, and a later recording of its name has none of them. They go
/// with it when it is deleted, but not while a copy of it is there.
#[test]
fn local_mixes_are_one_recordings_not_a_names() {
    use crate::record::moves::Version;
    let folder = TempDir::new("mixer-rec-id");
    let state = TempDir::new("mixer-rec-id-state");
    let c = Console::start(ConsoleConfig {
        name: "Id test".into(),
        channels: 2,
        inputs: 2,
        mdns: Some(false),
        recordings: Some(folder.path().to_owned()),
        state_dir: Some(state.path().to_owned()),
        ..Default::default()
    })
    .unwrap();
    let mixes = |name: &str| {
        c.recordings()
            .into_iter()
            .find(|r| r["name"] == name)
            .map(|r| r["mixes"].clone())
    };
    let mine = json!([{"name": "mine", "store": "local"}]);
    take(&c, "Take");
    let local = c.local_versions(folder.join("Take"));
    Version::new("mine", 48_000).save(&local).unwrap();
    assert_eq!(mixes("Take"), Some(mine.clone()));
    // Taken away by another program, and its name given again.
    let away = folder.join("Away");
    std::fs::rename(folder.join("Take"), &away).unwrap();
    take(&c, "Take");
    assert_eq!(mixes("Take"), Some(json!([])));
    assert_eq!(mixes("Away"), Some(mine.clone()));
    c.recording_rename("Away", "Sunday").unwrap();
    assert_eq!(mixes("Sunday"), Some(mine.clone()));
    // A copy made by hand has them too: deleting one leaves them to the other.
    let copy = folder.join("Copy");
    std::fs::create_dir(&copy).unwrap();
    for e in std::fs::read_dir(folder.join("Sunday")).unwrap() {
        let e = e.unwrap();
        std::fs::copy(e.path(), copy.join(e.file_name())).unwrap();
    }
    c.recording_delete("Copy").unwrap();
    assert_eq!(mixes("Sunday"), Some(mine));
    c.recording_delete("Sunday").unwrap();
    assert!(!local.exists());
}

/// What a move or a deletion cut short left in the recordings' folder is no recording and
/// is taken away as a desk starts; the recordings stay.
#[test]
fn what_a_move_cut_short_left_is_cleared_at_the_start() {
    let folder = TempDir::new("mixer-left-folder");
    let half = |name: &str| {
        let dir = folder.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(crate::record::SESSION), b"{}").unwrap();
        // (Its hold, held by nobody.)
        std::fs::write(dir.join("moving.lock"), b"").unwrap();
        dir
    };
    let (moving, deleting, kept) = (half(".moving-Take"), half(".deleting-Old"), half("Take"));
    let c = desk("Left test", None, folder.path());
    idn_common::testing::wait_for("cleared", Duration::from_secs(20), || {
        !moving.exists() && !deleting.exists()
    });
    assert!(kept.is_dir());
    drop(c);
}

/// A finished recording of the desk's own folder renamed and deleted; refused while it
/// is being made or loaded in the soundcheck, for a name taken, and for one in the
/// library. The one being made is listed (growing), each entry with its tracks' channel
/// numbers, size and start; a soundcheck of it is refused with why.
#[test]
fn a_folder_recording_is_renamed_and_deleted() {
    let (lib, folder) = (
        TempDir::new("mixer-ren-lib"),
        TempDir::new("mixer-ren-folder"),
    );
    let c = desk("Rename test", Some(lib.path()), folder.path());
    c.desk(&json!({"recordings_place": "folder"})).unwrap();
    let live = c.record_start(Some(vec![1, 2]), Some("Take")).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let listed = |name: &str| c.recordings().into_iter().find(|r| r["name"] == name);
    let l = listed(&live).expect("the one being made is listed");
    assert_eq!(
        (&l["growing"], &l["place"]),
        (&json!(true), &json!("folder"))
    );
    assert_eq!(l["channels"][1]["channel"], 2);
    assert!(l["start"].is_string(), "{l}");
    let e = c.soundcheck(Some(&live)).unwrap_err();
    assert!(e.contains("still being recorded"), "{e}");
    for e in [
        c.recording_rename(&live, "Other").unwrap_err(),
        c.recording_delete(&live).unwrap_err(),
    ] {
        assert!(e.contains("being made"), "{e}");
    }
    c.record_stop().unwrap();
    let l = listed(&live).unwrap();
    assert_eq!(l["growing"], false);
    assert!(l["bytes"].as_u64().unwrap() > 0, "{l}");
    let second = take(&c, "Second");
    // Loaded in the soundcheck: refused; a name taken, or no name: refused.
    c.soundcheck(Some(&live)).unwrap();
    assert!(
        c.recording_rename(&live, "Other")
            .unwrap_err()
            .contains("soundcheck")
    );
    assert!(
        c.recording_delete(&live)
            .unwrap_err()
            .contains("soundcheck")
    );
    c.soundcheck(None).unwrap();
    assert!(
        c.recording_rename(&live, &second)
            .unwrap_err()
            .contains("already")
    );
    // (Nor one Windows can't hold.)
    for bad in ["", "a/b", ".hidden", " padded ", "CON", "a?", "a."] {
        assert!(c.recording_rename(&live, bad).is_err(), "{bad:?}");
    }
    // One that has such a name already is renamed out of it.
    #[cfg(unix)]
    {
        std::fs::rename(folder.join(&live), folder.join("a?")).unwrap();
        c.recording_rename("a?", &live).unwrap();
    }
    c.command(
        "recording_rename",
        &json!({"recording": live, "name": "First service"}),
    )
    .unwrap();
    assert!(listed(&live).is_none());
    assert!(listed("First service").is_some());
    assert!(
        folder
            .join("First service")
            .join(crate::record::SESSION)
            .is_file()
    );
    c.soundcheck(Some("First service")).unwrap();
    c.soundcheck(None).unwrap();
    c.command("recording_delete", &json!({"recording": "First service"}))
        .unwrap();
    assert!(listed("First service").is_none());
    assert!(!folder.join("First service").exists());
    assert!(
        c.recording_delete("First service")
            .unwrap_err()
            .contains("no recording")
    );
    // One in the library is the library's to rename and delete.
    c.recording_move(&second, "library").unwrap();
    wait_event(&c, "recording_moved", &second, 1);
    assert!(c.recording_delete(&second).unwrap_err().contains("library"));
    assert!(
        c.recording_rename(&second, "X")
            .unwrap_err()
            .contains("library")
    );
}

/// A copy still being fetched of a finished recording (its mark says how long it will
/// be): a place past what is there is taken as asked, playing waits there, and goes on
/// from there once the files reach it; a place past its whole length is its end.
#[test]
fn a_place_past_what_is_fetched_is_waited_at() {
    use crate::record::Transport;
    let root = TempDir::new("mixer-fetching");
    let rate = 48_000u32;
    let dir = root.join("Sunday");
    std::fs::create_dir_all(&dir).unwrap();
    let session = json!({"rate": rate, "tracks": [
        {"channel": 1, "name": "Pastor", "input": 1, "file": "01 Pastor.wav"},
    ]});
    std::fs::write(dir.join(crate::record::SESSION), session.to_string()).unwrap();
    idn_library::recording::mark_fetching(&dir, 2.0).unwrap();
    let mut w = idn_common::wav::WavWriter::create(
        &dir.join("01 Pastor.wav"),
        idn_common::pcm::Pcm::F32,
        1,
        rate,
    )
    .unwrap();
    put(&mut w, 24_000);
    w.sync().unwrap();
    let c = Console::start_offline(crate::engine::OfflineConfig {
        recording: dir.clone(),
        state_dir: Some(root.join("state")),
        exports: Some(root.join("exports")),
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let sc = || c.state()["soundcheck"].clone();
    assert_eq!(sc()["seconds_whole"], 2.0, "{}", sc());
    c.soundcheck_transport(Transport::Locate(1.5)).unwrap();
    c.soundcheck_transport(Transport::Play).unwrap();
    until("waits at the place asked for", || sc()["waiting"] == true);
    std::thread::sleep(Duration::from_millis(700));
    assert_eq!(sc()["position"], 1.5, "{}", sc());
    assert_eq!(
        (&sc()["playing"], &sc()["ended"]),
        (&json!(true), &json!(false))
    );
    // The files reach it: played from there on.
    put(&mut w, 62_400);
    until("goes on from there", || {
        sc()["position"]
            .as_f64()
            .is_some_and(|p| p > 1.55 && p < 1.85)
    });
    // Past its whole length: its end.
    c.soundcheck_transport(Transport::Locate(9.0)).unwrap();
    assert_eq!(sc()["position"], 2.0);
    // Fetched whole: the mark gone, followed no more, no length to come.
    put(&mut w, 9_600);
    w.sync().unwrap();
    idn_library::recording::clear_growing(&dir).unwrap();
    until("finished", || sc()["following"] == false);
    assert!(sc()["seconds_whole"].is_null());
    assert_eq!(sc()["seconds"], 2.0);
}

/// Waits for `ok`, 10 s at most.
fn until(what: &str, mut ok: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(10);
    while !ok() {
        assert!(Instant::now() < end, "{what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A track's next `n` samples on the disk, as a recorder's writer puts them there: its
/// header not brought up to date.
fn put(w: &mut idn_common::wav::WavWriter<std::io::BufWriter<std::fs::File>>, n: usize) {
    use std::io::Write as _;
    w.write(&vec![0.25; n]).unwrap();
    w.get_mut().flush().unwrap();
}

/// An offline desk follows a recording another desk is still making (§M.36): its length
/// the shortest track's on the disk (not what the headers say), growing as more comes;
/// playing waits at the end of what is there and goes on by itself; the recording desk's
/// markers read as they change, the follower's own marker commands refused; an export
/// held to what is there; and once the growing mark goes, followed no more
/// (`recording_finished`), the soundcheck stopped at the end, markers placed again.
#[test]
fn an_offline_desk_follows_a_recording_being_made() {
    use crate::record::Transport;
    use crate::record::markers::{MarkerFields, MarkerList};
    let root = TempDir::new("mixer-follow");
    let rate = 48_000u32;
    let dir = root.join("Sunday");
    std::fs::create_dir_all(&dir).unwrap();
    let session = json!({"rate": rate, "tracks": [
        {"channel": 1, "name": "Pastor", "input": 1, "file": "01 Pastor.wav"},
        {"channel": 2, "name": "Keys", "input": 2, "file": "02 Keys.wav"},
    ]});
    std::fs::write(dir.join(crate::record::SESSION), session.to_string()).unwrap();
    idn_library::recording::mark_growing(&dir).unwrap();
    let mut w: Vec<_> = ["01 Pastor.wav", "02 Keys.wav"]
        .iter()
        .map(|f| {
            idn_common::wav::WavWriter::create(&dir.join(f), idn_common::pcm::Pcm::F32, 1, rate)
                .unwrap()
        })
        .collect();
    // Half a second each, the headers saying so; then more on the disk than they say, the
    // second track behind the first.
    for t in &mut w {
        put(t, 24_000);
        t.sync().unwrap();
    }
    put(&mut w[0], 4_800);
    put(&mut w[1], 2_400);
    let c = Console::start_offline(crate::engine::OfflineConfig {
        recording: dir.clone(),
        state_dir: Some(root.join("state")),
        exports: Some(root.join("exports")),
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    assert!(c.following());
    let frames = || {
        c.shared
            .soundcheck
            .lock_ok()
            .as_ref()
            .map_or(0, crate::record::Soundcheck::frames)
    };
    assert_eq!(frames(), 26_400, "the shortest track, by its size");
    assert_eq!(c.state()["soundcheck"]["following"], true);
    // Played to the end of what is there: waiting there, neither ended nor stopped.
    c.soundcheck_transport(Transport::Play).unwrap();
    until("waits at the end", || {
        c.state()["soundcheck"]["waiting"] == true
    });
    let sc = c.state()["soundcheck"].clone();
    assert_eq!(
        (&sc["playing"], &sc["ended"]),
        (&json!(true), &json!(false))
    );
    assert!(sc["position"].as_f64().unwrap() <= 0.55, "{sc}");
    // More comes: the length grows and playing goes on by itself, past the old end.
    put(&mut w[0], 24_000 - 2_400);
    put(&mut w[1], 24_000);
    until("grows", || frames() == 50_400);
    until("goes on", || {
        c.state()["soundcheck"]["position"].as_f64() > Some(0.6)
    });
    // The recording desk's markers, as they change; the follower's own refused.
    let mut l = MarkerList::new(rate);
    let fields = MarkerFields {
        name: Some("Sermon".into()),
        ..Default::default()
    };
    l.add(24_000, fields, None).unwrap();
    l.save(&dir).unwrap();
    let e = wait_event(&c, "marker_added", "Sunday", 1);
    assert_eq!(e["marker"]["name"], "Sermon");
    let e = c
        .marker_add("Sunday", 0.1, MarkerFields::default(), None)
        .unwrap_err();
    assert!(e.contains("add markers on its desk"), "{e}");
    // An export to past the end: held to what is there; one wholly past it refused.
    let id = c
        .render(&json!({"from": 0.25, "to": 99.0, "what": "tracks"}))
        .unwrap();
    until("the export ends", || {
        c.render_state()["last"]["id"] == id["id"]
    });
    let last = c.render_state()["last"].clone();
    assert_eq!(last["ok"], true, "{last}");
    assert_eq!(
        (&last["from_s"], &last["to_s"]),
        (&json!(0.25), &json!(1.05))
    );
    let e = c.render(&json!({"from": 50.0})).unwrap_err();
    assert!(e.contains("nothing in that range"), "{e}");
    // The recording stops: its headers made true, then the mark let go.
    for t in &mut w {
        t.sync().unwrap();
    }
    drop(w);
    idn_library::recording::clear_growing(&dir).unwrap();
    until("followed no more", || !c.following());
    let e = wait_event(&c, "recording_finished", "Sunday", 1);
    assert_eq!(e["seconds"], 1.05);
    until("stopped at the end", || {
        let sc = c.state()["soundcheck"].clone();
        sc["playing"] == false && sc["ended"] == true
    });
    assert_eq!(c.state()["soundcheck"]["following"], false);
    c.marker_add("Sunday", 0.1, MarkerFields::default(), None)
        .unwrap();
}

/// A live desk leaves the markers of a recording another desk is making (its growing mark in
/// the folder both see) to that desk, as an offline one does; once it has ended they are its to
/// change.
#[test]
fn a_live_desk_leaves_another_desks_recordings_markers_alone() {
    use crate::record::markers::MarkerFields;
    let folder = TempDir::new("mixer-others-markers");
    let c = desk("Others markers test", None, folder.path());
    let t = take(&c, "Shared");
    let add = || c.marker_add(&t, 0.02, MarkerFields::default(), None);
    let m = add().unwrap();
    let dir = folder.join(&t);
    idn_library::recording::mark_growing(&dir).unwrap();
    for e in [
        add().unwrap_err(),
        c.marker_set(&t, m.id, MarkerFields::default(), None)
            .unwrap_err(),
        c.marker_delete(&t, m.id).unwrap_err(),
    ] {
        assert!(e.contains("add markers on its desk"), "{e}");
    }
    idn_library::recording::clear_growing(&dir).unwrap();
    add().unwrap();
}

/// A desk never follows a recording a desk of its own program is making: an offline desk
/// on it is refused.
#[test]
fn an_offline_desk_on_its_own_programs_recording_is_refused() {
    let folder = TempDir::new("mixer-follow-own");
    let c = desk("Own recording test", None, folder.path());
    let t = c.record_start(Some(vec![1, 2]), Some("Take")).unwrap();
    let e = Console::start_offline(crate::engine::OfflineConfig {
        recording: folder.join(&t),
        state_dir: Some(folder.join("state")),
        mdns: Some(false),
        ..Default::default()
    })
    .err()
    .expect("refused");
    assert!(e.to_string().contains("never follows"), "{e}");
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
    // Not on a locked desk, as the transport.
    assert!(!crate::engine::works_locked("soundcheck_loop"));
    assert!(!crate::engine::works_locked("soundcheck_transport"));
    c.soundcheck(None).unwrap();
}

/// What a recording is in use for, and what each use forbids: being made and loaded in the
/// soundcheck.
#[test]
fn a_recording_in_use_is_kept_from_what_would_disturb_it() {
    let folder = TempDir::new("mixer-in-use");
    let c = desk("In use test", None, folder.path());
    let all = [
        To::TakeAway,
        To::Taken,
        To::MakePeaks,
        To::ChangeMoves,
        To::ChangeEdit,
        To::StoreEdit,
        To::Use,
    ];
    let refused = |dir: &std::path::Path| -> Vec<(To, String)> {
        all.into_iter()
            .filter_map(|to| Some((to, c.in_use(dir, to)?)))
            .collect()
    };
    let t = c.record_start(Some(vec![1, 2]), Some("Take")).unwrap();
    let dir = folder.join(&t);
    assert_eq!(
        refused(&dir),
        [
            (
                To::TakeAway,
                "the recording is being made (stop the recording first)".to_owned()
            ),
            (
                To::MakePeaks,
                "the recording is being made: its peaks are written as it records".to_owned()
            ),
            (
                To::ChangeMoves,
                "the recording is being made: its moves are written as it records (a mix \
                 version can be written: version)"
                    .to_owned()
            ),
        ]
    );
    std::thread::sleep(Duration::from_millis(300));
    c.record_stop().unwrap();
    assert!(refused(&dir).is_empty());
    c.soundcheck(Some(&t)).unwrap();
    let loaded = "the recording is loaded in the soundcheck (soundcheck with no name ends it)";
    assert_eq!(refused(&dir), [(To::TakeAway, loaded.to_owned())]);
    assert_eq!(c.recording_delete(&t).unwrap_err(), loaded);
    c.soundcheck(None).unwrap();
    c.recording_delete(&t).unwrap();
    assert!(!dir.exists());
}

/// A desk that starts puts right the recordings its own folder has left unfinished: the
/// track's header says what the file holds and the mark is gone, with nothing opened. One
/// whose mark is fresh (it may be being made) is left, and told to be looked at again; so
/// is one being moved, and a move's hidden folder is never touched.
#[test]
fn a_starting_desk_puts_right_what_its_folder_has_left_unfinished() {
    let root = TempDir::new("mixer-left-unfinished");
    let make = |name: &str, stale: bool| {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let session = json!({"rate": 48_000, "tracks": [
            {"channel": 1, "name": "Pastor", "input": 1, "file": "01 Pastor.wav"},
        ]});
        std::fs::write(dir.join(crate::record::SESSION), session.to_string()).unwrap();
        idn_library::recording::mark_growing(&dir).unwrap();
        let path = dir.join("01 Pastor.wav");
        let mut w = idn_common::wav::WavWriter::create(&path, idn_common::pcm::Pcm::F32, 1, 48_000)
            .unwrap();
        put(&mut w, 4_800);
        w.sync().unwrap();
        // (More than the header says, its desk then killed: the writer never finished.)
        put(&mut w, 4_800);
        std::mem::forget(w);
        if stale {
            let then = std::time::SystemTime::now() - Duration::from_secs(300);
            for e in std::fs::read_dir(&dir).unwrap().flatten() {
                let f = std::fs::File::options().write(true).open(e.path()).unwrap();
                f.set_modified(then).unwrap();
            }
        }
        dir
    };
    let marked =
        |dir: &std::path::Path| !idn_library::recording::RecordingFolder::new(dir).finished();
    let data_bytes = |dir: &std::path::Path| {
        let b = std::fs::read(dir.join("01 Pastor.wav")).unwrap();
        let at = b.windows(4).position(|w| w == b"data").unwrap() + 4;
        u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
    };
    let (old, fresh) = (make("Old", true), make("Fresh", false));
    let (moved, hidden) = (make("Moved", true), make(".moving-Other", true));
    assert_eq!(data_bytes(&old), 4_800 * 4, "the header behind the file");
    let moving = Mutex::new(std::collections::BTreeSet::from([moved.clone()]));
    assert!(
        super::places::finish_all_left(&root, &moving),
        "one to look at again"
    );
    assert!(!marked(&old) && marked(&fresh) && marked(&moved) && marked(&hidden));
    assert_eq!(data_bytes(&old), 9_600 * 4);
    // A desk's start does it by itself.
    let again = make("Again", true);
    let _c = desk("left-unfinished", None, &root);
    until("put right at the start", || !marked(&again));
    assert_eq!(data_bytes(&again), 9_600 * 4);
    assert!(marked(&fresh), "it may be being made");
}

/// `record_start` and `record_stop` with `wait` false answer without waiting for the disk:
/// the recording is there afterwards, whole, and `record_finished` says how its end went.
#[test]
fn a_recording_started_and_stopped_without_waiting() {
    let dir = TempDir::new("mixer-rec-no-wait");
    let c = desk("NoWait", None, &dir);
    let body = json!({"channels": [1, 2], "name": "Quick", "wait": false});
    c.command("record_start", &body).unwrap();
    assert_eq!(c.state()["record"]["folder"], "Quick");
    assert!(c.record_start(None, None).is_err(), "one at a time");
    std::thread::sleep(Duration::from_millis(300));
    let st = c.record_stop_later().unwrap();
    assert_eq!(
        (&st["folder"], &st["finishing"]),
        (&json!("Quick"), &json!(true))
    );
    assert!(c.record_stop_later().is_err(), "stopped once");
    let done = wait_event(&c, "record_finished", "Quick", 1);
    assert_eq!(
        (&done["error"], &done["ended"]),
        (&Value::Null, &json!(false)),
        "{done}"
    );
    assert!(done["seconds"].as_f64().unwrap() > 0.1, "{done}");
    assert!(c.state()["record"].is_null());
    assert!(dir.join("Quick").join(crate::record::SESSION).exists());
    assert!(!crate::record::made_here(&dir.join("Quick")));
    // The next one starts while nothing waits.
    c.command("record_start", &json!({"wait": false})).unwrap();
    c.command("record_stop", &json!({"wait": false})).unwrap();
    assert!(c.command("record_stop", &json!({"wait": "no"})).is_err());
}

/// A program's log that takes no lines (a pipe nobody reads) holds up neither a recording's
/// start nor its end.
#[test]
fn a_log_that_hangs_holds_up_no_recording() {
    const LONG: Duration = Duration::from_secs(20);
    static PIPE: Mutex<()> = Mutex::new(());
    static HANGS: AtomicBool = AtomicBool::new(false);
    // (The one logger of this process: it hangs on this test's lines only.)
    idn_open_protocol::log::set_logger(|line| {
        if line.contains("Unread pipe") {
            HANGS.store(true, Ordering::Relaxed);
            drop(PIPE.lock_ok());
        }
    });
    let folder = TempDir::new("mixer-log-hangs");
    let c = Arc::new(desk("Hanging log test", None, folder.path()));
    let full = PIPE.lock_ok();
    let (tx, rx) = std::sync::mpsc::channel();
    let asks = {
        let c = c.clone();
        std::thread::spawn(move || {
            let _ = tx.send(c.record_start(Some(vec![1]), Some("Unread pipe")));
            let _ = tx.send(c.record_stop().map(|_| "stopped".to_owned()));
        })
    };
    let answer = || rx.recv_timeout(LONG).expect("no answer");
    assert_eq!(answer().as_deref(), Ok("Unread pipe"));
    assert_eq!(answer().as_deref(), Ok("stopped"));
    idn_common::testing::wait_for("the line at the log", LONG, || {
        HANGS.load(Ordering::Relaxed)
    });
    drop(full);
    asks.join().unwrap();
}
