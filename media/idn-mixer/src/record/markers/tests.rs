//! Markers' tests: kept through a crash, placed back in time, in the WAVs' own chunks (a
//! track in parts too) that still play, the data limit, ids, a finished recording's
//! edits.

use super::*;
use crate::record::{Format, Recorder, SESSION, Track, WavIn, recordings, wav_out};
use serde_json::json;

fn dir(name: &str) -> idn_common::testing::TempDir {
    idn_common::testing::TempDir::new(&format!("mixer-markers-{name}"))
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

/// Frame `k`'s sample on input 0 (input 1 has its negative).
fn ramp(k: usize) -> f32 {
    k as f32 / 100_000.0
}

/// `blocks` blocks of 96 frames into `rec`.
fn feed(rec: &Recorder, blocks: usize) {
    for b in 0..blocks {
        let block: Vec<Vec<f32>> = (0..2)
            .map(|i| {
                (0..96)
                    .map(|k| {
                        let v = ramp(b * 96 + k);
                        if i == 0 { v } else { -v }
                    })
                    .collect()
            })
            .collect();
        rec.push(&block);
    }
}

fn named(n: &str) -> MarkerFields {
    MarkerFields {
        name: Some(n.into()),
        ..Default::default()
    }
}

fn cue(id: u32, at: u32, label: &str) -> WavCue {
    WavCue {
        id,
        at,
        label: label.into(),
    }
}

/// [`super::change`], the WAVs given it at once: why they couldn't be, if they couldn't.
fn change<T>(
    dir: &Path,
    live: Option<(&Store, u64)>,
    f: impl FnOnce(&mut MarkerList, u64) -> Result<T, String>,
) -> Result<(T, Option<String>), String> {
    super::change(dir, live, f).map(|(out, wavs)| (out, wavs.now()))
}

/// Changes left for later: the WAVs get all of them in one write, when the recording is
/// settled or once it is quiet; a failure is told, but not of a folder gone.
#[test]
fn the_wavs_get_a_row_of_changes_together() {
    let root = dir("later");
    let rec = Recorder::start(&root, Some("Row"), tracks(), 48_000, 96).unwrap();
    feed(&rec, 100);
    let folder = rec.dir.clone();
    rec.stop();
    let wav = folder.join("01 Vox.wav");
    let (tx, told) = std::sync::mpsc::channel();
    let add = |at: u64| {
        let (_, wavs) = super::change(&folder, None, |l, _| l.add(at, named("M"), None)).unwrap();
        let tx = tx.clone();
        wavs.later(move |e| tx.send(e).unwrap());
    };
    add(100);
    add(200);
    assert_eq!(listing(&folder).len(), 2, "on disk at once");
    settle(&folder);
    assert_eq!(
        wav_cues(&wav).unwrap(),
        [cue(1, 100, "M"), cue(2, 200, "M")]
    );
    // By itself, once quiet.
    add(300);
    let end = Instant::now() + Duration::from_secs(20);
    while wav_cues(&wav).map_or(0, |c| c.len()) < 3 {
        assert!(Instant::now() < end, "not written");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(told.try_recv().is_err(), "nothing failed");
    // (A track's file gone: said. The whole folder gone: nothing to say.)
    add(400);
    std::fs::remove_file(&wav).unwrap();
    settle(&folder);
    assert!(told.try_recv().unwrap().contains("01 Vox.wav"));
    let (tx, told) = std::sync::mpsc::channel();
    Wavs(Some(folder.clone())).later(move |e| tx.send(e).unwrap());
    std::fs::remove_dir_all(&folder).unwrap();
    settle(&folder);
    assert!(told.try_recv().is_err());
}

/// A recording still being made by another desk (its growing mark there) keeps its WAVs byte
/// for byte whatever is changed of its markers; once it has ended they get them.
#[test]
fn a_growing_recordings_wavs_are_left_alone() {
    let root = dir("growing");
    let rec = Recorder::start(&root, Some("Other"), tracks(), 48_000, 96).unwrap();
    feed(&rec, 100);
    let folder = rec.dir.clone();
    rec.stop();
    let wav = folder.join("01 Vox.wav");
    // As its desk has it between two updates of its header: sound past what that says.
    let mut f = OpenOptions::new().append(true).open(&wav).unwrap();
    f.write_all(&[7u8; 402]).unwrap();
    drop(f);
    idn_library::recording::mark_growing(&folder).unwrap();
    let before = std::fs::read(&wav).unwrap();
    let ((), wavs) =
        super::change(&folder, None, |l, _| l.add(100, named("M"), None).map(drop)).unwrap();
    wavs.later(|_| {});
    std::thread::sleep(QUIET * 2 + Duration::from_millis(500));
    assert_eq!(listing(&folder).len(), 1);
    assert_eq!(std::fs::read(&wav).unwrap(), before);
    settle(&folder);
    assert_eq!(std::fs::read(&wav).unwrap(), before);
    let (_, why) = change(&folder, None, |l, _| l.add(200, named("N"), None)).unwrap();
    assert_eq!(why.as_deref(), Some(idn_library::recording::GROWING));
    idn_library::recording::clear_growing(&folder).unwrap();
    let end = Instant::now() + Duration::from_secs(20);
    while wav_cues(&wav).map_or(0, |c| c.len()) < 2 {
        assert!(Instant::now() < end, "not written");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Markers are on disk as they are placed: a recording cut off (its recorder dropped,
/// never stopped) keeps them, and its WAVs get them at the next change.
#[test]
fn markers_survive_a_crash() {
    let root = dir("crash");
    let rec = Recorder::start(&root, Some("Crash"), tracks(), 48_000, 96).unwrap();
    feed(&rec, 100);
    let (m, wav) = place(
        &rec.markers,
        rec.position(),
        named("Verse"),
        0,
        Some("Booth".into()),
    )
    .unwrap();
    assert_eq!(wav, Wavs(None), "its stop gives them to its WAVs");
    assert_eq!(
        (m.id, m.at_samples, m.name.as_str(), m.by.as_deref()),
        (1, 9600, "Verse", Some("Booth"))
    );
    assert_eq!(m.at_s, 0.2);
    assert_eq!(rec.status()["markers"][0]["name"], "Verse");
    let folder = rec.dir.clone();
    // Cut off: no stop.
    drop(rec);
    assert_eq!(listing(&folder), [m]);
    assert!(
        wav_cues(&folder.join("01 Vox.wav")).unwrap().is_empty(),
        "not stopped: not in the WAVs yet"
    );
    // A change on the recording now finished: both markers into the WAVs.
    let (m2, wav) = change(&folder, None, |l, len| {
        assert_eq!(len, 9600);
        l.add(4800, MarkerFields::default(), None)
    })
    .unwrap();
    assert_eq!(wav, None);
    assert_eq!((m2.id, m2.name.as_str()), (2, "Marker 2"));
    for f in ["01 Vox.wav", "02 Keys.wav"] {
        assert_eq!(
            wav_cues(&folder.join(f)).unwrap(),
            [cue(2, 4800, "Marker 2"), cue(1, 9600, "Verse")],
            "{f}"
        );
        assert_eq!(WavIn::open(&folder.join(f)).unwrap().frames, 9600);
    }
}

/// `ago_ms` places a marker that far back, to the sample, never before the start.
#[test]
fn a_late_press_goes_back_in_time() {
    let root = dir("ago");
    let rec = Recorder::start(&root, Some("Late"), tracks(), 48_000, 96).unwrap();
    feed(&rec, 100);
    let at = |ago: u64| {
        place(
            &rec.markers,
            rec.position(),
            MarkerFields::default(),
            ago,
            None,
        )
        .unwrap()
        .0
        .at_samples
    };
    assert_eq!(at(0), 9600);
    assert_eq!(at(100), 4800);
    assert_eq!(at(1), 9552);
    assert_eq!(at(5000), 0, "not before the start");
    let folder = rec.dir.clone();
    let st = rec.stop();
    let ids: Vec<u64> = st["markers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_u64().unwrap())
        .collect();
    assert_eq!(ids, [4, 2, 3, 1], "by their place");
    assert!(st.get("markers_error").is_none(), "{st}");
    // At the stop, into the WAVs.
    assert_eq!(
        wav_cues(&folder.join("01 Vox.wav")).unwrap(),
        [
            cue(4, 0, "Marker 4"),
            cue(2, 4800, "Marker 2"),
            cue(3, 9552, "Marker 3"),
            cue(1, 9600, "Marker 1"),
        ]
    );
    // Listed with the recording; no site clock here.
    let list = recordings(&root);
    assert_eq!(list[0]["markers"].as_array().unwrap().len(), 4);
    assert!(list[0]["start_site_ns"].is_null());
}

/// A track in parts: each marker in the part its sample falls in, at its place there;
/// the chunks round-trip, are replaced rather than added to, and the parts still play as
/// one. A part cut off before its header was first written, and one cut off while its
/// markers were being written, both open with all their sound and are mended.
#[test]
fn markers_go_into_each_part_of_a_track() {
    let root = dir("parts");
    let ramp_of = |r: std::ops::Range<usize>| r.map(ramp).collect::<Vec<f32>>();
    let mut w = wav_out(&root.join("01 Vox.wav"), 48_000, Format::Float32).unwrap();
    w.write(&ramp_of(0..100)).unwrap();
    w.sync().unwrap();
    drop(w);
    // (Its header never written: it says no data.)
    let mut w = wav_out(&root.join("01 Vox part 2.wav"), 48_000, Format::Float32).unwrap();
    w.write(&ramp_of(100..200)).unwrap();
    drop(w);
    std::fs::write(
        root.join(SESSION),
        json!({"rate": 48_000, "tracks": [
            {"channel": 1, "name": "Vox", "input": 1, "file": "01 Vox.wav"}
        ]})
        .to_string(),
    )
    .unwrap();
    let (p1, p2) = (root.join("01 Vox.wav"), root.join("01 Vox part 2.wav"));
    let before = std::fs::read(&p1).unwrap();
    // A 32-bit float mono WAV's header: 58 bytes.
    let size = |cues: &[WavCue]| 58 + 400 + cue_chunks(cues).len() as u64;
    let len = |p: &Path| std::fs::metadata(p).unwrap().len();
    let riff_ok = |p: &Path| {
        let b = std::fs::read(p).unwrap();
        u32_at(&b, 4) as usize == b.len() - 8
    };
    let (_, wav) = change(&root, None, |l, len| {
        assert_eq!(len, 200);
        l.add(50, named("A"), None)?;
        l.add(150, named("B"), None)?;
        l.add(200, named("End"), None)
    })
    .unwrap();
    assert_eq!(wav, None);
    let one = [cue(1, 50, "A")];
    let two = [cue(2, 50, "B"), cue(3, 100, "End")];
    assert_eq!(wav_cues(&p1).unwrap(), one);
    assert_eq!(wav_cues(&p2).unwrap(), two);
    assert_eq!((len(&p1), len(&p2)), (size(&one), size(&two)));
    assert!(riff_ok(&p1) && riff_ok(&p2));
    // Part 2's header made true: its data 100 frames.
    let b = std::fs::read(&p2).unwrap();
    assert_eq!(u32_at(&b, 54), 400);
    for p in [&p1, &p2] {
        assert_eq!(WavIn::open(p).unwrap().frames, 100);
    }
    // Played as one, as before.
    let mut s = Session::open(&root).unwrap();
    assert_eq!(s.frames, 200);
    s.seek(90).unwrap();
    let b = s.read(20, 1).unwrap().unwrap();
    assert_eq!(b[0].1, ramp_of(90..110));
    drop(s);
    // Renamed: the chunks replaced, not added to.
    change(&root, None, |l, _| l.set(1, named("Intro"), None)).unwrap();
    let one = [cue(1, 50, "Intro")];
    assert_eq!(wav_cues(&p1).unwrap(), one);
    assert_eq!(len(&p1), size(&one));
    // Moved to the other part.
    change(&root, None, |l, _| {
        l.set(1, MarkerFields::default(), Some(120))
    })
    .unwrap();
    assert!(wav_cues(&p1).unwrap().is_empty());
    assert_eq!(std::fs::read(&p1).unwrap(), before, "back as it was");
    assert_eq!(
        wav_cues(&p2).unwrap(),
        [cue(1, 20, "Intro"), cue(2, 50, "B"), cue(3, 100, "End")]
    );
    // Cut off while its markers were being written: the RIFF back at the data's end,
    // the chunks half there.
    let mut b = std::fs::read(&p2).unwrap();
    b.truncate(458 + 30);
    b[4..8].copy_from_slice(&450u32.to_le_bytes());
    std::fs::write(&p2, &b).unwrap();
    assert_eq!(WavIn::open(&p2).unwrap().frames, 100);
    change(&root, None, |l, _| l.set(3, named("Out"), None)).unwrap();
    let two = [cue(1, 20, "Intro"), cue(2, 50, "B"), cue(3, 100, "Out")];
    assert_eq!(wav_cues(&p2).unwrap(), two);
    assert_eq!(len(&p2), size(&two));
    assert!(riff_ok(&p2));
    let mut w = WavIn::open(&p2).unwrap();
    let mut out = vec![Vec::new()];
    w.read(100, &mut out).unwrap();
    assert_eq!(out[0], ramp_of(100..200));
}

/// `data` up to 1 KB of JSON, kept as given; more is refused, using no id; null clears it.
#[test]
fn data_is_kept_up_to_1_kb() {
    let mut l = MarkerList::new(48_000);
    let with = |d: Value| MarkerFields {
        data: Some(d),
        ..Default::default()
    };
    // 1022 characters and two quotes: 1024 bytes.
    let ok = json!("x".repeat(1022));
    let m = l.add(0, with(ok.clone()), None).unwrap();
    assert_eq!(m.data, Some(ok));
    let e = l.add(0, with(json!("x".repeat(1023))), None).unwrap_err();
    assert!(e.contains("1024"), "{e}");
    assert!(
        l.set(m.id, with(json!({"k": "x".repeat(1100)})), None)
            .is_err()
    );
    assert_eq!(l.markers.len(), 1, "nothing added by a refusal");
    assert_eq!(l.next_id, 2, "no id used by a refusal");
    assert_eq!(l.markers[0].data, m.data, "nor changed");
    assert_eq!(l.set(1, with(Value::Null), None).unwrap().data, None);
    // Names: trimmed, none gives "Marker N", control characters refused.
    assert_eq!(l.add(0, named("  Song 1 "), None).unwrap().name, "Song 1");
    assert_eq!(l.set(2, named(""), None).unwrap().name, "Marker 2");
    assert!(l.add(0, named("a\nb"), None).is_err());
}

/// Ids are never used twice in a recording, the last one deleted included, across
/// reloads; a folder of other WAVs keeps its markers in `markers.json` alone.
#[test]
fn ids_never_come_back() {
    let root = dir("ids");
    let mut w = wav_out(&root.join("a.wav"), 48_000, Format::Float32).unwrap();
    w.write(&[0.0; 480]).unwrap();
    w.sync().unwrap();
    drop(w);
    let add = |s: f64| {
        change(&root, None, |l, _| {
            let at = l.samples(s)?;
            l.add(at, MarkerFields::default(), None)
        })
        .unwrap()
        .0
    };
    assert_eq!((add(0.001).id, add(0.002).id, add(0.003).id), (1, 2, 3));
    assert_eq!(add(0.004).at_samples, 192);
    change(&root, None, |l, _| l.delete(2)).unwrap();
    change(&root, None, |l, _| l.delete(4)).unwrap();
    assert_eq!(
        add(0.005).id,
        5,
        "the last one deleted: its id not used again"
    );
    let ids: Vec<u32> = listing(&root).iter().map(|m| m.id).collect();
    assert_eq!(ids, [1, 3, 5]);
    assert!(change(&root, None, |l, _| l.delete(2)).is_err());
    assert!(wav_cues(&root.join("a.wav")).unwrap().is_empty());
}

/// A finished recording's markers changed and deleted: `markers.json` and every track's
/// WAV follow, and the WAVs read as before.
#[test]
fn a_finished_recordings_markers_are_edited() {
    let root = dir("edit");
    let rec = Recorder::start(&root, Some("Sunday"), tracks(), 48_000, 96).unwrap();
    feed(&rec, 100);
    let folder = rec.dir.clone();
    let fields = MarkerFields {
        name: Some("Sermon".into()),
        color: Some("#ff8800".into()),
        kind: Some("sermon".into()),
        data: Some(json!({"item": 7})),
    };
    let _ = place(&rec.markers, rec.position(), fields, 100, None).unwrap();
    let st = rec.stop();
    assert_eq!(st["markers"][0]["kind"], "sermon");
    for f in ["01 Vox.wav", "02 Keys.wav"] {
        assert_eq!(wav_cues(&folder.join(f)).unwrap(), [cue(1, 4800, "Sermon")]);
    }
    // Renamed and moved, its colour cleared, the rest kept.
    let changed = MarkerFields {
        name: Some("Message".into()),
        color: Some(String::new()),
        ..Default::default()
    };
    let (m, _) = change(&folder, None, |l, _| l.set(1, changed, Some(2400))).unwrap();
    assert_eq!(
        (m.name.as_str(), m.at_samples, m.at_s, m.color.as_deref()),
        ("Message", 2400, 0.05, None)
    );
    assert_eq!(
        (m.kind.as_deref(), m.data.clone()),
        (Some("sermon"), Some(json!({"item": 7})))
    );
    assert_eq!(listing(&folder), [m]);
    for f in ["01 Vox.wav", "02 Keys.wav"] {
        assert_eq!(
            wav_cues(&folder.join(f)).unwrap(),
            [cue(1, 2400, "Message")]
        );
    }
    // Deleted: out of the WAVs too.
    change(&folder, None, |l, _| l.delete(1)).unwrap();
    assert!(listing(&folder).is_empty());
    let mut w = WavIn::open(&folder.join("02 Keys.wav")).unwrap();
    assert_eq!(w.frames, 9600);
    assert!(wav_cues(&folder.join("02 Keys.wav")).unwrap().is_empty());
    w.seek(9599).unwrap();
    let mut out = vec![Vec::new()];
    w.read(1, &mut out).unwrap();
    assert_eq!(out[0], [-ramp(9599)]);
}

/// What the markers' writer reads of every WAV it may meet: where its sound starts, a
/// frame's bytes and the sound's true length.
#[test]
fn the_layout_of_odd_wavs() {
    let root = dir("odd-wavs");
    let want = [
        ("as written", Some((58, 4, 16))),
        ("not brought up to date", Some((58, 4, 16))),
        ("no size known", Some((58, 4, 16))),
        ("cut short", Some((58, 4, 8))),
        ("header behind its sound", Some((58, 4, 16))),
        ("markers after its sound", Some((58, 4, 16))),
        ("chunks before its sound", Some((68, 4, 8))),
        ("an extensible format", Some((68, 3, 6))),
        ("sixty-four chunks first", Some((556, 2, 4))),
        ("its sound past 64 KB", Some((70_052, 2, 4))),
        ("a long format", None),
        ("8-bit samples", Some((44, 1, 4))),
        ("no channels", None),
        ("no rate", Some((44, 2, 4))),
        ("a short format", None),
        ("sound before its format", None),
        ("no sound", None),
        ("cut in its format", None),
        ("cut in its head", None),
        ("an RF64", None),
    ];
    let files = idn_common::testing::odd_wavs();
    assert_eq!(files.len(), want.len());
    for ((name, bytes), (of, want)) in files.into_iter().zip(want) {
        assert_eq!(name, of);
        let path = root.join("x.wav");
        std::fs::write(&path, bytes).unwrap();
        let got = layout(&mut File::open(&path).unwrap()).ok();
        assert_eq!(
            got.map(|l| (l.data_at, l.frame, l.data_len)),
            want,
            "{name}"
        );
    }
}
