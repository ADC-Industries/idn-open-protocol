use super::*;
use crate::engine::OfflineConfig;
use idn_common::pcm::Pcm;
use idn_common::testing::TempDir;
use idn_common::wav::WavWriter;

const RATE: u32 = 48_000;

/// A recording `name` in `root` of two mono tracks (`session.json` naming them in order),
/// three seconds each: a tone, and `second` when given.
fn recording(root: &Path, name: &str, second: Option<Vec<f32>>) -> PathBuf {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    let n = 3 * RATE as usize;
    let tone: Vec<f32> = (0..n).map(|k| 0.25 * (k as f32 * 0.05).sin()).collect();
    let other = second.unwrap_or_else(|| tone.iter().map(|x| x * 0.5).collect());
    for (file, t) in ["01 Pastor.wav", "02 Keys.wav"].iter().zip([&tone, &other]) {
        let mut w = WavWriter::create(&dir.join(file), Pcm::F32, 1, RATE).unwrap();
        w.write(t).unwrap();
        w.sync().unwrap();
    }
    let session = json!({"rate": RATE, "started": "2026-01-01 10:00:00", "tracks": [
        {"channel": 1, "name": "Pastor", "input": 1, "file": "01 Pastor.wav"},
        {"channel": 2, "name": "Keys", "input": 2, "file": "02 Keys.wav"},
    ]});
    std::fs::write(dir.join("session.json"), session.to_string()).unwrap();
    dir
}

fn offline(root: &Path, dir: &Path, edit: Option<&str>) -> Console {
    Console::start_offline(OfflineConfig {
        recording: dir.to_owned(),
        state_dir: Some(root.join("state")),
        exports: Some(root.join("exports")),
        mdns: Some(false),
        edit: edit.map(str::to_owned),
        ..Default::default()
    })
    .unwrap()
}

/// The newest event `name` the desk told, when there is one.
fn told(c: &Console, name: &str) -> Option<Value> {
    c.failure_events()
        .newest(200)
        .into_iter()
        .find(|e| e["event"] == name)
}

fn ids(v: &Value) -> usize {
    v.as_array().map_or(0, Vec::len)
}

/// A list made locally on an offline desk is never in the recording's folder; a step
/// answers the regions it touched and moves the rev on; a stale rev is refused; undo and
/// redo walk the history; the state, the events and the recordings list say so.
#[test]
fn an_edit_list_is_made_locally_and_edited() {
    let root = TempDir::new("mixer-edit-list");
    let dir = recording(root.path(), "Service", None);
    let c = offline(root.path(), &dir, None);
    assert_eq!(c.edit_state(), Value::Null);
    assert!(c.edit_history().unwrap_err().contains("no edit list"));
    assert!(c.edit_open_in(Some("podcast"), Some(Store::Local)).unwrap());
    let local = c.local_versions("Service");
    assert!(local.join("edit.podcast.json").is_file());
    assert!(!dir.join("edit.podcast.json").exists());
    let st = c.edit_state();
    assert_eq!(st["name"], "podcast");
    assert_eq!(st["rev"], 0);
    assert_eq!(st["store"], "local");
    assert_eq!(st["can_undo"], false);
    assert_eq!(st["seconds"], 3.0);
    assert_eq!(c.state()["edit"]["name"], "podcast");
    let ev = told(&c, "edit_opened").unwrap();
    assert_eq!(
        (&ev["name"], &ev["made"]),
        (&json!("podcast"), &json!(true))
    );
    // A new list: one region a lane, the cut lane's and each track's, the whole of it.
    let l = c.edit_get(None, None, None, None).unwrap();
    assert_eq!(ids(&l["regions"]), 3, "{l}");
    assert_eq!(l["frames"], 3 * RATE);
    assert_eq!(l["store"], "local");
    // A step: a cut through every lane at 1 s.
    let split = json!([{"op": "split", "at": RATE, "lanes": "all"}]);
    let a = c.edit_ops(&split, None, Some(0), None).unwrap();
    assert_eq!(a["rev"], 1);
    assert_eq!((ids(&a["changed"]), ids(&a["added"])), (3, 3), "{a}");
    assert_eq!(ids(&a["removed"]), 0);
    let e = c.edit_ops(&split, None, Some(0), None).unwrap_err();
    assert!(e.contains("stale (the list's rev is 1)"), "{e}");
    let st = c.edit_state();
    assert_eq!(
        (st["rev"].clone(), st["can_undo"].clone()),
        (json!(1), json!(true))
    );
    assert_eq!(st["undo"], "Split at 0:00:01 on all tracks");
    let ev = told(&c, "edit_changed").unwrap();
    assert_eq!(
        (ev["edit"].clone(), ev["rev"].clone()),
        (json!("podcast"), json!(1))
    );
    assert_eq!(ids(&ev["added"]), 3);
    // Only a span, only a lane.
    let l = c
        .edit_get(
            None,
            Some(&[Lane::Track(2)]),
            Some(u64::from(RATE) + 10),
            None,
        )
        .unwrap();
    assert_eq!(ids(&l["regions"]), 1, "{l}");
    assert_eq!(l["regions"][0]["in"], RATE);
    // Undo, redo: each a change of its own.
    let u = c.edit_undo(1).unwrap();
    assert_eq!(u["rev"], 2);
    assert_eq!(
        ids(&c.edit_get(None, None, None, None).unwrap()["regions"]),
        3
    );
    let st = c.edit_state();
    assert_eq!(
        (st["can_undo"].clone(), st["can_redo"].clone()),
        (json!(false), json!(true))
    );
    assert_eq!(st["redo"], "Split at 0:00:01 on all tracks");
    assert!(c.edit_undo(1).unwrap_err().contains("nothing to undo"));
    assert_eq!(c.edit_redo(1).unwrap()["rev"], 3);
    assert_eq!(
        ids(&c.edit_get(None, None, None, None).unwrap()["regions"]),
        6
    );
    let h = c.edit_history().unwrap();
    assert_eq!((ids(&h["steps"]), h["position"].clone()), (1, json!(1)));
    // Over the API, by someone: the event says who; a read works while locked, a step not.
    let who = idn_web::Who::host("Booth");
    let a = c
        .command_answer_as(
            &who,
            "edit",
            &json!({"ops": [{"op": "marker_add", "at_s": 2.0, "name": "Sermon"}], "rev": 3}),
        )
        .unwrap();
    assert_eq!(
        (a["rev"].clone(), a["markers"].clone()),
        (json!(4), json!(true))
    );
    assert_eq!(told(&c, "edit_changed").unwrap()["by"], "Booth");
    c.lock(true);
    let h = c
        .command_answer_as(&who, "edit_history", &json!({}))
        .unwrap();
    assert_eq!(h["position"], 2);
    let e = c
        .command_answer_as(&who, "edit_undo", &json!({}))
        .unwrap_err();
    assert!(e.contains("locked"), "{e}");
    c.lock(false);
    // The open one is not deleted; copies, renames and deletes of the others are.
    assert!(c.edit_delete("podcast").unwrap_err().contains("open"));
    c.edit_copy("podcast", "clip").unwrap();
    assert!(
        c.edit_copy("podcast", "clip")
            .unwrap_err()
            .contains("already")
    );
    let other = c.edit_get(Some("clip"), None, None, None).unwrap();
    assert_eq!(
        (other["edit"].clone(), other["rev"].clone()),
        (json!("clip"), json!(4))
    );
    c.edit_rename("clip", "short").unwrap();
    let edits = |c: &Console| {
        c.recordings()
            .into_iter()
            .find(|r| r["name"] == "Service")
            .map(|r| r["edits"].clone())
    };
    assert_eq!(
        edits(&c),
        Some(json!([
            {"name": "podcast", "store": "local"},
            {"name": "short", "store": "local"},
        ]))
    );
    c.edit_delete("short").unwrap();
    assert!(c.edit_get(Some("short"), None, None, None).is_err());
    // The one open renamed: it goes on under its new name.
    c.edit_rename("podcast", "sunday").unwrap();
    assert_eq!(c.edit_state()["name"], "sunday");
    let a = c
        .edit_ops(
            &json!([{"op": "marker_add", "at": 10, "name": "x"}]),
            None,
            Some(4),
            None,
        )
        .unwrap();
    assert_eq!(a["rev"], 5);
    assert!(local.join("edit.sunday.json").is_file());
    assert!(!local.join("edit.podcast.json").exists());
    assert_eq!(
        edits(&c),
        Some(json!([{"name": "sunday", "store": "local"}]))
    );
    // Closed: the recording as recorded.
    c.edit_open(None).unwrap();
    assert_eq!(c.edit_state(), Value::Null);
    assert_eq!(told(&c, "edit_opened").unwrap()["name"], Value::Null);
}

/// A desk started on a list (`OfflineConfig::edit`) the recording hasn't starts with none
/// open and makes none; one it has is opened at the start. A list open is closed when
/// the soundcheck loads another recording; one kept with the recording opens where it is.
#[test]
fn another_recording_loaded_closes_the_list() {
    let root = TempDir::new("mixer-edit-load");
    let dir = recording(root.path(), "Service", None);
    recording(root.path(), "Other", None);
    let c = offline(root.path(), &dir, Some("cut"));
    assert_eq!(c.edit_state(), Value::Null);
    let local = c.local_versions("Service");
    assert!(!local.join("edit.cut.json").exists());
    assert!(!dir.join("edit.cut.json").exists());
    c.edit_open_in(Some("cut"), Some(Store::Local)).unwrap();
    drop(c);
    let c = offline(root.path(), &dir, Some("cut"));
    assert_eq!(c.edit_state()["name"], "cut");
    c.soundcheck(Some("Other")).unwrap();
    assert_eq!(c.edit_state(), Value::Null);
    assert_eq!(told(&c, "edit_opened").unwrap()["name"], Value::Null);
    let e = c
        .edit_ops(
            &json!([{"op": "split", "at": 10, "lanes": "all"}]),
            None,
            None,
            None,
        )
        .unwrap_err();
    assert!(e.contains("no edit list"), "{e}");
    // One with the recording (another machine stored it there): opened there.
    let theirs = c.local_versions("Service").join("edit.cut.json");
    std::fs::rename(&theirs, dir.join("edit.cut.json")).unwrap();
    c.soundcheck(Some("Service")).unwrap();
    c.edit_open(Some("cut")).unwrap();
    assert_eq!(c.edit_state()["store"], "library");
    // The same recording loaded again: it stays.
    c.soundcheck(Some("Service")).unwrap();
    assert_eq!(c.edit_state()["name"], "cut");
}

/// A live desk has no edit list.
#[test]
fn a_live_desk_refuses_edits() {
    let c = Console::start(crate::engine::ConsoleConfig {
        name: "Edit live test".into(),
        channels: 2,
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    assert!(c.edit_open(Some("x")).unwrap_err().contains("offline"));
    assert_eq!(c.edit_state(), Value::Null);
}

/// The zero crossing nearest a place: the first sample after the sign changes, found
/// within the distance asked and not beyond it; a cut snapped to it.
#[test]
fn zero_finds_the_sign_change() {
    let root = TempDir::new("mixer-edit-zero");
    let n = 3 * RATE as usize;
    let step: Vec<f32> = (0..n).map(|k| if k < 1000 { -0.5 } else { 0.5 }).collect();
    let dir = recording(root.path(), "Step", Some(step));
    let file = dir.join("02 Keys.wav");
    assert_eq!(zero_crossing(&file, n as u64, 990, 20), Some(1000));
    assert_eq!(zero_crossing(&file, n as u64, 1015, 20), Some(1000));
    assert_eq!(zero_crossing(&file, n as u64, 900, 20), None);
    assert_eq!(zero_crossing(&file, n as u64, 2000, 20), None);
    let g = Loaded::read(&dir).unwrap();
    assert_eq!(g.tracks(), [1, 2]);
    assert_eq!(g.len(Lane::Track(2)), Some(n as u64));
    assert_eq!(g.len(Lane::All), Some(n as u64));
    assert!(!g.growing());
    assert_eq!(g.zero(2, 990, 20), Some(1000));
    assert_eq!(g.zero(3, 990, 20), None);
    // A cut of track 2 near the change, snapped to it.
    let c = offline(root.path(), &dir, None);
    c.edit_open_in(Some("snap"), Some(Store::Local)).unwrap();
    let a = c
        .edit_ops(
            &json!([{"op": "split", "at": 990, "lanes": [2], "snap": "zero", "snap_ms": 1}]),
            None,
            None,
            None,
        )
        .unwrap();
    assert_eq!(ids(&a["added"]), 1, "{a}");
    let l = c
        .edit_get(None, Some(&[Lane::Track(2)]), None, None)
        .unwrap();
    let starts: Vec<u64> = l["regions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r["at"].as_u64())
        .collect();
    assert!(starts.contains(&1000), "{l}");
}
