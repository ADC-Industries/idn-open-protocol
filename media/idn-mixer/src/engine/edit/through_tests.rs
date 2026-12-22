//! What goes through an edit list (§M.37): playing, exports and waveform data.

use super::*;
use crate::engine::OfflineConfig;
use crate::record::{Transport, WavIn, peaks};
use idn_common::pcm::Pcm;
use idn_common::testing::TempDir;
use idn_common::wav::WavWriter;

const RATE: u32 = 48_000;
const LEN: usize = 3 * RATE as usize;
const SECOND: u64 = RATE as u64;

/// A ramp from `first`: every sample different and exact in f32, below 0.6.
fn ramp(first: usize) -> Vec<f32> {
    (first..first + LEN).map(|k| k as f32 / 262_144.0).collect()
}

/// A recording `name` in `root` of two mono tracks (`01 Pastor.wav`, `02 Keys.wav`, on
/// inputs 1 and 2), three seconds each, with recorded markers at `markers` (samples,
/// ids from 1) and the tracks' peaks.
fn recording(root: &Path, name: &str, tracks: [Vec<f32>; 2], markers: &[(u64, &str)]) -> PathBuf {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    for (file, t) in ["01 Pastor.wav", "02 Keys.wav"].iter().zip(&tracks) {
        let path = dir.join(file);
        let mut w = WavWriter::create(&path, Pcm::F32, 1, RATE).unwrap();
        w.write(t).unwrap();
        w.sync().unwrap();
        drop(w);
        peaks::make(
            &path,
            &peaks::path_for(&path),
            &std::sync::atomic::AtomicBool::new(false),
        )
        .unwrap();
    }
    let session = json!({"rate": RATE, "started": "2026-01-01 10:00:00", "tracks": [
        {"channel": 1, "name": "Pastor", "input": 1, "file": "01 Pastor.wav"},
        {"channel": 2, "name": "Keys", "input": 2, "file": "02 Keys.wav"},
    ]});
    std::fs::write(dir.join("session.json"), session.to_string()).unwrap();
    let markers: Vec<Value> = markers
        .iter()
        .enumerate()
        .map(|(i, (at, name))| {
            json!({"id": i + 1, "at_samples": at, "at_s": *at as f64 / f64::from(RATE),
                "name": name})
        })
        .collect();
    let list = json!({"rate": RATE, "next_id": markers.len() + 1, "markers": markers});
    std::fs::write(dir.join("markers.json"), list.to_string()).unwrap();
    dir
}

fn offline(root: &Path, dir: &Path) -> Console {
    Console::start_offline(OfflineConfig {
        recording: dir.to_owned(),
        state_dir: Some(root.join("state")),
        exports: Some(root.join("exports")),
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap()
}

/// The export `id`'s end, waited for.
fn ended(c: &Console, id: &Value) -> Value {
    let end = Instant::now() + Duration::from_secs(60);
    loop {
        let s = c.render_state();
        if s["last"]["id"] == id["id"] {
            return s["last"].clone();
        }
        assert!(Instant::now() < end, "the export did not end: {s}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// An export asked for and waited for: how it ended.
fn export(c: &Console, ask: &Value) -> Value {
    let id = c.render(ask).unwrap();
    ended(c, &id)
}

/// A file of an export: its channels.
fn read_wav(p: &Path) -> Vec<Vec<f32>> {
    let mut w = WavIn::open(p).unwrap();
    let mut out = vec![Vec::new(); usize::from(w.channels)];
    let n = w.frames as usize;
    assert_eq!(w.read(n, &mut out).unwrap(), n, "{}", p.display());
    out
}

/// A track of an export ended `last`.
fn track(last: &Value, file: &str) -> Vec<f32> {
    let folder = PathBuf::from(last["folder"].as_str().unwrap());
    read_wav(&folder.join("tracks").join(file)).remove(0)
}

/// Cuts away the span `from..to` of every lane, the rest closed up.
fn cut(from: u64, to: u64) -> Value {
    json!([{"op": "delete", "from": from, "to": to, "lanes": "all", "ripple": true}])
}

/// Waits for `ok`, 10 s at most.
fn until(what: &str, mut ok: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(10);
    while !ok() {
        assert!(Instant::now() < end, "{what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The soundcheck plays the list open: its length the timeline's, a place past it held
/// to its end, and what is heard the sound after the cut (the part cut away, louder,
/// never heard while it loops round).
#[test]
fn the_soundcheck_plays_through_the_list() {
    let root = TempDir::new("mixer-edit-plays");
    // (0.1 in the first and the last second; 0.5 in the one between, cut away below.)
    let t: Vec<f32> = (0..LEN)
        .map(|k| if k / RATE as usize == 1 { 0.5 } else { 0.1 })
        .collect();
    let dir = recording(root.path(), "Service", [t.clone(), t], &[]);
    let c = offline(root.path(), &dir);
    let sc = || c.state()["soundcheck"].clone();
    assert_eq!(sc()["seconds"], 3.0);
    c.edit_open_in(Some("podcast"), Some(Store::Local)).unwrap();
    c.edit_ops(&cut(SECOND, 2 * SECOND), None, None, None)
        .unwrap();
    assert_eq!(c.edit_state()["seconds"], 2.0);
    until("the timeline's length", || sc()["seconds"] == 2.0);
    c.soundcheck_transport(Transport::Locate(2.5)).unwrap();
    assert_eq!(sc()["position"], 2.0, "held to the timeline's end");
    c.soundcheck_transport(Transport::Locate(0.0)).unwrap();
    c.soundcheck_transport(Transport::Loop(true)).unwrap();
    c.soundcheck_transport(Transport::Play).unwrap();
    let peak_in = |ch: usize| c.meters()["ch"][ch][0].as_f64().unwrap();
    until("heard", || peak_in(0) > -30.0);
    // (Round the whole timeline more than once: 0.1 is -20 dB, 0.5 -6 dB.)
    let end = Instant::now() + Duration::from_millis(2500);
    while Instant::now() < end {
        let p = peak_in(0);
        assert!(p < -15.0, "the part cut away heard: {p} dB");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(sc()["position"].as_f64().unwrap() <= 2.0);
}

/// An export through the list open is the timeline: shorter, the samples on each side
/// of the cut the recording's own (no cut fade asked for), the tracks as edited, the
/// chapters the timeline's markers and the recorded ones that show; one as recorded
/// (`"edit": false`) the whole recording; a list the recording doesn't have refused;
/// `export.json` says which list and its rev.
#[test]
fn an_export_goes_through_the_list() {
    let root = TempDir::new("mixer-edit-export");
    let (a, b) = (ramp(0), ramp(7));
    let dir = recording(
        root.path(),
        "Service",
        [a.clone(), b.clone()],
        &[
            (SECOND / 2, "Welcome"),
            (3 * SECOND / 2, "Cut"),
            (5 * SECOND / 2, "Prayer"),
        ],
    );
    let c = offline(root.path(), &dir);
    c.desk(&json!({"edit_cut_fade_ms": 0})).unwrap();
    assert!(c.desk(&json!({"edit_cut_fade_ms": 51})).is_err());
    c.edit_open_in(Some("podcast"), Some(Store::Local)).unwrap();
    c.edit_ops(&cut(SECOND, 2 * SECOND), None, None, None)
        .unwrap();
    let m = c
        .edit_ops(
            &json!([{"op": "marker_add", "at": SECOND / 4, "name": "Intro"}]),
            None,
            None,
            None,
        )
        .unwrap();
    let (rev, mark) = (m["rev"].clone(), m["places"]["marker"].clone());
    // Through the list open.
    let id = c.render(&json!({"what": ["tracks", "main"]})).unwrap();
    assert_eq!((&id["edit"], &id["edit_rev"]), (&json!("podcast"), &rev));
    let last = ended(&c, &id);
    assert_eq!(last["ok"], true, "{last}");
    assert_eq!(last["seconds"], 2.0);
    assert_eq!(
        (&last["edit"], &last["edit_rev"]),
        (&json!("podcast"), &rev)
    );
    let s = RATE as usize;
    for (file, t) in [("01 Pastor.wav", &a), ("02 Keys.wav", &b)] {
        let got = track(&last, file);
        assert_eq!(got.len(), 2 * s, "{file}: the timeline's length");
        assert_eq!(got[..s], t[..s], "{file}: before the cut");
        assert_eq!(got[s..], t[2 * s..], "{file}: after it");
    }
    assert_eq!(
        last["chapters"],
        json!([{"at_s": 0.25, "name": "Intro"}, {"at_s": 0.5, "name": "Welcome"},
            {"at_s": 1.5, "name": "Prayer"}]),
        "the recorded marker cut away is not there"
    );
    let folder = PathBuf::from(last["folder"].as_str().unwrap());
    let about: Value =
        serde_json::from_slice(&std::fs::read(folder.join("export.json")).unwrap()).unwrap();
    assert_eq!(
        (&about["edit"], &about["edit_rev"]),
        (&json!("podcast"), &rev)
    );
    // A range by markers on the timeline: a recorded one where it shows, a timeline one.
    let last = export(
        &c,
        &json!({"what": "tracks", "from": {"marker": mark}, "to": {"marker": 3}}),
    );
    assert_eq!(last["ok"], true, "{last}");
    assert_eq!(
        (&last["from_s"], &last["to_s"]),
        (&json!(0.25), &json!(1.5))
    );
    assert_eq!(track(&last, "01 Pastor.wav")[0], a[s / 4]);
    let last = export(&c, &json!({"what": "tracks", "from": {"marker": 2}}));
    assert_eq!(last["ok"], false);
    assert!(
        last["error"].as_str().unwrap().contains("cut away"),
        "{last}"
    );
    // As recorded.
    let last = export(&c, &json!({"what": "tracks", "edit": false}));
    assert_eq!(last["ok"], true, "{last}");
    assert_eq!(
        (&last["edit"], &last["edit_rev"]),
        (&Value::Null, &Value::Null)
    );
    assert_eq!(last["seconds"], 3.0);
    assert_eq!(track(&last, "01 Pastor.wav"), a);
    assert_eq!(last["chapters"].as_array().map(Vec::len), Some(3));
    // A list the recording doesn't have; not a list's name.
    let e = c.render(&json!({"edit": "nope"})).unwrap_err();
    assert!(e.contains("nope"), "{e}");
    assert!(c.render(&json!({"edit": true})).is_err());
    // A list named, not open: read from where it is kept; none open, as recorded.
    c.edit_open(None).unwrap();
    let last = export(&c, &json!({"what": "tracks", "edit": "podcast"}));
    assert_eq!(
        (&last["edit"], &last["seconds"]),
        (&json!("podcast"), &json!(2.0))
    );
    assert_eq!(track(&last, "01 Pastor.wav")[s..], a[2 * s..]);
    let last = export(&c, &json!({"what": "tracks"}));
    assert_eq!(
        (&last["edit"], &last["seconds"]),
        (&Value::Null, &json!(3.0))
    );
}

/// An export is of the list as it was when asked for: an edit made while it waits
/// doesn't change it (the list is taken then).
#[test]
fn an_export_takes_the_list_as_it_was_asked_for() {
    let root = TempDir::new("mixer-edit-export-then");
    let dir = recording(root.path(), "Service", [ramp(0), ramp(7)], &[]);
    let c = offline(root.path(), &dir);
    c.edit_open_in(Some("podcast"), Some(Store::Local)).unwrap();
    c.edit_ops(&cut(SECOND, 2 * SECOND), None, None, None)
        .unwrap();
    // (An export begins once the change of the desk under way is done.)
    let turn = c.shared.editing.lock_ok();
    let id = c.render(&json!({"what": "tracks"})).unwrap();
    c.edit_undo(1).unwrap();
    drop(turn);
    let last = ended(&c, &id);
    assert_eq!(last["ok"], true, "{last}");
    assert_eq!(
        (&last["seconds"], &last["edit_rev"]),
        (&json!(2.0), &json!(1))
    );
}

/// While an export of a recording runs, its edit lists are not changed: each change is
/// refused, saying why, and the list stays as it is; reading goes on. An export of
/// another recording refuses nothing of it.
#[test]
fn an_edit_is_refused_while_the_recording_is_exported() {
    let root = TempDir::new("mixer-edit-exported");
    let dir = recording(root.path(), "Service", [ramp(0), ramp(7)], &[]);
    let c = offline(root.path(), &dir);
    c.edit_open_in(Some("podcast"), Some(Store::Local)).unwrap();
    c.edit_ops(&cut(SECOND, 2 * SECOND), None, None, None)
        .unwrap();
    let was = c.edit_get(None, None, None, None).unwrap();
    let running = render::Running::begin(&c.shared, &dir);
    for refused in [
        c.edit_ops(&cut(0, SECOND / 2), None, None, None).err(),
        c.edit_undo(1).err(),
        c.edit_redo(1).err(),
        c.edit_rename("podcast", "radio").err(),
        c.edit_delete("podcast").err(),
        c.edit_store("podcast", Store::Library, false).err(),
    ] {
        assert_eq!(refused.as_deref(), Some(render::EDIT_BUSY));
    }
    assert_eq!(c.edit_get(None, None, None, None).unwrap(), was);
    drop(running);
    let other = render::Running::begin(&c.shared, &root.path().join("Other"));
    c.edit_undo(1).unwrap();
    drop(other);
    c.edit_redo(1).unwrap();
}

/// The mix moves of an export are read through the list it is made through, whichever
/// is open: the open one's timeline; as recorded with `"edit": false`; another list's
/// named. (Channel 1's fader goes to -60 dB at 1.5 s; the open list cuts away 0.5 s to
/// 1.5 s, so on its timeline the move is at 0.5 s.)
#[test]
fn an_exports_moves_go_through_the_list_it_names() {
    let root = TempDir::new("mixer-edit-export-moves");
    let dir = recording(root.path(), "Service", [ramp(0), ramp(7)], &[]);
    let lines = [
        json!({"at": 0, "rate": RATE, "base": "desk.json"}),
        json!({"at": 3 * SECOND / 2, "set": {"channels": {"0": {"fader": -60.0}}}}),
    ];
    let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
    std::fs::write(dir.join(crate::record::moves::FILE), text).unwrap();
    let c = offline(root.path(), &dir);
    // (A list as recorded, then the one open.)
    c.edit_open_in(Some("whole"), Some(Store::Local)).unwrap();
    c.edit_open_in(Some("podcast"), Some(Store::Local)).unwrap();
    c.edit_ops(&cut(SECOND / 2, 3 * SECOND / 2), None, None, None)
        .unwrap();
    let rms = |x: &[f32]| (x.iter().map(|v| v * v).sum::<f32>() / x.len().max(1) as f32).sqrt();
    // Channel 1's stem from 0.6 s to 1 s of an export of the first second.
    let late = |edit: Value| {
        let mut ask = json!({"what": "stems", "from": 0, "to": 1});
        if !edit.is_null() {
            ask["edit"] = edit;
        }
        let last = export(&c, &ask);
        assert_eq!(last["ok"], true, "{last}");
        let file = last["files"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|f| f["file"].as_str())
            .find(|f| f.starts_with("stems/01"))
            .unwrap_or_else(|| panic!("no stem of channel 1: {last}"))
            .to_owned();
        let s = read_wav(&PathBuf::from(last["folder"].as_str().unwrap()).join(file)).remove(0);
        let r = RATE as usize;
        rms(&s[3 * r / 5..r])
    };
    let open = late(Value::Null);
    assert!(open < 0.005, "through the list open: {open}");
    let recorded = late(json!(false));
    assert!(recorded > 0.02, "as recorded: {recorded}");
    let whole = late(json!("whole"));
    assert!(whole > 0.02, "through the other list: {whole}");
}

/// Waveform data through a list: the timeline's (shorter), a muted region silent, the
/// rest the recorded pairs where they now are; without the list as recorded, unchanged.
#[test]
fn peaks_go_through_the_list() {
    let root = TempDir::new("mixer-edit-peaks");
    let dir = recording(root.path(), "Service", [ramp(0), ramp(7)], &[]);
    let c = offline(root.path(), &dir);
    let level = Some(256);
    let recorded = c.peaks("Service", 1, level, None, None, None).unwrap();
    c.desk(&json!({"edit_cut_fade_ms": 0})).unwrap();
    c.edit_open_in(Some("podcast"), Some(Store::Local)).unwrap();
    // (On the recorded pairs' edges: pairs 100 to 300 cut away; 50 to 100 muted.)
    c.edit_ops(&cut(25_600, 76_800), None, None, None).unwrap();
    let a = c
        .edit_ops(
            &json!([{"op": "split", "at": 12_800, "lanes": [1]}]),
            None,
            None,
            None,
        )
        .unwrap();
    let later = a["added"][0].as_str().unwrap().to_owned();
    c.edit_ops(
        &json!([{"op": "set", "region": later, "mute": true}]),
        None,
        None,
        None,
    )
    .unwrap();
    let e = c
        .peaks("Service", 1, level, None, None, Some("podcast"))
        .unwrap();
    assert_eq!(e["edit"], "podcast");
    assert_eq!(e["frames"], LEN as u64 - 51_200);
    assert_eq!(e["level"], 256);
    let pairs = |v: &Value, k: &str| -> Vec<i64> {
        v[k].as_array()
            .unwrap()
            .iter()
            .map(|x| x.as_i64().unwrap())
            .collect()
    };
    for k in ["min", "max"] {
        let (got, was) = (pairs(&e, k), pairs(&recorded, k));
        assert_eq!(got.len(), (LEN - 51_200).div_ceil(256), "{k}");
        assert_eq!(got[..50], was[..50], "{k}: as recorded");
        assert!(got[50..100].iter().all(|x| *x == 0), "{k}: muted");
        assert_eq!(got[100..], was[300..], "{k}: closed up");
    }
    // A span of it.
    let part = c
        .peaks(
            "Service",
            1,
            level,
            Some(256 * 99),
            Some(256 * 102),
            Some("podcast"),
        )
        .unwrap();
    assert_eq!(part["from"], 256 * 99);
    assert_eq!(
        pairs(&part, "max"),
        [
            0,
            pairs(&recorded, "max")[300],
            pairs(&recorded, "max")[301]
        ]
    );
    // Without the list: as recorded, unchanged; a list it doesn't have refused.
    assert_eq!(
        c.peaks("Service", 1, level, None, None, None).unwrap(),
        recorded
    );
    let e = c
        .peaks("Service", 1, level, None, None, Some("nope"))
        .unwrap_err();
    assert!(e.contains("nope"), "{e}");
}
