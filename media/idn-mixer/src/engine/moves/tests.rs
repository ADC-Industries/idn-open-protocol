use super::*;
use crate::engine::{ConsoleConfig, OfflineConfig};
use crate::record::Transport;
use crate::testkit::{self, ended, rms, sine};
use idn_common::testing::{TempDir, wait_for};

const LONG: Duration = Duration::from_secs(20);

/// Channel `ch`'s (from 0) fader moves in the recording in `dir`: each one's sample and
/// value.
fn fader_moves(dir: &Path, ch: usize) -> Vec<(u64, f64)> {
    let log = Log::load(dir, 0).unwrap().expect("a moves file");
    log.moves
        .iter()
        .filter_map(|m| Some((m.at, m.set["channels"][ch.to_string()]["fader"].as_f64()?)))
        .collect()
}

/// While a live desk records, its fader moves are written beside the recording, each at
/// the recording's sample; they are read back, and added to after the stop (not before).
#[test]
fn a_recordings_moves_are_written() {
    let folder = TempDir::new("mixer-moves-live");
    let c = Console::start(ConsoleConfig {
        name: "Moves test".into(),
        channels: 2,
        inputs: 2,
        mdns: Some(false),
        recordings: Some(folder.path().to_owned()),
        ..Default::default()
    })
    .unwrap();
    let rate = u64::from(c.shared.rate);
    let tone: Vec<f32> = (0..480).map(|k| 0.3 * (k as f32 * 0.13).sin()).collect();
    let at = || {
        c.shared
            .recorder
            .lock_ok()
            .as_ref()
            .map_or(0, crate::record::Recorder::position)
    };
    let run_past = |n: u64| {
        wait_for("the recording to run on", LONG, || {
            let _ = c.feed("prog", 1, 48_000, std::slice::from_ref(&tone));
            at() > n
        })
    };
    let t = c.record_start(Some(vec![1]), Some("Moves")).unwrap();
    run_past(rate / 10);
    c.set_fader(1, -10.0).unwrap();
    run_past(at() + rate / 5);
    c.set_fader(1, -20.0).unwrap();
    assert_eq!(c.moves_state()["record"], true);
    assert_eq!(c.moves_state()["recording"], t.as_str());
    let refused = c
        .moves_set(
            &t,
            &[MoveChange {
                at: Some(1),
                at_s: None,
                set: json!({"channels": {"1": {"mute": true}}}),
                release: Vec::new(),
            }],
            None,
            None,
        )
        .unwrap_err();
    assert!(refused.contains("being made"), "{refused}");
    c.record_stop().unwrap();
    assert_eq!(c.moves_state(), Value::Null);
    let dir = folder.join(&t);
    let moves = fader_moves(&dir, 0);
    assert_eq!(moves.len(), 2, "{moves:?}");
    assert_eq!((moves[0].1, moves[1].1), (-10.0, -20.0));
    assert!(moves[0].0 < moves[1].0, "{moves:?}");
    assert!(moves[0].0 >= rate / 10, "{moves:?}");
    // Read back over the API: a channel's control, its places in seconds too.
    let v = c
        .moves(
            &t,
            None,
            None,
            &Select {
                channel: Some(1),
                control: Some("fader".into()),
            },
            None,
        )
        .unwrap();
    assert_eq!(
        (v["base"].as_str(), v["truncated"].as_bool()),
        (Some("desk.json"), Some(false))
    );
    let listed = v["moves"].as_array().unwrap();
    assert_eq!(listed.len(), 2);
    assert_eq!(
        listed[1]["set"],
        json!({"channels": {"0": {"fader": -20.0}}})
    );
    assert_eq!(
        listed[0]["at_s"].as_f64().unwrap(),
        moves[0].0 as f64 / rate as f64
    );
    let entry = c.recordings().into_iter().find(|r| r["name"] == t.as_str());
    assert_eq!(entry.map(|r| r["moves"].clone()), Some(json!(true)));
    // Added to once finished: the file before kept.
    let n = c
        .moves_set(
            &t,
            &[MoveChange {
                at: None,
                at_s: Some(0.05),
                set: json!({"channels": {"1": {"mute": true}}}),
                release: Vec::new(),
            }],
            None,
            None,
        )
        .unwrap();
    let all = c.moves(&t, None, None, &Select::default(), None).unwrap();
    assert_eq!(n, 3, "{all}");
    assert!(dir.join(mv::BACKUP).is_file());
    // An offline desk's commands, refused here.
    assert!(c.moves_play(true).unwrap_err().contains("offline"));
    assert!(
        c.moves_ignore(
            Select {
                channel: Some(1),
                control: None
            },
            true
        )
        .is_err()
    );
}

/// A recording of two tracks (inputs 1 and 2), 3 s, in `root`: its folder.
fn recording(root: &Path, name: &str, rate: u32) -> PathBuf {
    let n = 3 * rate as usize;
    let (one, two) = (sine(440.0, 0.25, n, rate), sine(880.0, 0.1, n, rate));
    testkit::recording(root, name, rate, [&one, &two])
}

/// Channel 1's stem of an export of 0–2 s, waited for.
fn stem_of(c: &Console) -> Vec<f32> {
    let id = c
        .render(&json!({"from": 0, "to": 2, "what": "stems"}))
        .unwrap();
    let last = ended(c, &id);
    assert_eq!(last["ok"], true, "{last}");
    let file = last["files"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|f| f["file"].as_str())
        .find(|f| f.starts_with("stems/01"))
        .unwrap_or_else(|| panic!("no stem of channel 1: {last}"))
        .to_owned();
    let path = PathBuf::from(last["folder"].as_str().unwrap()).join(file);
    let mut w = crate::record::WavIn::open(&path).unwrap();
    let mut out = vec![Vec::new(); usize::from(w.channels)];
    let n = w.frames as usize;
    assert_eq!(w.read(n, &mut out).unwrap(), n);
    out.swap_remove(0)
}

/// On an offline desk, a recording's moves (channel 1's fader to −60 dB at 1 s) are
/// played in an export (loud, then quiet) and as the soundcheck is located; the desk is
/// given back its settings after the export; a channel left to the hand is not moved;
/// without the playback the export is loud all through.
#[test]
fn an_export_plays_the_moves() {
    let root = TempDir::new("mixer-moves-export");
    let rate = 48_000u32;
    let dir = recording(root.path(), "Service", rate);
    let lines = [
        json!({"at": 0, "rate": rate, "base": "desk.json"}),
        json!({"at": rate, "set": {"channels": {"0": {"fader": -60.0}}}}),
    ];
    let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
    std::fs::write(dir.join(mv::FILE), text).unwrap();
    let c = Console::start_offline(OfflineConfig {
        recording: dir.clone(),
        state_dir: Some(root.path().join("state")),
        exports: Some(root.path().join("exports")),
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(c.moves_state()["recording"], "Service");
    assert_eq!(c.moves_state()["play"], true);
    wait_for("the moves loaded", LONG, || c.moves_state()["count"] == 1);
    let fader = || c.settings().channels[0].fader;
    let r = rate as usize;
    let s = stem_of(&c);
    assert_eq!(s.len(), 2 * r);
    let (loud, quiet) = (rms(&s[..r]), rms(&s[3 * r / 2..]));
    assert!(loud > 0.02, "the first second: {loud}");
    assert!(quiet < 0.005, "the last half second: {quiet}");
    wait_for("the fader given back", LONG, || fader() == 0.0);
    // Played as the soundcheck is located: past the move, then before it.
    c.soundcheck_transport(Transport::Locate(1.5)).unwrap();
    wait_for("the fader moved", LONG, || fader() == -60.0);
    c.soundcheck_transport(Transport::Locate(0.5)).unwrap();
    wait_for("the fader back", LONG, || fader() == 0.0);
    // Channel 1 left to the hand.
    let ch1 = Select {
        channel: Some(1),
        control: None,
    };
    c.moves_ignore(ch1, true).unwrap();
    assert_eq!(c.moves_state()["ignore"], json!([{"channel": 1}]));
    c.soundcheck_transport(Transport::Locate(1.5)).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(fader(), 0.0);
    // Not played: loud all through.
    c.moves_play(false).unwrap();
    c.moves_ignore(Select::default(), false).unwrap();
    assert_eq!(c.moves_state()["ignore"], json!([]));
    let s = stem_of(&c);
    let late = rms(&s[3 * r / 2..]);
    assert!(late > 0.02, "the last half second: {late}");
}

/// While an export plays the moves on the desk, what is saved (the desk's file, a
/// snapshot) is the desk's own: a crash then doesn't leave it as the moves had it.
#[test]
fn the_desk_saved_during_an_export_is_its_own() {
    let root = TempDir::new("mixer-moves-export-saved");
    let rate = 48_000u32;
    let dir = recording(root.path(), "Service", rate);
    let lines = [
        json!({"at": 0, "rate": rate, "base": "desk.json"}),
        json!({"at": rate, "set": {"channels": {"0": {"fader": -60.0}}}}),
    ];
    let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
    std::fs::write(dir.join(mv::FILE), text).unwrap();
    let state = root.path().join("state");
    let c = Console::start_offline(OfflineConfig {
        recording: dir.clone(),
        state_dir: Some(state.clone()),
        exports: Some(root.path().join("exports")),
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let fader = || c.settings().channels[0].fader;
    let x = ExportMoves::start(&c.shared, &dir, 2 * u64::from(rate), None)
        .unwrap()
        .unwrap();
    assert_eq!(fader(), -60.0, "as the moves have it");
    save_desk(&c.shared, &mut SavedDesk::default());
    let saved: Settings =
        serde_json::from_slice(&std::fs::read(state.join(DESK_FILE)).unwrap()).unwrap();
    assert_eq!(saved.channels[0].fader, 0.0);
    c.snapshot_save("Now").unwrap();
    assert_eq!(
        c.shared.snapshots.lock_ok()["Now"].channels[0].fader,
        0.0,
        "a snapshot too"
    );
    drop(x);
    assert_eq!(fader(), 0.0, "given back");
}

/// An export of a recording whose moves, their base or the open mix version can't be read
/// fails with the reason (it was made without them and told as done); as recorded without
/// moves it is made.
#[test]
fn an_export_whose_mix_cant_be_read_fails() {
    let root = TempDir::new("mixer-moves-export-unread");
    let rate = 48_000u32;
    let dir = recording(root.path(), "Service", rate);
    let state = root.path().join("state");
    let c = Console::start_offline(OfflineConfig {
        recording: dir.clone(),
        state_dir: Some(state),
        exports: Some(root.path().join("exports")),
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let export = || {
        c.render(&json!({"what": "main"})).unwrap();
        let end = Instant::now() + Duration::from_secs(60);
        loop {
            let s = c.render_state();
            if s["running"].is_null() && s["queued"] == json!([]) {
                break s["last"].clone();
            }
            assert!(Instant::now() < end, "{s}");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    assert_eq!(export()["ok"], true);
    // (A folder in a file's place: there, and not readable as one.)
    let unread = |file: &std::path::Path| {
        std::fs::create_dir_all(file).unwrap();
        let last = export();
        let said = last["error"].as_str().unwrap_or_default().to_owned();
        assert_eq!(last["ok"], false, "{last}");
        assert!(said.starts_with("the recording's mix: "), "{said}");
        std::fs::remove_dir(file).unwrap();
        said
    };
    unread(&dir.join(mv::FILE));
    c.mix_open(Some("mine"), None).unwrap();
    let kept = places(&c.shared, &dir)
        .dir(Store::Local)
        .join(NamedFiles::Mix.file("mine").unwrap());
    let said = unread(&kept);
    assert!(said.contains("mix version mine"), "{said}");
    assert_eq!(export()["ok"], true);
}

/// A mix version over the recorded moves: channel 1's fader held at −6 dB from 0.5 s to
/// 1.5 s over the recorded move to −60 dB at 1 s, then the recorded moves again. The
/// recorded moves' file is not written. A recording being made is mixed in a version
/// only (`follow`, on this machine only). A new version is local: nothing of it in the
/// recording's folder.
#[test]
fn a_mix_version_plays_over_the_recorded_moves() {
    let root = TempDir::new("mixer-moves-version");
    let rate = 48_000u32;
    let dir = recording(root.path(), "Service", rate);
    let lines = [
        json!({"at": 0, "rate": rate, "base": "desk.json"}),
        json!({"at": rate, "set": {"channels": {"0": {"fader": -60.0}}}}),
    ];
    let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
    std::fs::write(dir.join(mv::FILE), &text).unwrap();
    let c = Console::start_offline(OfflineConfig {
        recording: dir.clone(),
        state_dir: Some(root.path().join("state")),
        exports: Some(root.path().join("exports")),
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    wait_for("the moves loaded", LONG, || c.moves_state()["count"] == 1);
    assert_eq!(c.moves_state()["version"], Value::Null);
    let change = |at_s: f64, set: Value, release: &[&str]| MoveChange {
        at: None,
        at_s: Some(at_s),
        set,
        release: release.iter().map(|r| (*r).to_owned()).collect(),
    };
    let refused = c
        .moves_set(
            "Service",
            &[change(1.5, Value::Null, &["channels.0.fader"])],
            None,
            None,
        )
        .unwrap_err();
    assert!(refused.contains("release"), "{refused}");
    let n = c
        .moves_set(
            "Service",
            &[
                change(0.5, json!({"channels": {"0": {"fader": -6.0}}}), &[]),
                change(1.5, Value::Null, &["channels.0.fader"]),
            ],
            None,
            Some("podcast"),
        )
        .unwrap();
    assert_eq!(n, 2);
    let local = c.local_versions("Service");
    assert_eq!(NamedFiles::Mix.names(&local), ["podcast"]);
    assert!(NamedFiles::Mix.names(&dir).is_empty());
    let v = c
        .moves("Service", None, None, &Select::default(), Some("podcast"))
        .unwrap();
    assert_eq!(v["version"], "podcast");
    assert_eq!(v["store"], "local");
    assert_eq!(v["moves"][1]["release"], json!(["channels.0.fader"]));
    assert_eq!(v["moves"][1]["at_s"], 1.5);
    // Not open yet: the recorded moves as they are.
    let fader = || c.settings().channels[0].fader;
    c.soundcheck_transport(Transport::Locate(0.7)).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(fader(), 0.0);
    c.mix_open(Some("podcast"), None).unwrap();
    assert_eq!(c.moves_state()["version"], "podcast");
    assert_eq!(c.moves_state()["store"], "local");
    wait_for("the version's fader", LONG, || fader() == -6.0);
    c.soundcheck_transport(Transport::Locate(1.2)).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(fader(), -6.0, "held over the recorded move");
    c.soundcheck_transport(Transport::Locate(1.8)).unwrap();
    wait_for("the recorded fader again", LONG, || fader() == -60.0);
    assert!(
        c.mix_delete("Service", "podcast")
            .unwrap_err()
            .contains("open")
    );
    c.mix_open(None, None).unwrap();
    assert_eq!(c.moves_state()["store"], Value::Null);
    c.soundcheck_transport(Transport::Locate(0.7)).unwrap();
    wait_for("the recorded moves alone", LONG, || fader() == 0.0);
    assert_eq!(std::fs::read_to_string(dir.join(mv::FILE)).unwrap(), text);
    // Being made by another desk: a version is opened by itself and can't be left; the
    // recorded moves can't be written, a version can.
    idn_library::recording::mark_growing(&dir).unwrap();
    c.soundcheck(Some("Service")).unwrap();
    assert_eq!(c.moves_state()["version"], mv::DEFAULT_VERSION);
    assert_eq!(c.moves_state()["store"], "local");
    assert!(c.mix_open(None, None).unwrap_err().contains("being made"));
    let set = [change(0.2, json!({"channels": {"1": {"mute": true}}}), &[])];
    assert!(c.moves_set("Service", &set, None, None).is_err());
    c.moves_set("Service", &set, None, Some(mv::DEFAULT_VERSION))
        .unwrap();
    idn_library::recording::clear_growing(&dir).unwrap();
    assert_eq!(std::fs::read_to_string(dir.join(mv::FILE)).unwrap(), text);
    c.mix_open(Some("other"), None).unwrap();
    c.mix_delete("Service", "podcast").unwrap();
    assert_eq!(NamedFiles::Mix.names(&local), [mv::DEFAULT_VERSION]);
    assert!(NamedFiles::Mix.names(&dir).is_empty());
}

/// After a touch, the moves of the controls not touched are played on while the
/// recording's moves are read again, however long that takes; then the touch's too.
#[test]
fn moves_are_played_on_while_they_are_read_again() {
    let root = TempDir::new("mixer-moves-reread");
    let rate = 48_000u32;
    let dir = recording(root.path(), "Service", rate);
    let lines = [
        json!({"at": 0, "rate": rate, "base": "desk.json"}),
        json!({"at": 2 * rate, "set": {"channels": {"0": {"fader": -60.0}}}}),
    ];
    let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
    std::fs::write(dir.join(mv::FILE), text).unwrap();
    let c = testkit::offline(root.path(), &dir, None);
    wait_for("the moves loaded", LONG, || c.moves_state()["count"] == 1);
    c.soundcheck_transport(Transport::Play).unwrap();
    wait_for("the soundcheck playing", LONG, || {
        c.state()["soundcheck"]["playing"] == true
    });
    c.moves_record(true).unwrap();
    c.set_fader(2, -10.0).unwrap();
    // (A read of the moves asks for the edit list open: held here, it doesn't end.)
    let open = crate::engine::edit::held(&c.shared);
    c.moves_record(false).unwrap();
    touches_written(&c.shared, &dir);
    assert_eq!(fader_moves(&dir, 1).len(), 1);
    c.soundcheck_transport(Transport::Pause).unwrap();
    // (The playback has seen by then that they changed.)
    std::thread::sleep(Duration::from_millis(200));
    let fader = |ch: usize| c.settings().channels[ch].fader;
    c.soundcheck_transport(Transport::Locate(2.5)).unwrap();
    wait_for("channel 1's move played", LONG, || fader(0) == -60.0);
    c.soundcheck_transport(Transport::Locate(0.0)).unwrap();
    wait_for("and taken back", LONG, || fader(0) == 0.0);
    assert_eq!(c.moves_state()["count"], 1, "the read hasn't ended");
    drop(open);
    wait_for("the touch loaded", LONG, || c.moves_state()["count"] == 2);
    c.soundcheck_transport(Transport::Locate(2.5)).unwrap();
    wait_for("both played", LONG, || {
        (fader(0), fader(1)) == (-60.0, -10.0)
    });
}

/// A touch's end is answered with the disk not taking its moves yet, and another touch
/// starts and ends meanwhile; the state says they aren't written. Both are, in their order,
/// once it takes them, and who reads the moves waits for them.
#[test]
fn a_touchs_end_does_not_wait_for_the_disk() {
    let root = TempDir::new("mixer-moves-slow-disk");
    let dir = recording(root.path(), "Service", 48_000);
    let c = testkit::offline(root.path(), &dir, None);
    c.soundcheck_transport(Transport::Play).unwrap();
    wait_for("the soundcheck playing", LONG, || {
        c.state()["soundcheck"]["playing"] == true
    });
    // (A disk that is slow: whoever writes the recording's moves waits here.)
    let turns = EDITS.of(&dir);
    std::thread::scope(|s| {
        // (Let go of by itself, should an end below wait for it.)
        let (go, gone) = sync_channel::<()>(1);
        let (slow, is_slow) = sync_channel::<()>(1);
        let turns = &turns;
        s.spawn(move || {
            let _held = turns.lock_ok();
            let _ = slow.send(());
            let _ = gone.recv_timeout(LONG);
        });
        is_slow.recv().unwrap();
        for db in [-10.0, -20.0] {
            c.moves_record(true).unwrap();
            c.set_fader(1, db).unwrap();
            c.moves_record(false).unwrap();
            let m = c.moves_state();
            assert_eq!((&m["record"], &m["saving"]), (&json!(false), &json!(true)));
        }
        assert!(!dir.join(mv::FILE).exists());
        let _ = go.send(());
    });
    let read = c
        .moves("Service", None, None, &Select::default(), None)
        .unwrap();
    let faders: Vec<f64> = read["moves"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["set"]["channels"]["0"]["fader"].as_f64())
        .collect();
    assert_eq!(faders.last(), Some(&-20.0), "{read}");
    wait_for("nothing left to write", LONG, || {
        c.moves_state()["saving"] == false
    });
}

/// What the recording in `dir` got since `l` was read, added to it. Whether it changed.
fn read_more(sh: &Shared, dir: &Path, l: &mut Option<Loaded>) -> Result<bool, String> {
    let brought = read_on(sh, dir, l.as_ref().and_then(|l| l.tail.as_ref()))?;
    Ok(bring(l, brought))
}

/// The moves of a recording being made are read on as its file grows: only what was
/// added, half a line once its rest is there, under the open mix version too; all of it
/// again when the file got shorter, the version was written, or a move falls before one
/// of its releases.
#[test]
fn a_growing_recordings_moves_are_read_on() {
    let root = TempDir::new("mixer-moves-read-on");
    // (Its samples at half the desk's rate.)
    let rate = 48_000u32;
    let dir = recording(root.path(), "Service", rate);
    let path = dir.join(mv::FILE);
    let head = json!({"at": 0, "rate": rate / 2, "base": "desk.json"});
    let line = |at: u32, db: f64| {
        let l = json!({"at": at, "set": {"channels": {"0": {"fader": db}}}});
        format!("{l}\n")
    };
    std::fs::write(&path, format!("{head}\n{}", line(10, -1.0))).unwrap();
    idn_library::recording::mark_growing(&dir).unwrap();
    let c = testkit::offline(root.path(), &dir, None);
    let sh = &c.shared;
    let desk_rate = u64::from(sh.rate);
    let at = |at: u64| at * desk_rate / u64::from(rate / 2);
    let fader = |l: &Option<Loaded>, t: u64| {
        let p = &l.as_ref().unwrap().player;
        (p.len(), p.at(t)["channels"][0]["fader"].as_f64().unwrap())
    };
    let write = |t: &str| {
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        std::io::Write::write_all(&mut f, t.as_bytes()).unwrap();
    };
    // Without its base there, it is loaded whole each time.
    let mut l = load_playing(sh, &dir).unwrap();
    assert!(l.as_ref().unwrap().tail.is_none());
    let base = mv::value_of(&Settings::new(2)).unwrap();
    std::fs::write(dir.join("desk.json"), base.to_string()).unwrap();
    assert!(read_more(sh, &dir, &mut l).unwrap());
    assert!(l.as_ref().unwrap().tail.is_some());
    // (Its base gone: a whole load would no longer read it on.)
    std::fs::remove_file(dir.join("desk.json")).unwrap();
    assert!(!read_more(sh, &dir, &mut l).unwrap(), "nothing new");
    let next = line(20, -2.0);
    write(&next[..9]);
    assert!(!read_more(sh, &dir, &mut l).unwrap(), "half a line");
    assert_eq!(fader(&l, at(20)), (1, -1.0));
    write(&next[9..]);
    write(&line(30, -3.0));
    assert!(read_more(sh, &dir, &mut l).unwrap());
    assert_eq!(fader(&l, at(20)), (3, -2.0));
    assert_eq!(fader(&l, at(30)), (3, -3.0));
    assert!(l.as_ref().unwrap().tail.is_some(), "only what was added");
    // Shorter: another file, loaded whole.
    std::fs::write(dir.join("desk.json"), base.to_string()).unwrap();
    std::fs::write(&path, format!("{head}\n{}", line(5, -9.0))).unwrap();
    assert!(read_more(sh, &dir, &mut l).unwrap());
    assert_eq!(fader(&l, at(30)), (1, -9.0));
    assert!(l.as_ref().unwrap().tail.is_some());
    // The open version written: loaded whole, the version over the moves.
    let set = |at_s: f64, set: Value, release: &[&str]| {
        let change = MoveChange {
            at: None,
            at_s: Some(at_s),
            set,
            release: release.iter().map(|r| (*r).to_owned()).collect(),
        };
        c.moves_set("Service", &[change], None, Some(mv::DEFAULT_VERSION))
            .unwrap();
    };
    set(1.0, json!({"channels": {"0": {"fader": -6.0}}}), &[]);
    write(&line(40, -4.0));
    assert!(read_more(sh, &dir, &mut l).unwrap());
    assert_eq!(fader(&l, at(40)), (3, -4.0));
    assert_eq!(fader(&l, 2 * desk_rate), (3, -6.0));
    // Read on under it: what it holds is left out, the rest added.
    std::fs::remove_file(dir.join("desk.json")).unwrap();
    write(&line(30_000, -7.0));
    assert!(!read_more(sh, &dir, &mut l).unwrap(), "held");
    let mute = json!({"at": 30_100, "set": {"channels": {"0": {"mute": true}}}});
    write(&format!("{mute}\n"));
    assert!(read_more(sh, &dir, &mut l).unwrap());
    assert_eq!(fader(&l, 2 * desk_rate), (4, -6.0));
    assert!(l.as_ref().unwrap().tail.is_some(), "only what was added");
    // Given back at 3 s: a move before that changes the value given back.
    std::fs::write(dir.join("desk.json"), base.to_string()).unwrap();
    set(3.0, Value::Null, &["channels.0.fader"]);
    assert!(read_more(sh, &dir, &mut l).unwrap());
    assert_eq!(fader(&l, 3 * desk_rate).1, -7.0);
    write(&line(35_000, -8.0));
    assert!(read_more(sh, &dir, &mut l).unwrap());
    assert_eq!(fader(&l, 2 * desk_rate).1, -6.0);
    assert_eq!(fader(&l, 3 * desk_rate).1, -8.0);
    // One after it is only added.
    std::fs::remove_file(dir.join("desk.json")).unwrap();
    write(&line(80_000, -9.0));
    assert!(read_more(sh, &dir, &mut l).unwrap());
    assert_eq!(fader(&l, 4 * desk_rate).1, -9.0);
    assert!(l.as_ref().unwrap().tail.is_some(), "only what was added");
}

/// A recording started while a touch is under way has its moves written with it: the
/// touch ends first, and a touch's end leaves the recording's writer alone.
#[test]
fn a_recording_started_during_a_touch_has_its_moves() {
    let root = TempDir::new("mixer-moves-touch-record");
    let c = Console::start_offline(OfflineConfig {
        recording: recording(root.path(), "Service", 48_000),
        state_dir: Some(root.path().join("state")),
        exports: Some(root.path().join("exports")),
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    c.moves_record(true).unwrap();
    assert_eq!(c.moves_state()["record"], true);
    let t = c.record_start(Some(vec![1]), Some("Take")).unwrap();
    let dir = c.shared.recorder.lock_ok().as_ref().unwrap().dir.clone();
    assert_eq!(c.moves_state()["recording"], t.as_str());
    assert!(c.moves_record(true).unwrap_err().contains("recording"));
    c.moves_record(false).unwrap();
    assert_eq!(c.moves_state()["recording"], t.as_str());
    c.set_fader(1, -10.0).unwrap();
    c.record_stop().unwrap();
    assert_eq!(c.moves_state()["record"], false);
    let moves = fader_moves(&dir, 0);
    assert!(moves.iter().any(|m| m.1 == -10.0), "{moves:?}");
}

/// A touch doesn't start between a recording's start and its moves' writer: it waits for a
/// start under way, and is refused while the desk records, its writer there or not yet.
#[test]
fn a_touch_waits_for_a_recordings_start_and_is_refused_by_it() {
    let root = TempDir::new("mixer-moves-touch-gap");
    let c = Console::start_offline(OfflineConfig {
        recording: recording(root.path(), "Service", 48_000),
        state_dir: Some(root.path().join("state")),
        exports: Some(root.path().join("exports")),
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let capturing = || c.shared.moves.capturing.load(Ordering::Acquire);
    std::thread::scope(|s| {
        let starting = c.shared.starting.lock_ok();
        let touch = s.spawn(|| c.moves_record(true));
        std::thread::sleep(Duration::from_millis(200));
        assert!(!capturing(), "started during a recording's start");
        drop(starting);
        touch.join().unwrap().unwrap();
    });
    assert!(capturing());
    c.moves_record(false).unwrap();
    // The recorder there, its moves' writer not: as in a recording's start.
    c.record_start(Some(vec![1]), Some("Take")).unwrap();
    assert!(c.moves_writer_end());
    assert!(c.moves_record(true).unwrap_err().contains("recording"));
    assert!(!capturing());
    c.record_stop().unwrap();
    c.moves_record(true).unwrap();
    c.moves_record(false).unwrap();
}

/// A touch begun while an edit's ripple is being written waits until it is done: its moves are
/// all on the new timeline.
#[test]
fn a_touch_waits_for_a_ripple_under_way() {
    let root = TempDir::new("mixer-moves-touch-ripple");
    let dir = recording(root.path(), "Service", 48_000);
    let c = testkit::offline(root.path(), &dir, None);
    c.mix_open(Some("podcast"), None).unwrap();
    c.edit_open_in(Some("cut"), Some(Store::Local)).unwrap();
    let capturing = || c.shared.moves.capturing.load(Ordering::Acquire);
    let turns = EDITS.of(&dir);
    std::thread::scope(|s| {
        // (A disk that is slow: the ripple waits here for the mix versions.)
        let slow = turns.lock_ok();
        let cut = json!([
            {"op": "delete", "from": 24_000, "to": 48_000, "lanes": "all", "ripple": true},
        ]);
        let edit = s.spawn({
            let c = &c;
            move || c.edit_ops(&cut, None, None, None)
        });
        wait_for("the ripple under way", LONG, || {
            c.shared.moves.rippling.try_lock().is_err()
        });
        let touch = s.spawn(|| c.moves_record(true));
        std::thread::sleep(Duration::from_millis(200));
        assert!(!capturing(), "begun on the old timeline");
        drop(slow);
        edit.join().unwrap().unwrap();
        touch.join().unwrap().unwrap();
    });
    assert!(capturing());
    c.moves_record(false).unwrap();
}

/// A touch over a cut of 0.5 s before it, the gap closed: a fader moved before the ripple,
/// while the mix versions are being written, and (unless the hand let go meanwhile) once the
/// new timeline plays. Each move is in the version once, where it was heard on the new
/// timeline; the release after the last is where the hand let go; what the version had later
/// is there.
fn touched_over_a_ripple(name: &str, let_go: bool) {
    let root = TempDir::new(name);
    let rate = 48_000u32;
    let n = 10 * rate as usize;
    let (one, two) = (sine(440.0, 0.25, n, rate), sine(880.0, 0.1, n, rate));
    let dir = testkit::recording(root.path(), "Service", rate, [&one, &two]);
    let c = testkit::offline(root.path(), &dir, None);
    c.edit_open_in(Some("cut"), Some(Store::Local)).unwrap();
    c.mix_open(Some("podcast"), None).unwrap();
    let (second, half) = (u64::from(rate), u64::from(rate / 2));
    let later = MoveChange {
        at: Some(9 * second),
        at_s: None,
        set: json!({"channels": {"0": {"fader": -40.0}}}),
        release: Vec::new(),
    };
    c.moves_set("Service", &[later], None, Some("podcast"))
        .unwrap();
    c.soundcheck_transport(Transport::Locate(1.0)).unwrap();
    c.soundcheck_transport(Transport::Play).unwrap();
    let place = || soundcheck_at(&c.shared).unwrap();
    wait_for("the soundcheck playing", LONG, || place() > second);
    // (Each with the places it was made between.)
    let fader = |db: f32| {
        let from = place();
        c.set_fader(1, db).unwrap();
        (from, place())
    };
    // (Longer than what is held back, and than the writer idles.)
    let rest = || std::thread::sleep(Duration::from_millis(100));
    let old = |(a, b): (u64, u64)| (a - half, b - half);
    c.moves_record(true).unwrap();
    let mut want = vec![(-10.0, old(fader(-10.0)))];
    rest();
    let mut end = None;
    let turns = EDITS.of(&dir);
    std::thread::scope(|s| {
        // (A disk that is slow: the touch's writer waits here with the ripple.)
        let slow = turns.lock_ok();
        let cut = json!([{"op": "delete", "from": half / 2, "to": half / 2 + half,
            "lanes": "all", "ripple": "all"}]);
        let edit = s.spawn({
            let c = &c;
            move || c.edit_ops(&cut, None, None, None)
        });
        wait_for("the ripple under way", LONG, || {
            c.shared.moves.rippling.try_lock().is_err()
        });
        rest();
        for db in [-20.0, -25.0] {
            want.push((f64::from(db), old(fader(db))));
            rest();
        }
        if let_go {
            let from = place();
            c.moves_record(false).unwrap();
            end = Some(old((from, place())));
        }
        drop(slow);
        edit.join().unwrap().unwrap();
    });
    if !let_go {
        want.push((-30.0, fader(-30.0)));
        rest();
        let from = place();
        c.moves_record(false).unwrap();
        end = Some((from, place()));
    }
    touches_written(&c.shared, &dir);
    let v = Version::load(&c.local_versions("Service"), "podcast", rate)
        .unwrap()
        .unwrap();
    let mut sets = Vec::new();
    let mut releases = Vec::new();
    for l in &v.lines {
        match l {
            VersionLine::Set { at, set } => {
                sets.push((*at, set["channels"]["0"]["fader"].as_f64().unwrap()));
            }
            VersionLine::Release { at, .. } => releases.push(*at),
        }
    }
    assert_eq!(sets.pop(), Some((9 * second - half, -40.0)), "{v:?}");
    assert_eq!(sets.len(), want.len(), "each once: {want:?} {v:?}");
    for ((at, db), (wanted, (from, to))) in sets.iter().zip(&want) {
        assert_eq!(db, wanted, "{v:?}");
        assert!((from..=to).contains(&at), "{db}: {want:?} {v:?}");
    }
    let (from, to) = end.unwrap();
    assert_eq!(releases.len(), 1, "{v:?}");
    assert!(
        (from + 1..=to + 1).contains(&releases[0]),
        "{from} to {to}: {v:?}"
    );
}

/// A touch on a desk located back, then forward: each stretch is written where it was played,
/// and what the version has between them stays.
#[test]
fn a_touch_located_leaves_what_it_did_not_play() {
    let root = TempDir::new("mixer-moves-stretches");
    let rate = 48_000u32;
    let n = 20 * rate as usize;
    let (one, two) = (sine(440.0, 0.25, n, rate), sine(880.0, 0.1, n, rate));
    let dir = testkit::recording(root.path(), "Service", rate, [&one, &two]);
    let c = testkit::offline(root.path(), &dir, None);
    c.mix_open(Some("podcast"), None).unwrap();
    let second = u64::from(rate);
    let between = [5, 13].map(|s| MoveChange {
        at: Some(s * second),
        at_s: None,
        set: json!({"channels": {"0": {"fader": -40.0}}}),
        release: Vec::new(),
    });
    c.moves_set("Service", &between, None, Some("podcast"))
        .unwrap();
    let place = || soundcheck_at(&c.shared).unwrap();
    c.soundcheck_transport(Transport::Play).unwrap();
    c.moves_record(true).unwrap();
    for (at, db) in [(8u32, -10.0), (1, -20.0), (16, -30.0)] {
        c.soundcheck_transport(Transport::Locate(f64::from(at)))
            .unwrap();
        wait_for("it plays there", LONG, || place() > u64::from(at) * second);
        c.set_fader(1, db).unwrap();
    }
    c.moves_record(false).unwrap();
    touches_written(&c.shared, &dir);
    let local = c.local_versions("Service");
    let faders = version_faders(&local, "podcast");
    assert_eq!(faders, [-20.0, -40.0, -10.0, -40.0, -30.0]);
}

/// Another recording loaded while a control is held: the touch is written into the one it
/// was made on, the control released where that one was then; nothing goes to the other.
#[test]
fn a_recording_loaded_ends_the_touch_where_it_was() {
    let root = TempDir::new("mixer-moves-loaded");
    let rate = 48_000u32;
    let n = 10 * rate as usize;
    let (one, two) = (sine(440.0, 0.25, n, rate), sine(880.0, 0.1, n, rate));
    let dir = testkit::recording(root.path(), "Service", rate, [&one, &two]);
    testkit::recording(root.path(), "Other", rate, [&one, &two]);
    let c = testkit::offline(root.path(), &dir, None);
    c.mix_open(Some("podcast"), None).unwrap();
    let place = || soundcheck_at(&c.shared).unwrap();
    c.soundcheck_transport(Transport::Play).unwrap();
    wait_for("the soundcheck playing", LONG, || place() > 0);
    c.moves_record(true).unwrap();
    c.set_fader(1, -10.0).unwrap();
    let moved = place();
    // (Held for a while.)
    let half = u64::from(rate / 2);
    wait_for("half a second on", LONG, || place() > moved + half);
    let held = place();
    c.soundcheck(Some("Other")).unwrap();
    let v = Version::load(&c.local_versions("Service"), "podcast", 0)
        .unwrap()
        .expect("the version");
    let releases: Vec<u64> = v
        .lines
        .iter()
        .filter(|l| matches!(l, VersionLine::Release { .. }))
        .map(VersionLine::at)
        .collect();
    assert_eq!(releases.len(), 1, "{releases:?}");
    assert!(releases[0] > held, "{releases:?}, held at {held}");
    assert_eq!(
        version_faders(&c.local_versions("Service"), "podcast"),
        [-10.0]
    );
    let other = Version::load(&c.local_versions("Other"), "podcast", 0).unwrap();
    assert!(other.is_none_or(|v| v.lines.is_empty()));
}

#[test]
fn a_touch_goes_on_over_a_ripple() {
    touched_over_a_ripple("mixer-moves-over-ripple", false);
}

#[test]
fn a_touch_ends_while_a_ripple_is_written() {
    touched_over_a_ripple("mixer-moves-ends-in-ripple", true);
}

/// Channel 1's fader values a mix version's lines set, in order.
fn version_faders(dir: &Path, name: &str) -> Vec<f64> {
    let v = Version::load(dir, name, 0).unwrap().expect("the version");
    v.lines
        .iter()
        .filter_map(|l| match l {
            VersionLine::Set { set, .. } => set["channels"]["0"]["fader"].as_f64(),
            VersionLine::Release { .. } => None,
        })
        .collect()
}

/// Mix versions are kept on this machine (a new one, never in the recording's folder) or
/// with the recording, and moved between the two (`mix_store`, `mix_stored`): a touch
/// under way goes on in the new place without a move lost; never over another of its
/// name unless asked (that one kept as `.bak`); listed with their store; deleted where
/// they are; a store asked for that isn't where one is refused.
#[test]
fn mix_versions_are_stored_locally_or_with_the_recording() {
    let root = TempDir::new("mixer-moves-stores");
    let rate = 48_000u32;
    let dir = recording(root.path(), "Service", rate);
    let c = Console::start_offline(OfflineConfig {
        recording: dir.clone(),
        state_dir: Some(root.path().join("state")),
        exports: Some(root.path().join("exports")),
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let local = c.local_versions("Service");
    assert_eq!(
        local,
        root.path()
            .join("state")
            .join(mv::LOCAL_FOLDER)
            .join("Service")
    );
    let file = "mix.podcast.jsonl";
    // A new version: local; a touch into it written there as it goes on.
    c.mix_open(Some("podcast"), None).unwrap();
    assert_eq!(c.moves_state()["store"], "local");
    let playing = || c.state()["soundcheck"]["playing"] == true;
    c.soundcheck_transport(Transport::Play).unwrap();
    wait_for("the soundcheck playing", LONG, playing);
    c.moves_record(true).unwrap();
    c.set_fader(1, -10.0).unwrap();
    wait_for("the touch written locally", LONG, || {
        local.join(file).is_file()
    });
    assert!(!dir.join(file).exists());
    // Stored with the recording while the touch goes on: it goes on there.
    c.mix_store(None, "podcast", Store::Library, false).unwrap();
    assert!(dir.join(file).is_file());
    assert!(!local.join(file).exists());
    assert_eq!(c.moves_state()["store"], "library");
    let told =
        c.failure_events().newest(100).into_iter().any(|e| {
            e["event"] == "mix_stored" && e["name"] == "podcast" && e["store"] == "library"
        });
    assert!(told);
    c.soundcheck_transport(Transport::Locate(0.5)).unwrap();
    c.soundcheck_transport(Transport::Play).unwrap();
    wait_for("the soundcheck playing again", LONG, playing);
    c.set_fader(1, -20.0).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    c.moves_record(false).unwrap();
    touches_written(&c.shared, &dir);
    // (Past where the second stretch ended, what was there before it stays.)
    assert_eq!(version_faders(&dir, "podcast"), [-10.0, -20.0, -10.0]);
    assert!(!local.join(file).exists());
    // Asked for where it isn't: refused.
    let e = c.mix_open(Some("podcast"), Some(Store::Local)).unwrap_err();
    assert!(e.contains("mix_store"), "{e}");
    // A new version asked to be with the recording: written there.
    c.mix_open(Some("fresh"), Some(Store::Library)).unwrap();
    assert_eq!(c.moves_state()["store"], "library");
    let set = [MoveChange {
        at: None,
        at_s: Some(0.2),
        set: json!({"channels": {"0": {"fader": -3.0}}}),
        release: Vec::new(),
    }];
    c.moves_set("Service", &set, None, Some("fresh")).unwrap();
    assert!(dir.join("mix.fresh.jsonl").is_file());
    // One not open, made by moves_set: local. Listed with the others.
    c.moves_set("Service", &set, None, Some("notes")).unwrap();
    assert!(local.join("mix.notes.jsonl").is_file());
    let mixes = |c: &Console| {
        c.recordings()
            .into_iter()
            .find(|r| r["name"] == "Service")
            .map(|r| r["mixes"].clone())
    };
    assert_eq!(
        mixes(&c),
        Some(json!([
            {"name": "fresh", "store": "library"},
            {"name": "notes", "store": "local"},
            {"name": "podcast", "store": "library"},
        ]))
    );
    // Another machine stores a version of that name in the library: not written over
    // unless asked, then kept as the one before.
    let theirs = Version::new("notes", rate);
    theirs.save(&dir).unwrap();
    let e = c
        .mix_store(Some("Service"), "notes", Store::Library, false)
        .unwrap_err();
    assert!(e.contains("already"), "{e}");
    assert!(local.join("mix.notes.jsonl").is_file());
    c.mix_store(Some("Service"), "notes", Store::Library, true)
        .unwrap();
    assert_eq!(version_faders(&dir, "notes"), [-3.0]);
    assert_eq!(
        std::fs::read_to_string(dir.join("mix.notes.jsonl.bak")).unwrap(),
        theirs.text()
    );
    // Back to this machine; deleted wherever each is.
    c.mix_open(Some("other"), None).unwrap();
    c.mix_store(Some("Service"), "podcast", Store::Local, false)
        .unwrap();
    assert_eq!(version_faders(&local, "podcast"), [-10.0, -20.0, -10.0]);
    assert!(!dir.join(file).exists());
    // The same the other way: the name in both places, the library's taken to this
    // machine only when asked to go over the local one, which is kept as the one before.
    let theirs = Version::new("podcast", rate);
    theirs.save(&dir).unwrap();
    let e = c
        .mix_store(Some("Service"), "podcast", Store::Local, false)
        .unwrap_err();
    assert!(e.contains("already"), "{e}");
    assert!(dir.join(file).is_file());
    assert_eq!(version_faders(&local, "podcast"), [-10.0, -20.0, -10.0]);
    c.mix_store(Some("Service"), "podcast", Store::Local, true)
        .unwrap();
    assert!(!dir.join(file).exists());
    assert_eq!(
        std::fs::read_to_string(local.join(file)).unwrap(),
        theirs.text()
    );
    let before = std::fs::read_to_string(local.join(format!("{file}.bak"))).unwrap();
    assert!(before.contains("-20"), "{before}");
    c.mix_delete("Service", "notes").unwrap();
    c.mix_delete("Service", "fresh").unwrap();
    assert!(NamedFiles::Mix.names(&dir).is_empty());
    c.mix_delete("Service", "podcast").unwrap();
    assert!(
        !local.exists(),
        "the recording's local folder, left empty, removed"
    );
    assert!(c.mix_delete("Service", "podcast").is_err());
    assert_eq!(mixes(&c), Some(json!([])));
}
