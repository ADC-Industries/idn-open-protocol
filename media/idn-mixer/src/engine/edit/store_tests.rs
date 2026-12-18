use super::*;
use crate::engine::OfflineConfig;
use crate::record::Transport;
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

/// An offline desk on `dir`, its state in `state` of `root`, with list `edit` open (made
/// on this machine when the recording hasn't it); every desk of a test keeps its local
/// lists and versions in one folder, as the desks of one machine do.
fn desk(root: &Path, dir: &Path, state: &str, edit: Option<&str>) -> Console {
    let c = Console::start_offline(OfflineConfig {
        recording: dir.to_owned(),
        state_dir: Some(root.join(state)),
        versions: Some(root.join("versions")),
        exports: Some(root.join("exports")),
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    if let Some(e) = edit {
        c.edit_open_in(Some(e), Some(Store::Local)).unwrap();
    }
    c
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

/// A new list made where `edit_open` says: with the recording for `"store": "library"`,
/// its history beside it; one that exists opened where it is, a `store` that isn't
/// that refused (`edit_store` moves it), whether it is open or not. With no `store`, a
/// name the recording hasn't is refused and nothing is made. The answer and the event
/// say `made` only for a list made.
#[test]
fn a_new_list_is_made_where_edit_open_says() {
    let root = TempDir::new("mixer-edit-open-store");
    let dir = recording(root.path(), "Service");
    let c = desk(root.path(), &dir, "state", None);
    let local = c.local_versions("Service");
    let who = idn_web::Who::host("Booth");
    let open = |v: Value| c.command_answer_as(&who, "edit_open", &v);
    // None of that name, no store: refused, nothing made.
    let e = open(json!({"name": "cut"})).unwrap_err();
    assert_eq!(
        e,
        "name: the recording has no edit list cut (give store to make one)"
    );
    assert_eq!(c.edit_open(Some("cut")).unwrap_err(), e);
    assert!(!dir.join("edit.cut.json").exists());
    assert!(!local.join("edit.cut.json").exists());
    assert_eq!(c.edit_state(), Value::Null);
    assert!(told(&c, "edit_opened").is_none());
    let a = open(json!({"name": "cut", "store": "library"})).unwrap();
    assert_eq!(a, json!({"made": true}));
    let ev = told(&c, "edit_opened").unwrap();
    assert_eq!((&ev["name"], &ev["made"]), (&json!("cut"), &json!(true)));
    assert_eq!(c.edit_state()["store"], "library");
    let split = json!([{"op": "split", "at": RATE, "lanes": "all"}]);
    assert_eq!(c.edit_ops(&split, None, Some(0), None).unwrap()["rev"], 1);
    for f in ["edit.cut.json", "edit.cut.undo.jsonl"] {
        assert!(dir.join(f).is_file(), "{f}");
        assert!(!local.join(f).exists(), "{f}");
    }
    assert_eq!(edits(&c), json!([{"name": "cut", "store": "library"}]));
    // Open, asked for elsewhere: refused, still open where it is. Asked for where it is,
    // or with no store: it.
    let e = open(json!({"name": "cut", "store": "local"})).unwrap_err();
    assert!(e.contains("edit_store"), "{e}");
    assert_eq!(c.edit_state()["store"], "library");
    open(json!({"name": "cut", "store": "library"})).unwrap();
    open(json!({"name": "cut"})).unwrap();
    // Not open: the same; opened, not made.
    c.edit_open(None).unwrap();
    let e = open(json!({"name": "cut", "store": "local"})).unwrap_err();
    assert!(e.contains("stored with the recording"), "{e}");
    assert_eq!(c.edit_state(), Value::Null);
    assert_eq!(open(json!({"name": "cut"})).unwrap(), json!({}));
    let ev = told(&c, "edit_opened").unwrap();
    assert_eq!(ev["name"], "cut");
    assert!(ev.get("made").is_none(), "{ev}");
    assert_eq!(c.edit_state()["store"], "library");
    assert!(!c.edit_open_in(Some("cut"), Some(Store::Library)).unwrap());
    // A new one with "local": on this machine; opened again with no store, not made.
    let a = open(json!({"name": "mine", "store": "local"})).unwrap();
    assert_eq!(a, json!({"made": true}));
    assert_eq!(c.edit_state()["store"], "local");
    assert!(local.join("edit.mine.json").is_file());
    c.edit_open(None).unwrap();
    assert_eq!(open(json!({"name": "mine"})).unwrap(), json!({}));
    assert_eq!(c.edit_state()["store"], "local");
    // None of that name, no store, with one open: refused, the one open stays.
    assert!(
        open(json!({"name": "other"}))
            .unwrap_err()
            .contains("give store")
    );
    assert!(!local.join("edit.other.json").exists());
    assert_eq!(c.edit_state()["name"], "mine");
    // A store that is none, or one with no list named.
    let e = open(json!({"name": "x", "store": "away"})).unwrap_err();
    assert!(e.contains("store:"), "{e}");
    let e = open(json!({"store": "library"})).unwrap_err();
    assert!(e.contains("store:"), "{e}");
}

/// A list stored with the recording that another machine has open (marked so beside
/// it) is that machine's: not opened, renamed, deleted or moved here, and one open here
/// when the mark comes is closed, the recording played as recorded. A list kept on
/// this machine is never another's; the mark run out, the list is free.
#[test]
fn a_list_open_on_another_machine_is_not_opened_here() {
    use idn_library::recording as rec;
    let root = TempDir::new("mixer-edit-held");
    let dir = recording(root.path(), "Service");
    let c = desk(root.path(), &dir, "state", None);
    let who = idn_web::Who::host("Booth");
    let open = |v: Value| c.command_answer_as(&who, "edit_open", &v);
    open(json!({"name": "cut", "store": "library"})).unwrap();
    open(json!({"name": "mine", "store": "local"})).unwrap();
    rec::hold_mark(&dir, "cut", "STAGE");
    let e = open(json!({"name": "cut"})).unwrap_err();
    assert_eq!(e, "the edit list cut is open on STAGE");
    assert_eq!(c.edit_state()["name"], "mine");
    for refused in [
        c.edit_rename("cut", "other"),
        c.edit_delete("cut").map(drop),
        c.edit_store("cut", Store::Local, false),
    ] {
        assert_eq!(refused.unwrap_err(), "the edit list cut is open on STAGE");
    }
    assert!(dir.join("edit.cut.json").is_file());
    // Let go there: free here.
    rec::hold_clear(&dir, "cut");
    open(json!({"name": "cut"})).unwrap();
    let split = json!([{"op": "split", "at": RATE, "lanes": "all"}]);
    assert_eq!(c.edit_ops(&split, None, None, None).unwrap()["rev"], 1);
    // Both opened it at once, the other machine first: closed here by the next look,
    // or at the next command, which is refused and changes nothing.
    rec::hold_mark(&dir, "cut", "STAGE");
    let v = json!({"ops": split});
    let e = c.command_answer_as(&who, "edit", &v).unwrap_err();
    assert_eq!(e, "the edit list cut is open on STAGE: closed here");
    assert_eq!(c.edit_state(), Value::Null);
    assert!(!dir.join("edit.cut.lock").exists());
    let told = told(&c, "edit_opened").unwrap();
    assert_eq!(told["closed"], "cut", "{told}");
    assert_eq!(told["held_by"], "STAGE", "{told}");
    assert_eq!(told["name"], Value::Null, "{told}");
    let l = EditList::load(&dir, "cut").unwrap().unwrap();
    assert_eq!(l.rev, 1);
    // A mark run out holds nothing.
    let old = json!({"by": "STAGE", "until": 1});
    std::fs::write(dir.join("edit.cut.held"), old.to_string()).unwrap();
    open(json!({"name": "cut"})).unwrap();
    assert_eq!(c.edit_state()["name"], "cut");
    // By the desk's own look, with no command: closed too.
    rec::hold_mark(&dir, "cut", "STAGE");
    until("closed", || c.edit_state() == Value::Null);
}

/// A list another machine has open whose file isn't in the recording's folder here (yet):
/// not opened, nor made under its name here, in either place; once let go there, made
/// where asked. One stored with the recording here is not made again locally.
#[test]
fn no_second_list_of_a_name_is_made() {
    use idn_library::recording as rec;
    let root = TempDir::new("mixer-edit-no-twin");
    let dir = recording(root.path(), "Service");
    let c = desk(root.path(), &dir, "state", None);
    let local = c.local_versions("Service");
    let who = idn_web::Who::host("Booth");
    let open = |v: Value| c.command_answer_as(&who, "edit_open", &v);
    rec::hold_mark(&dir, "sunday", "STAGE");
    for v in [
        json!({"name": "sunday"}),
        json!({"name": "sunday", "store": "local"}),
        json!({"name": "sunday", "store": "library"}),
    ] {
        let e = open(v.clone()).unwrap_err();
        assert_eq!(e, "the edit list sunday is open on STAGE", "{v}");
    }
    assert_eq!(
        c.edit_open(Some("sunday")).unwrap_err(),
        "the edit list sunday is open on STAGE"
    );
    for f in ["edit.sunday.json", "edit.sunday.lock"] {
        assert!(!dir.join(f).exists(), "{f}");
        assert!(!local.join(f).exists(), "{f}");
    }
    assert_eq!(c.edit_state(), Value::Null);
    // Let go there, still not here: made only when asked.
    rec::hold_clear(&dir, "sunday");
    assert!(
        open(json!({"name": "sunday"}))
            .unwrap_err()
            .contains("give store")
    );
    let a = open(json!({"name": "sunday", "store": "library"})).unwrap();
    assert_eq!(a, json!({"made": true}));
    // Stored with the recording: no local one of its name.
    c.edit_open(None).unwrap();
    let e = open(json!({"name": "sunday", "store": "local"})).unwrap_err();
    assert!(e.contains("stored with the recording"), "{e}");
    assert!(!local.join("edit.sunday.json").exists());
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
    refused(b.edit_delete("cut").map(drop));
    refused(b.edit_rename("cut", "other"));
    refused(b.edit_store("cut", Store::Library, false));
    assert!(local.join("edit.cut.json").is_file());
    // Another list: its own.
    b.edit_open_in(Some("short"), Some(Store::Local)).unwrap();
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
    c.edit_open_in(Some("cut"), Some(Store::Local)).unwrap();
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

/// Lines of a mix version in a span a ripple closes wait at the cut, one at the cut
/// itself too; an undo puts each back where it was (also after the list is opened
/// again: its step keeps them), a redo takes them to the cut again.
#[test]
fn an_undo_puts_back_what_a_ripple_took_to_the_cut() {
    let root = TempDir::new("mixer-edit-ripple-undo");
    let dir = recording(root.path(), "Service");
    let c = desk(root.path(), &dir, "state", Some("cut"));
    let local = c.local_versions("Service");
    let set = |at: u64, ch: usize, db: f64| MoveChange {
        at: Some(at),
        at_s: None,
        set: json!({"channels": {ch.to_string(): {"fader": db}}}),
        release: Vec::new(),
    };
    let s = u64::from(RATE);
    c.moves_set(
        "Service",
        &[
            set(s / 2, 0, -3.0),
            set(s, 1, -9.0),
            set(s + s / 5, 0, -4.0),
            set(s + 2 * s / 5, 0, -5.0),
            set(2 * s, 0, -6.0),
        ],
        None,
        Some("podcast"),
    )
    .unwrap();
    let ats = || -> Vec<(u64, String)> {
        let v = Version::load(&local, "podcast", RATE).unwrap().unwrap();
        let mut l: Vec<(u64, String)> = v
            .lines
            .iter()
            .map(|l| (l.at(), l.json()["set"].to_string()))
            .collect();
        l.sort();
        l
    };
    let was = ats();
    // Half a second cut away at 1 s, the gap closed on every lane.
    let cut = json!([{"op": "delete", "from": s, "to": s + s / 2, "lanes": "all",
        "ripple": "all"}]);
    c.edit_ops(&cut, None, None, None).unwrap();
    let at: Vec<u64> = ats().iter().map(|(at, _)| *at).collect();
    assert_eq!(at, [s / 2, s, s, s, 2 * s - s / 2]);
    c.edit_undo(1).unwrap();
    assert_eq!(ats(), was);
    c.edit_redo(1).unwrap();
    let at: Vec<u64> = ats().iter().map(|(at, _)| *at).collect();
    assert_eq!(at, [s / 2, s, s, s, 2 * s - s / 2]);
    // Opened again: the step read back keeps them.
    c.edit_open(None).unwrap();
    c.edit_open(Some("cut")).unwrap();
    c.edit_undo(1).unwrap();
    assert_eq!(ats(), was);
}

/// A list deleted: the mix versions made on it name no list from then on (in recording
/// time), the answer says how many; one made with no list open is left as it is.
#[test]
fn a_deleted_lists_versions_name_no_list() {
    let root = TempDir::new("mixer-edit-delete-versions");
    let dir = recording(root.path(), "Service");
    let c = desk(root.path(), &dir, "state", None);
    let local = c.local_versions("Service");
    let set = [MoveChange {
        at: Some(u64::from(RATE)),
        at_s: None,
        set: json!({"channels": {"0": {"fader": -6.0}}}),
        release: Vec::new(),
    }];
    c.moves_set("Service", &set, None, Some("plain")).unwrap();
    c.edit_open_in(Some("cut"), Some(Store::Local)).unwrap();
    c.moves_set("Service", &set, None, Some("podcast")).unwrap();
    c.mix_store(Some("Service"), "podcast", Store::Library, false)
        .unwrap();
    c.moves_set("Service", &set, None, Some("notes")).unwrap();
    let (dir, local) = (dir.as_path(), local.as_path());
    let edit = |at: &Path, name: &str| Version::load(at, name, RATE).unwrap().unwrap().edit;
    assert_eq!(edit(dir, "podcast").as_deref(), Some("cut"));
    assert_eq!(edit(local, "notes").as_deref(), Some("cut"));
    // (The one open is refused, as before.)
    assert!(c.edit_delete("cut").unwrap_err().contains("open"));
    c.edit_open_in(Some("other"), Some(Store::Local)).unwrap();
    assert_eq!(c.edit_delete("cut").unwrap(), 2);
    assert_eq!(edit(dir, "podcast"), None);
    assert_eq!(edit(local, "notes"), None);
    assert_eq!(edit(local, "plain"), None);
    // Over the API: the answer says how many.
    c.edit_copy("other", "spare").unwrap();
    let who = idn_web::Who::host("Booth");
    let a = c
        .command_answer_as(&who, "edit_delete", &json!({"name": "spare"}))
        .unwrap();
    assert_eq!(a, json!({"versions": 0}));
}

/// A touch under way when a ripple closes a span before it: its moves go with the
/// timeline as the version's lines do, so what the hand did is written where it was
/// heard.
#[test]
fn a_touch_under_way_moves_with_a_ripple() {
    let root = TempDir::new("mixer-edit-ripple-touch");
    let dir = recording(root.path(), "Service");
    let c = desk(root.path(), &dir, "state", Some("cut"));
    let local = c.local_versions("Service");
    c.mix_open(Some("podcast"), None).unwrap();
    let sc = || c.state()["soundcheck"].clone();
    c.soundcheck_transport(Transport::Locate(1.0)).unwrap();
    c.soundcheck_transport(Transport::Play).unwrap();
    until("the soundcheck playing", || sc()["playing"] == true);
    c.moves_record(true).unwrap();
    let was = sc()["position"].as_f64().unwrap();
    c.set_fader(1, -10.0).unwrap();
    // Half a second cut away before it, the gap closed on every lane.
    let half = u64::from(RATE / 2);
    let cut = json!([{"op": "delete", "from": half / 2, "to": half + half / 2, "lanes": "all",
        "ripple": "all"}]);
    c.edit_ops(&cut, None, None, None).unwrap();
    c.moves_record(false).unwrap();
    let v = Version::load(&local, "podcast", RATE).unwrap().unwrap();
    assert_eq!(v.edit.as_deref(), Some("cut"));
    let sets: Vec<u64> = v
        .lines
        .iter()
        .filter(|l| matches!(l, VersionLine::Set { .. }))
        .map(VersionLine::at)
        .collect();
    let was = (was * f64::from(RATE)) as u64;
    assert_eq!(sets.len(), 1, "{v:?}");
    assert!(
        (was - half..was).contains(&sets[0]),
        "{v:?}: the hand at {was} before the cut"
    );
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

/// On a mirror the Node is asked before a list this machine hasn't is made or opened:
/// one the library has since a moment is here by then and not made again locally; one
/// another machine has open is refused by that machine's name, whatever the store
/// asked; nobody having it, it is made; a Node that doesn't answer makes none. A list
/// already here is opened without asking.
#[test]
fn on_a_mirror_the_node_is_asked_before_a_list_is_made() {
    use idn_library::recording as rec;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let root = TempDir::new("mixer-edit-ask");
    let dir = recording(root.path(), "Service");
    let c = Console::start_offline(OfflineConfig {
        recording: dir.clone(),
        state_dir: Some(root.path().join("state")),
        versions: Some(root.path().join("versions")),
        exports: Some(root.path().join("exports")),
        mdns: Some(false),
        mirror: true,
        ..Default::default()
    })
    .unwrap();
    let local = c.local_versions("Service");
    let who = idn_web::Who::host("Booth");
    let open = |v: Value| c.command_answer_as(&who, "edit_open", &v);
    // The Node's part: each question answered as the library would have it.
    let (stop, asks) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicUsize::new(0)),
    );
    let node = {
        let (dir, stop, asks) = (dir.clone(), stop.clone(), asks.clone());
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                for n in rec::asked(&dir) {
                    asks.fetch_add(1, Ordering::Relaxed);
                    match n.as_str() {
                        // Made on another machine a moment ago, still open there.
                        "theirs" => {
                            let l = json!({"edit": "theirs", "rev": 0});
                            std::fs::write(dir.join("edit.theirs.json"), l.to_string()).unwrap();
                            rec::hold_mark(&dir, "theirs", "STAGE");
                        }
                        // Open there, its file not yet in the library.
                        "soon" => rec::hold_mark(&dir, "soon", "STAGE"),
                        // The Node busy: no answer.
                        "late" => continue,
                        _ => {}
                    }
                    rec::ask_done(&dir, &n);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        })
    };
    for (name, store) in [
        ("theirs", Some("local")),
        ("theirs", Some("library")),
        ("theirs", None),
        ("soon", Some("local")),
        ("soon", Some("library")),
    ] {
        let mut v = json!({"name": name});
        if let Some(s) = store {
            v["store"] = json!(s);
        }
        let e = open(v.clone()).unwrap_err();
        assert_eq!(e, format!("the edit list {name} is open on STAGE"), "{v}");
        assert!(!local.join(format!("edit.{name}.json")).exists(), "{v}");
        assert!(!dir.join(format!("edit.{name}.ask")).exists(), "{v}");
    }
    assert!(!dir.join("edit.soon.json").exists());
    // Asked the first time only for the one that came (it is here from then).
    assert_eq!(asks.load(Ordering::Relaxed), 3);
    // Nobody has it: made where asked.
    let a = open(json!({"name": "mine", "store": "local"})).unwrap();
    assert_eq!(a, json!({"made": true}));
    assert!(local.join("edit.mine.json").is_file());
    assert_eq!(asks.load(Ordering::Relaxed), 4);
    // Here already: opened with no question.
    open(json!({"name": null})).unwrap();
    open(json!({"name": "mine"})).unwrap();
    assert_eq!(asks.load(Ordering::Relaxed), 4);
    // No answer in time: none made, the question taken back.
    let e = open(json!({"name": "late", "store": "local"})).unwrap_err();
    assert!(e.contains("not asked in time"), "{e}");
    assert!(!local.join("edit.late.json").exists());
    stop.store(true, Ordering::Relaxed);
    node.join().unwrap();
    assert!(!dir.join("edit.late.ask").exists());
    assert_eq!(c.edit_state()["name"], "mine");
}
