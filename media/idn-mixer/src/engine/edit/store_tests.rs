use super::*;
use crate::engine::OfflineConfig;
use crate::record::moves::{MoveChange, Version, VersionLine};
use idn_common::pcm::Pcm;
use idn_common::testing::TempDir;
use idn_common::wav::WavWriter;

const RATE: u32 = 48_000;

/// A recording `name` in `root` of two mono tracks, three seconds each.
fn recording(root: &Path, name: &str) -> PathBuf {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    let n = 3 * RATE as usize;
    let tone: Vec<f32> = (0..n).map(|k| 0.25 * (k as f32 * 0.05).sin()).collect();
    for file in ["01 Pastor.wav", "02 Keys.wav"] {
        let mut w = WavWriter::create(&dir.join(file), Pcm::F32, 1, RATE).unwrap();
        w.write(&tone).unwrap();
        w.sync().unwrap();
    }
    let session = json!({"rate": RATE, "started": "2026-01-01 10:00:00", "tracks": [
        {"channel": 1, "name": "Pastor", "input": 1, "file": "01 Pastor.wav"},
        {"channel": 2, "name": "Keys", "input": 2, "file": "02 Keys.wav"},
    ]});
    std::fs::write(dir.join("session.json"), session.to_string()).unwrap();
    dir
}

/// An offline desk on `dir`, its state in `state` of `root`; every desk of a test keeps
/// its local lists and versions in one folder, as the desks of one machine do.
fn desk(root: &Path, dir: &Path, state: &str, edit: Option<&str>) -> Console {
    Console::start_offline(OfflineConfig {
        recording: dir.to_owned(),
        state_dir: Some(root.join(state)),
        versions: Some(root.join("versions")),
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

fn edits(c: &Console) -> Value {
    c.recordings()
        .into_iter()
        .find(|r| r["name"] == "Service")
        .map(|r| r["edits"].clone())
        .unwrap_or_default()
}

fn until(what: &str, mut ok: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(10);
    while !ok() {
        assert!(Instant::now() < end, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A list moved to the recording and back with its history (an undo after the move
/// works), the one open going on from its new place; refused over one of its name there
/// unless asked, the one replaced kept; a list not open moved too; the event, the state
/// and the recordings list say where.
#[test]
fn a_list_is_stored_with_the_recording_and_back() {
    let root = TempDir::new("mixer-edit-store");
    let dir = recording(root.path(), "Service");
    let c = desk(root.path(), &dir, "state", Some("cut"));
    let local = c.local_versions("Service");
    let split = json!([{"op": "split", "at": RATE, "lanes": "all"}]);
    assert_eq!(c.edit_ops(&split, None, Some(0), None).unwrap()["rev"], 1);
    // To the recording: the list and its history there, none left here.
    c.edit_store("cut", Store::Library, false).unwrap();
    for f in ["edit.cut.json", "edit.cut.undo.jsonl"] {
        assert!(dir.join(f).is_file(), "{f}");
        assert!(!local.join(f).exists(), "{f}");
    }
    let ev = told(&c, "edit_stored").unwrap();
    assert_eq!(
        (&ev["recording"], &ev["name"], &ev["store"]),
        (&json!("Service"), &json!("cut"), &json!("library"))
    );
    assert_eq!(c.edit_state()["store"], "library");
    assert_eq!(edits(&c), json!([{"name": "cut", "store": "library"}]));
    // Still open, from there: undone with the history that came along.
    assert_eq!(c.edit_undo(1).unwrap()["rev"], 2);
    let there = EditList::load(&dir, "cut").unwrap().unwrap();
    assert_eq!((there.rev, there.regions.len()), (2, 3));
    // Already there: nothing to do. None of that name: refused.
    c.edit_store("cut", Store::Library, false).unwrap();
    assert!(
        c.edit_store("nope", Store::Library, false)
            .unwrap_err()
            .contains("no edit list nope")
    );
    // One of its name here already (kept by another desk of the machine before): moved
    // over it only when asked, the one replaced kept as `.bak`.
    let mut mine = there.clone();
    mine.rev = 77;
    mine.save(&local).unwrap();
    let e = c.edit_store("cut", Store::Local, false).unwrap_err();
    assert!(e.contains("replace"), "{e}");
    assert!(dir.join("edit.cut.json").is_file());
    c.edit_store("cut", Store::Local, true).unwrap();
    assert!(!dir.join("edit.cut.json").exists());
    assert_eq!(EditList::load(&local, "cut").unwrap().unwrap().rev, 2);
    let kept = std::fs::read_to_string(local.join("edit.cut.json.bak")).unwrap();
    assert_eq!(EditList::parse(&kept).unwrap().rev, 77);
    assert_eq!(c.edit_state()["store"], "local");
    assert_eq!(told(&c, "edit_stored").unwrap()["store"], "local");
    // Redone from its new place.
    assert_eq!(c.edit_redo(1).unwrap()["rev"], 3);
    assert_eq!(EditList::load(&local, "cut").unwrap().unwrap().rev, 3);
    // A list not open, over the API.
    c.edit_copy("cut", "clip").unwrap();
    let who = idn_web::Who::host("Booth");
    c.command_answer_as(
        &who,
        "edit_store",
        &json!({"name": "clip", "to": "library"}),
    )
    .unwrap();
    assert!(dir.join("edit.clip.json").is_file());
    assert_eq!(
        edits(&c),
        json!([
            {"name": "clip", "store": "library"},
            {"name": "cut", "store": "local"},
        ])
    );
    let e = c
        .command_answer_as(&who, "edit_store", &json!({"name": "clip", "to": "away"}))
        .unwrap_err();
    assert!(e.contains("to:"), "{e}");
}

/// Two desks of one machine on one recording: the second is refused the list the first
/// has open (opened, deleted, renamed, stored), and has it once the first lets it go; a
/// list renamed or stored by the desk that has it open stays held. The lock's file is
/// no list.
#[test]
fn a_second_desk_is_refused_the_list_open() {
    let root = TempDir::new("mixer-edit-second-desk");
    let dir = recording(root.path(), "Service");
    let a = desk(root.path(), &dir, "state-a", Some("cut"));
    let b = desk(root.path(), &dir, "state-b", None);
    let local = a.local_versions("Service");
    assert_eq!(local, b.local_versions("Service"));
    assert!(local.join("edit.cut.lock").is_file());
    assert_eq!(edits(&b), json!([{"name": "cut", "store": "local"}]));
    let refused = |r: Result<(), String>| {
        let e = r.unwrap_err();
        assert!(e.contains("another desk"), "{e}");
    };
    refused(b.edit_open(Some("cut")));
    assert_eq!(b.edit_state(), Value::Null);
    refused(b.edit_delete("cut"));
    refused(b.edit_rename("cut", "other"));
    refused(b.edit_store("cut", Store::Library, false));
    assert!(local.join("edit.cut.json").is_file());
    // Another list: its own.
    b.edit_open(Some("short")).unwrap();
    refused(a.edit_open(Some("short")));
    // Renamed and stored by the desk that has it: held still.
    a.edit_rename("cut", "sunday").unwrap();
    assert!(!local.join("edit.cut.lock").exists());
    refused(b.edit_open(Some("sunday")));
    a.edit_store("sunday", Store::Library, false).unwrap();
    assert!(dir.join("edit.sunday.lock").is_file());
    assert!(!local.join("edit.sunday.lock").exists());
    refused(b.edit_open(Some("sunday")));
    // Let go: the other desk has it.
    a.edit_open(None).unwrap();
    assert!(!dir.join("edit.sunday.lock").exists());
    b.edit_open(Some("sunday")).unwrap();
    assert_eq!(b.edit_state()["store"], "library");
    // A desk gone lets go of its list.
    drop(b);
    a.edit_open(Some("sunday")).unwrap();
    // A list another desk doesn't hold: deleted.
    a.edit_delete("short").unwrap();
}

/// A mix version made with a list open is on its timeline: a delete that closes the gap
/// on every lane moves its later lines, an undo moves them back; one of a track's lane
/// only moves that channel's controls; a version in recording time is left as it is.
#[test]
fn mix_versions_ripple_with_the_list() {
    let root = TempDir::new("mixer-edit-ripple-versions");
    let dir = recording(root.path(), "Service");
    let c = desk(root.path(), &dir, "state", None);
    let local = c.local_versions("Service");
    let set = |at: u64, ch: usize, db: f64| MoveChange {
        at: Some(at),
        at_s: None,
        set: json!({"channels": {ch.to_string(): {"fader": db}}}),
        release: Vec::new(),
    };
    let (half, two) = (u64::from(RATE / 2), 2 * u64::from(RATE));
    // In recording time: made with no list open.
    c.moves_set("Service", &[set(two, 0, -9.0)], None, Some("plain"))
        .unwrap();
    c.edit_open(Some("cut")).unwrap();
    c.moves_set(
        "Service",
        &[set(half, 0, -3.0), set(two, 0, -6.0), set(two, 1, -12.0)],
        None,
        Some("podcast"),
    )
    .unwrap();
    // (Lines of other controls at one sample in any order.)
    let ats = |name: &str| -> Vec<(u64, String)> {
        let v = Version::load(&local, name, RATE).unwrap().unwrap();
        let mut l: Vec<(u64, String)> = v
            .lines
            .iter()
            .map(|l| match l {
                VersionLine::Set { at, set } => (*at, set.to_string()),
                VersionLine::Release { at, .. } => (*at, String::new()),
            })
            .collect();
        l.sort();
        l
    };
    assert_eq!(
        Version::load(&local, "podcast", RATE)
            .unwrap()
            .unwrap()
            .edit
            .as_deref(),
        Some("cut")
    );
    let podcast = ats("podcast");
    let plain = ats("plain");
    // Half a second cut away at 1 s, the gap closed on every lane.
    let cut = json!([{"op": "delete", "from": RATE, "to": RATE + RATE / 2, "lanes": "all",
        "ripple": "all"}]);
    c.edit_ops(&cut, None, None, None).unwrap();
    let moved: Vec<u64> = ats("podcast").iter().map(|(at, _)| *at).collect();
    assert_eq!(moved, [half, two - half, two - half]);
    assert_eq!(ats("plain"), plain);
    c.edit_undo(1).unwrap();
    assert_eq!(ats("podcast"), podcast);
    // Track 2's lane alone: channel 2's control moves, channel 1's stays.
    let cut = json!([{"op": "delete", "from": RATE, "to": RATE + RATE / 2, "lanes": [2],
        "ripple": true}]);
    c.edit_ops(&cut, None, None, None).unwrap();
    let line = |at: u64, ch: usize, db: f64| {
        (
            at,
            json!({"channels": {ch.to_string(): {"fader": db}}}).to_string(),
        )
    };
    assert_eq!(
        ats("podcast"),
        [
            line(half, 0, -3.0),
            line(two - half, 1, -12.0),
            line(two, 0, -6.0)
        ]
    );
    c.edit_undo(1).unwrap();
    assert_eq!(ats("podcast"), podcast);
    // Stored with the recording: moved there too.
    c.mix_store(Some("Service"), "podcast", Store::Library, false)
        .unwrap();
    c.edit_redo(1).unwrap();
    let v = Version::load(&dir, "podcast", RATE).unwrap().unwrap();
    assert!(v.lines.iter().any(|l| l.at() == two - half), "{v:?}");
    // The list renamed: its versions follow it, and go on moving with it.
    c.edit_rename("cut", "sunday").unwrap();
    let v = Version::load(&dir, "podcast", RATE).unwrap().unwrap();
    assert_eq!(v.edit.as_deref(), Some("sunday"));
    assert_eq!(
        Version::load(&local, "plain", RATE).unwrap().unwrap().edit,
        None
    );
    c.edit_undo(1).unwrap();
    let v = Version::load(&dir, "podcast", RATE).unwrap().unwrap();
    assert!(v.lines.iter().any(|l| l.at() == two), "{v:?}");
}

/// A list open on a recording still being made has open-ended regions; once the
/// recording finishes they are closed at what was recorded and saved, its rev the same.
#[test]
fn a_list_is_closed_when_the_recording_finishes() {
    let root = TempDir::new("mixer-edit-finish");
    let dir = recording(root.path(), "Service");
    idn_library::recording::mark_growing(&dir).unwrap();
    let c = desk(root.path(), &dir, "state", Some("cut"));
    assert!(c.following());
    let local = c.local_versions("Service");
    let outs = || -> Vec<Option<u64>> {
        EditList::load(&local, "cut")
            .unwrap()
            .unwrap()
            .regions
            .iter()
            .map(|r| r.out)
            .collect()
    };
    assert_eq!(outs(), [None, None, None]);
    idn_library::recording::clear_growing(&dir).unwrap();
    until("closed", || outs().iter().all(Option::is_some));
    assert_eq!(outs(), [Some(3 * u64::from(RATE)); 3]);
    let l = c.edit_get(None, None, None, None).unwrap();
    assert_eq!(l["rev"], 0, "{l}");
    assert!(
        l["regions"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["out"] == 3 * RATE),
        "{l}"
    );
    assert_eq!(c.edit_state()["name"], "cut");
    assert!(!c.following());
}
