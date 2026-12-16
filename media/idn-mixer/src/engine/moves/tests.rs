use super::*;
use crate::engine::{ConsoleConfig, OfflineConfig};
use crate::record::Transport;
use idn_common::pcm::Pcm;
use idn_common::testing::{TempDir, wait_for};
use idn_common::wav::WavWriter;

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
            }],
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
            }],
            None,
        )
        .unwrap();
    let all = c.moves(&t, None, None, &Select::default()).unwrap();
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

fn sine(freq: f32, amp: f32, n: usize, rate: u32) -> Vec<f32> {
    (0..n)
        .map(|k| amp * (std::f32::consts::TAU * freq * k as f32 / rate as f32).sin())
        .collect()
}

/// A recording of two tracks (inputs 1 and 2), 3 s, in `root`: its folder.
fn recording(root: &Path, name: &str, rate: u32) -> PathBuf {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    let n = 3 * rate as usize;
    let tracks = [sine(440.0, 0.25, n, rate), sine(880.0, 0.1, n, rate)];
    for (file, t) in ["01 Pastor.wav", "02 Keys.wav"].iter().zip(&tracks) {
        let mut w = WavWriter::create(&dir.join(file), Pcm::F32, 1, rate).unwrap();
        w.write(t).unwrap();
        w.sync().unwrap();
    }
    let session = json!({"rate": rate, "started": "2026-01-01 10:00:00", "tracks": [
        {"channel": 1, "name": "Pastor", "input": 1, "file": "01 Pastor.wav"},
        {"channel": 2, "name": "Keys", "input": 2, "file": "02 Keys.wav"},
    ]});
    std::fs::write(dir.join("session.json"), session.to_string()).unwrap();
    dir
}

fn rms(x: &[f32]) -> f32 {
    (x.iter().map(|v| v * v).sum::<f32>() / x.len().max(1) as f32).sqrt()
}

/// Channel 1's stem of an export of 0–2 s, waited for.
fn stem_of(c: &Console) -> Vec<f32> {
    let id = c
        .render(&json!({"from": 0, "to": 2, "what": "stems"}))
        .unwrap();
    let end = Instant::now() + Duration::from_secs(60);
    let last = loop {
        let s = c.render_state();
        if s["last"]["id"] == id["id"] {
            break s["last"].clone();
        }
        assert!(Instant::now() < end, "the export did not end: {s}");
        std::thread::sleep(Duration::from_millis(20));
    };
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
