//! A recording's set-up (§M.34): its track format, the desk's settings beside it, its
//! waveform data written as it records, and the growing mark while it does.

use super::*;

fn dir(name: &str) -> idn_common::testing::TempDir {
    idn_common::testing::TempDir::new(&format!("mixer-setup-{name}"))
}

fn tracks() -> Vec<Track> {
    vec![
        Track {
            input: 0,
            channel: 1,
            name: "Vox".into(),
        },
        Track {
            input: 1,
            channel: 2,
            name: "Keys".into(),
        },
    ]
}

/// Frame `k`'s sample on input 0 (input 1: a slower one, negative).
fn wave(k: usize) -> f32 {
    0.8 * (k as f32 * 0.01).sin()
}

/// `blocks` blocks of 96 frames into `rec`.
fn feed(rec: &Recorder, blocks: usize) {
    for b in 0..blocks {
        let block: Vec<Vec<f32>> = (0..2)
            .map(|i| {
                (0..96)
                    .map(|k| {
                        let n = b * 96 + k;
                        if i == 0 { wave(n) } else { -0.5 * wave(n / 3) }
                    })
                    .collect()
            })
            .collect();
        rec.push(&block);
    }
}

fn modified(p: &Path) -> std::time::SystemTime {
    std::fs::metadata(p).unwrap().modified().unwrap()
}

/// 24-bit tracks: three bytes a sample on disk, the session saying so, and played back
/// as they went in (to 24 bits).
#[test]
fn pcm24_tracks_play_back() {
    let root = dir("pcm24");
    let setup = Setup {
        format: Format::Pcm24,
        ..Default::default()
    };
    let rec = Recorder::start_with(&root, Some("Take"), tracks(), 48_000, 96, &setup).unwrap();
    feed(&rec, 100);
    let st = rec.stop();
    assert_eq!(
        (st["format"].as_str(), st["bytes"].as_u64()),
        (Some("pcm24"), Some(9600 * 3 * 2))
    );
    let folder = root.join("Take");
    let session: Value =
        serde_json::from_slice(&std::fs::read(folder.join(SESSION)).unwrap()).unwrap();
    assert_eq!(session["format"], "pcm24");
    let w = WavIn::open(&folder.join("01 Vox.wav")).unwrap();
    assert_eq!(
        (w.channels, w.rate, w.frames, w.bits),
        (1, 48_000, 9600, 24)
    );
    assert_eq!(
        std::fs::metadata(folder.join("01 Vox.wav")).unwrap().len(),
        44 + 9600 * 3
    );
    let mut s = Session::open(&folder).unwrap();
    assert_eq!(s.frames, 9600);
    let b = s.read(9600, 2).unwrap().unwrap();
    let vox = &b.iter().find(|(i, _)| *i == 0).unwrap().1;
    for (k, v) in vox.iter().enumerate() {
        assert!((v - wave(k)).abs() < 2.0 / 8_388_608.0, "frame {k}: {v}");
    }
}

/// The growing mark from after `session.json` to after the desk's settings at the end;
/// `desk.json` written before the tracks, `desk-end.json` at the stop.
#[test]
fn growing_while_it_records() {
    let root = dir("growing");
    let setup = Setup {
        desk: Some("Main desk".into()),
        settings: Some(br#"{"solo_afl": true}"#.to_vec()),
        ..Default::default()
    };
    let rec = Recorder::start_with(&root, Some("Take"), tracks(), 48_000, 96, &setup).unwrap();
    let d = rec.dir.clone();
    let lock = d.join(idn_library::recording::LOCK);
    assert!(lock.is_file(), "growing while it records");
    assert!(idn_library::recording::growing(&d));
    assert!(
        modified(&d.join(SESSION)) <= modified(&lock),
        "session.json first"
    );
    assert!(
        modified(&lock) <= modified(&d.join(DESK)),
        "then the desk's settings"
    );
    assert_eq!(
        std::fs::read(d.join(DESK)).unwrap(),
        br#"{"solo_afl": true}"#
    );
    let session: Value = serde_json::from_slice(&std::fs::read(d.join(SESSION)).unwrap()).unwrap();
    assert_eq!(
        (session["desk"].as_str(), session["format"].as_str()),
        (Some("Main desk"), Some("float32"))
    );
    feed(&rec, 10);
    let st = rec.stop_with(Some(br#"{"solo_afl": false}"#));
    assert!(
        st.get("desk_error").is_none() && st.get("lock_error").is_none(),
        "{st}"
    );
    assert!(!lock.exists(), "let go at the stop");
    assert_eq!(
        std::fs::read(d.join(DESK_END)).unwrap(),
        br#"{"solo_afl": false}"#
    );
    // A recorder dropped unstopped (its desk gone) lets go too.
    let rec = Recorder::start(&root, Some("Dropped"), tracks(), 48_000, 96).unwrap();
    let lock = rec.dir.join(idn_library::recording::LOCK);
    assert!(lock.is_file());
    feed(&rec, 5);
    drop(rec);
    assert!(!lock.exists());
}

/// The peaks written as it records are those made from its finished tracks, byte for
/// byte; the listing says the recording has them, and not once one is gone.
#[test]
fn live_peaks_are_made_peaks() {
    let root = dir("peaks");
    let rec = Recorder::start(&root, Some("Take"), tracks(), 48_000, 96).unwrap();
    // (Past a second: the writer flushes a growing file once a second's worth.)
    feed(&rec, 700);
    let d = rec.dir.clone();
    rec.stop();
    let cancel = AtomicBool::new(false);
    for (n, track) in RecordingFolder::new(&d).track_files().unwrap() {
        let live = std::fs::read(peaks::path_for(&track)).unwrap();
        let made = d.join(format!("made {n}.peaks"));
        peaks::make(&track, &made, &cancel).unwrap();
        assert_eq!(live, std::fs::read(&made).unwrap(), "track {n}");
        std::fs::remove_file(made).unwrap();
        let r = peaks::read(&peaks::path_for(&track), 4096, 0, None).unwrap();
        assert_eq!((r.frames, r.growing), (700 * 96, false));
    }
    assert_eq!(
        RecordingFolder::new(&d)
            .track_files()
            .unwrap()
            .into_iter()
            .map(|(n, _)| n)
            .collect::<Vec<_>>(),
        [1, 2]
    );
    assert_eq!(recordings(&root)[0]["peaks"], true);
    std::fs::remove_file(d.join("02 Keys.peaks")).unwrap();
    assert_eq!(recordings(&root)[0]["peaks"], false);
}

/// A channel's name far too long for a file's is cut in its track's file name, at a
/// character's edge, and whole in the session; the recording's own name likewise.
#[test]
fn long_names_are_cut_for_files() {
    let root = dir("long-names");
    let long = "\u{e9}t\u{e9} ".repeat(80);
    let tracks = vec![Track {
        input: 0,
        channel: 1,
        name: long.clone(),
    }];
    let rec = Recorder::start(&root, Some(&long), tracks, 48_000, 96).unwrap();
    rec.push(&[vec![0.25f32; 96]]);
    let d = rec.dir.clone();
    rec.stop();
    assert!(d.file_name().unwrap().len() <= 200);
    let files = RecordingFolder::new(&d).track_files().unwrap();
    let file = files[0].1.file_name().unwrap().to_string_lossy();
    assert!(
        file.starts_with("01 \u{e9}t\u{e9} ") && file.len() <= 107,
        "{file}"
    );
    assert!(!file.contains(" .wav"), "{file}");
    let session: Value = serde_json::from_slice(&std::fs::read(d.join(SESSION)).unwrap()).unwrap();
    assert_eq!(session["tracks"][0]["name"], long.as_str());
}

/// A recording that can't be started leaves no folder behind.
#[cfg(target_os = "linux")]
#[test]
fn a_failed_start_leaves_nothing() {
    let top = idn_common::testing::TempDir::new("mixer-start-failed");
    // (As deep as a path goes: the recording's folder can be made, no file in it.)
    let mut root = top.path().to_owned();
    loop {
        let left = 4085 - root.as_os_str().len() - 1;
        let n = if left > 200 { 150 } else { left };
        root.push("d".repeat(n));
        if n == left {
            break;
        }
    }
    let e = Recorder::start(&root, Some("Take"), tracks(), 48_000, 96).err();
    assert!(e.is_some(), "no file fits there");
    assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
    assert!(!made_here(&root.join("Take")));
}
