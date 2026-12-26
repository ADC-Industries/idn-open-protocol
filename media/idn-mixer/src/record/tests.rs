use super::*;

#[test]
fn a_track_in_parts_plays_as_one() {
    let dir = idn_common::testing::TempDir::new("mixer-parts");
    for (name, from) in [("01 Vox.wav", 0), ("01 Vox part 2.wav", 100)] {
        let mut w = wav_out(&dir.join(name), 48_000, Format::Float32).unwrap();
        let s: Vec<f32> = (from..from + 100).map(|i| i as f32 / 1000.0).collect();
        w.write(&s).unwrap();
        w.sync().unwrap();
    }
    // No session.json: one track (the part isn't a second one), 200 frames; a part
    // with no first part is a track of its own.
    let mut w = wav_out(&dir.join("02 Bass part 2.wav"), 48_000, Format::Float32).unwrap();
    w.write(&[0.5; 50]).unwrap();
    w.sync().unwrap();
    let mut ses = Session::open(&dir).unwrap();
    assert_eq!((ses.files.len(), ses.frames), (2, 200));
    ses.seek(90).unwrap();
    let b = ses.read(20, 4).unwrap().unwrap();
    let want: Vec<f32> = (90..110).map(|i| i as f32 / 1000.0).collect();
    assert_eq!(b[0].1, want, "across the parts' join");
}

fn dir(name: &str) -> idn_common::testing::TempDir {
    idn_common::testing::TempDir::new(&format!("mixer-rec-{name}"))
}

/// Samples that never came (blocks the clock skipped) are silence in the recording, where
/// they were lost: what follows stays in time, the place a marker goes counts them, and
/// the status says how much was filled. Nothing is owed before the first block.
#[test]
fn lost_blocks_are_silence_in_the_recording() {
    let root = dir("lost");
    let tracks = vec![Track {
        input: 0,
        channel: 1,
        name: "Lead".into(),
    }];
    let rec = Recorder::start(&root, Some("Gap"), tracks, 48_000, 96).unwrap();
    let block = vec![vec![0.25f32; 96]];
    rec.lost(960);
    rec.push(&block);
    assert_eq!(rec.position(), 96, "nothing owed before the first block");
    // More than the writer's piece of silence at once, and not a multiple of it.
    rec.lost(10_000);
    rec.push(&block);
    assert_eq!(rec.position(), 96 + 10_000 + 96);
    let st = rec.stop();
    assert_eq!(st["seconds"].as_f64().unwrap(), 10_192.0 / 48_000.0);
    assert_eq!(st["silence_s"].as_f64().unwrap(), 10_000.0 / 48_000.0);
    let mut w = WavIn::open(&root.join("Gap").join("01 Lead.wav")).unwrap();
    assert_eq!(w.frames, 10_192);
    let mut out = vec![Vec::new()];
    w.read(10_192, &mut out).unwrap();
    assert!(out[0][..96].iter().all(|v| *v == 0.25));
    assert!(out[0][96..10_096].iter().all(|v| *v == 0.0));
    assert!(out[0][10_096..].iter().all(|v| *v == 0.25));
}

/// A sample that is no number is silence in a recording, a wild one held as the desk holds
/// it; the rest is as it came, above full scale too.
#[test]
fn wild_samples_are_held_in_the_recording() {
    let root = dir("wild");
    let tracks = vec![Track {
        input: 0,
        channel: 1,
        name: "Lead".into(),
    }];
    let rec = Recorder::start(&root, Some("Wild"), tracks, 48_000, 6).unwrap();
    rec.push(&[vec![0.1, f32::NAN, 1e38, -1e38, f32::INFINITY, 1.5]]);
    rec.stop();
    let mut w = WavIn::open(&root.join("Wild").join("01 Lead.wav")).unwrap();
    let mut out = vec![Vec::new()];
    w.read(6, &mut out).unwrap();
    assert_eq!(out[0], [0.1, 0.0, 64.0, -64.0, 0.0, 1.5]);
}

/// Samples lost after the last block, before the stop, are silence at the recording's end,
/// counted as any others.
#[test]
fn samples_lost_before_the_stop_are_written() {
    let root = dir("lost-end");
    let tracks = vec![Track {
        input: 0,
        channel: 1,
        name: "Lead".into(),
    }];
    let rec = Recorder::start(&root, Some("End"), tracks, 48_000, 96).unwrap();
    rec.push(&[vec![0.25f32; 96]]);
    rec.lost(5000);
    let st = rec.stop();
    assert_eq!(st["error"], Value::Null);
    assert_eq!(st["seconds"].as_f64().unwrap(), 5096.0 / 48_000.0);
    assert_eq!(st["silence_s"].as_f64().unwrap(), 5000.0 / 48_000.0);
    let mut w = WavIn::open(&root.join("End").join("01 Lead.wav")).unwrap();
    assert_eq!(w.frames, 5096);
    let mut out = vec![Vec::new()];
    w.read(5096, &mut out).unwrap();
    assert!(out[0][..96].iter().all(|v| *v == 0.25));
    assert!(out[0][96..].iter().all(|v| *v == 0.0));
}

/// A disk that takes nothing more isn't waited for without an end: the stop answers, saying
/// so, and the recording is marked as being made until its files are finished.
#[test]
fn a_stop_leaves_a_disk_that_hangs() {
    let root = dir("hung");
    let tracks = vec![Track {
        input: 0,
        channel: 1,
        name: "Lead".into(),
    }];
    let mut rec = Recorder::start(&root, Some("Hung"), tracks, 48_000, 96).unwrap();
    rec.push(&[vec![0.25f32; 96]]);
    // Its writer's end held back, as a disk does.
    rec.disk_wait = Duration::from_millis(50);
    let writer = rec.thread.take().unwrap();
    let (answers, disk) = std::sync::mpsc::channel::<()>();
    rec.thread = Some(std::thread::spawn(move || {
        let _ = disk.recv();
        writer.join().unwrap()
    }));
    let folder = rec.dir.clone();
    let st = rec.stop();
    let e = st["error"].as_str().unwrap();
    assert!(e.contains("doesn't answer"), "{e}");
    assert!(made_here(&folder), "its files aren't finished yet");
    answers.send(()).unwrap();
    idn_common::testing::wait_for("its files' end", Duration::from_secs(20), || {
        !made_here(&folder)
    });
    let w = WavIn::open(&folder.join("01 Lead.wav")).unwrap();
    assert_eq!(w.frames, 96);
}

/// A gap as long as the most silence written for one is filled; a longer one (a machine
/// that slept for hours) ends the recording where it was, saying why, with none of it
/// written and nothing taken after it.
#[test]
fn a_gap_too_long_ends_the_recording() {
    let root = dir("gap");
    let tracks = vec![Track {
        input: 0,
        channel: 1,
        name: "Lead".into(),
    }];
    let setup = Setup {
        gap_max_s: Some(1),
        ..Default::default()
    };
    let rec = Recorder::start_with(&root, Some("Slept"), tracks, 48_000, 96, &setup).unwrap();
    let block = [vec![0.25f32; 96]];
    rec.push(&block);
    rec.lost(48_000);
    rec.push(&block);
    assert_eq!(rec.error(), None);
    // (In two parts: one gap all the same.)
    rec.lost(40_000);
    rec.lost(3 * 3600 * 48_000);
    let e = rec.error().expect("ended");
    assert!(e.contains("record_gap_max_s"), "{e}");
    rec.push(&block);
    rec.lost(10);
    let at = 96 + 48_000 + 96;
    assert_eq!(rec.position(), at);
    // The writer ends by itself, the files' headers written.
    idn_common::testing::wait_for("the writer's end", Duration::from_secs(20), || {
        rec.ended.load(std::sync::atomic::Ordering::Acquire)
    });
    let st = rec.stop();
    assert_eq!(st["error"], e);
    assert_eq!(st["seconds"].as_f64().unwrap(), at as f64 / 48_000.0);
    assert_eq!(st["silence_s"], 1.0);
    let w = WavIn::open(&root.join("Slept").join("01 Lead.wav")).unwrap();
    assert_eq!(w.frames, at);
}

/// Recorded tracks read back as they went in; the session maps them to their inputs;
/// a soundcheck plays them in order, locates, loops.
#[test]
fn record_then_play_back() {
    let root = dir("rt");
    let tracks = vec![
        Track {
            input: 2,
            channel: 1,
            name: "Pastor/Lectern".into(),
        },
        Track {
            input: 5,
            channel: 2,
            name: "Keys".into(),
        },
    ];
    let rec = Recorder::start(&root, Some("Sunday"), tracks, 48_000, 128).unwrap();
    assert!(rec.dir.ends_with("Sunday"));
    // 100 blocks of 96: input 2 a ramp, input 5 its negative; the others noise.
    for b in 0..100 {
        let block: Vec<Vec<f32>> = (0..8)
            .map(|i| {
                (0..96)
                    .map(|k| {
                        let v = ((b * 96 + k) as f32) / 10_000.0;
                        match i {
                            2 => v,
                            5 => -v,
                            _ => 0.5,
                        }
                    })
                    .collect()
            })
            .collect();
        rec.push(&block);
    }
    let st = rec.stop();
    assert_eq!(st["seconds"].as_f64().unwrap(), 9600.0 / 48_000.0);
    assert_eq!(st["dropped_blocks"], 0);
    let folder = root.join("Sunday");
    assert!(folder.join("01 Pastor_Lectern.wav").exists() && folder.join("02 Keys.wav").exists());
    let mut w = WavIn::open(&folder.join("02 Keys.wav")).unwrap();
    assert_eq!((w.channels, w.rate, w.frames), (1, 48_000, 9600));
    let mut out = vec![Vec::new()];
    w.read(5, &mut out).unwrap();
    assert_eq!(out[0], [0.0, -0.0001, -0.0002, -0.0003, -0.0004]);
    assert_eq!(recordings(&root)[0]["name"], "Sunday");
    // Played back: the same samples on inputs 2 and 5.
    let sc = Soundcheck::open(&folder, 96, 8, 48_000).unwrap();
    assert_eq!(sc.inputs, [2, 5]);
    assert!(sc.next().is_none(), "paused at first");
    sc.transport(Transport::Play);
    let mut got = None;
    for _ in 0..100 {
        if let Some(b) = sc.next() {
            got = Some(b);
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let b = got.expect("a block");
    let on = |i: usize| {
        b.iter()
            .find(|(k, _)| *k == i)
            .map(|(_, v)| v.clone())
            .unwrap()
    };
    assert_eq!(on(2)[1], 0.0001);
    assert_eq!(on(5)[1], -0.0001);
    // Played: back to the reader to be freed (as the clock thread hands it).
    sc.done(b);
    // Locate to 0.1 s: the next block starts at frame 4800.
    sc.transport(Transport::Locate(0.1));
    let mut got = None;
    for _ in 0..100 {
        if let Some(b) = sc.next() {
            got = Some(b);
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let b = got.unwrap();
    assert!((b.iter().find(|(k, _)| *k == 2).unwrap().1[0] - 0.48).abs() < 1e-6);
    // Wrong rate: refused.
    assert!(Soundcheck::open(&folder, 96, 8, 44_100).is_err());
}

/// A recording with no frames: refused to play, and its reader, looping, ends there
/// and sleeps rather than going round at once for ever.
#[test]
fn an_empty_recording_ends_rather_than_spinning() {
    let root = dir("empty");
    let mut w = wav_out(&root.join("01 Vox.wav"), 48_000, Format::Float32).unwrap();
    w.sync().unwrap();
    drop(w);
    let err = Soundcheck::open(&root, 96, 4, 48_000)
        .err()
        .expect("refused");
    assert!(err.to_string().contains("empty"), "{err}");
    let session = Session::open(&root).unwrap();
    assert_eq!(session.frames, 0);
    let st = Arc::new((
        Mutex::new(PlayState {
            playing: true,
            looped: true,
            queue: VecDeque::new(),
            read_at: 0,
            locate: None,
            played: 0,
            underruns: 0,
            ended: false,
            error: None,
            section: None,
            plan: 0,
            frames: 0,
            whole: None,
            following: false,
            at_end: false,
            missing: Vec::new(),
            edit: None,
            edits: 0,
            moved: Vec::new(),
        }),
        Condvar::new(),
    ));
    let stop = Arc::new(AtomicBool::new(false));
    let (s2, stop2) = (st.clone(), stop.clone());
    // (No played blocks come back in this test: the sender is kept so the reader's
    // channel stays open.)
    let (_used_tx, used_rx) = std::sync::mpsc::sync_channel::<Block>(1);
    let at = root.to_path_buf();
    let t = std::thread::spawn(move || {
        read_ahead(session, &at, &s2, &stop2, &used_rx, 96, 4, 16);
    });
    let mut ended = false;
    for _ in 0..200 {
        if st.0.lock_ok().ended {
            ended = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        ended,
        "the looping reader ends on a recording with no frames"
    );
    assert!(st.0.lock_ok().queue.is_empty());
    {
        let _g = st.0.lock_ok();
        stop.store(true, Ordering::Relaxed);
    }
    st.1.notify_all();
    t.join().unwrap();
}

/// Loop turned on after the reader hit the end, blocks still queued: those blocks are
/// kept and the reader goes round after them, rather than a locate dropping them.
#[test]
fn loop_on_at_the_end_keeps_what_is_read_ahead() {
    let root = dir("loop-end");
    let mut w = wav_out(&root.join("01 Vox.wav"), 48_000, Format::Float32).unwrap();
    w.write(&[0.25; 400]).unwrap();
    w.sync().unwrap();
    drop(w);
    // 400 frames in blocks of 96: five blocks, then the end.
    let sc = Soundcheck::open(&root, 96, 4, 48_000).unwrap();
    let mut ended = false;
    for _ in 0..200 {
        if sc.st.0.lock_ok().ended {
            ended = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(ended, "the reader reaches the end");
    assert_eq!(sc.st.0.lock_ok().queue.len(), 5);
    sc.transport(Transport::Loop(true));
    {
        let g = sc.st.0.lock_ok();
        assert!(
            g.locate.is_none() && !g.ended,
            "no locate: the reader goes round"
        );
        assert!(g.queue.len() >= 5, "what was read ahead is kept");
    }
    let mut at = Vec::new();
    for _ in 0..200 {
        let g = sc.st.0.lock_ok();
        if g.queue.len() >= 6 {
            at = g.queue.iter().take(6).map(|(a, _)| *a).collect();
            break;
        }
        drop(g);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        at,
        [0, 96, 192, 288, 384, 0],
        "the end, then round to the start"
    );
}

/// A folder of other WAVs (16 and 24-bit PCM, stereo): its channels to inputs in order.
#[test]
fn plays_a_consoles_own_wavs() {
    let root = dir("pcm");
    let write = |name: &str, bits: u16, ch: u16, samples: &[i32]| {
        let size = (bits / 8) as u32;
        let data = samples.len() as u32 * size;
        let mut b = Vec::new();
        b.extend_from_slice(b"RIFF");
        b.extend_from_slice(&(36 + data).to_le_bytes());
        b.extend_from_slice(b"WAVEfmt ");
        b.extend_from_slice(&16u32.to_le_bytes());
        b.extend_from_slice(&1u16.to_le_bytes());
        b.extend_from_slice(&ch.to_le_bytes());
        b.extend_from_slice(&48_000u32.to_le_bytes());
        b.extend_from_slice(&(48_000 * size * ch as u32).to_le_bytes());
        b.extend_from_slice(&((size * ch as u32) as u16).to_le_bytes());
        b.extend_from_slice(&bits.to_le_bytes());
        b.extend_from_slice(b"data");
        b.extend_from_slice(&data.to_le_bytes());
        for s in samples {
            b.extend_from_slice(&s.to_le_bytes()[..size as usize]);
        }
        std::fs::write(root.join(name), b).unwrap();
    };
    write("a.wav", 16, 1, &[16384; 200]);
    write("b.wav", 24, 2, &[-4_194_304, 4_194_304].repeat(200));
    let s = Session::open(&root).unwrap();
    assert_eq!(s.inputs(), [0, 1, 2]);
    assert_eq!(s.frames, 200);
    let sc = Soundcheck::open(&root, 96, 4, 48_000).unwrap();
    sc.transport(Transport::Play);
    let mut got = None;
    for _ in 0..100 {
        if let Some(b) = sc.next() {
            got = Some(b);
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let b = got.unwrap();
    let on = |i: usize| b.iter().find(|(k, _)| *k == i).unwrap().1[0];
    assert_eq!((on(0), on(1), on(2)), (0.5, -0.5, 0.5));
}

/// Every file in `dir` last changed `ago` before now (a desk that stopped that long
/// ago).
fn age(dir: &Path, ago: Duration) {
    let t = std::time::SystemTime::now() - ago;
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let f = std::fs::File::options().write(true).open(e.path()).unwrap();
        f.set_modified(t).unwrap();
    }
}

/// A manifest of `files`, track k on input k + 1, at 48 kHz.
fn manifest(dir: &Path, files: &[&str]) {
    let tracks: Vec<Value> = files
        .iter()
        .enumerate()
        .map(|(i, f)| json!({"channel": i + 1, "name": f, "input": i + 1, "file": f}))
        .collect();
    let v = json!({"rate": 48_000, "tracks": tracks});
    std::fs::write(dir.join(SESSION), v.to_string()).unwrap();
}

/// Frames `from..to` of a ramp (frame k is k / 48000).
fn ramp(from: usize, to: usize) -> Vec<f32> {
    (from..to).map(|k| k as f32 / 48_000.0).collect()
}

/// A track the manifest names whose file isn't there: the recording opens all the
/// same, that track silent on its input and said missing. Followed, its file is taken
/// in once it has come as far as the others are read, from that place on.
#[test]
fn a_track_whose_file_is_not_there_is_silent_until_it_comes() {
    let root = dir("missing");
    manifest(&root, &["01 Vox.wav", "02 Bass.wav"]);
    idn_library::recording::mark_growing(&root).unwrap();
    let mut vox = wav_out(&root.join("01 Vox.wav"), 48_000, Format::Float32).unwrap();
    vox.write(&[0.25; 4800]).unwrap();
    vox.sync().unwrap();
    let mut s = Session::open_now(&root).unwrap();
    assert!(s.following());
    assert_eq!(s.missing(), ["02 Bass.wav"]);
    assert_eq!((s.inputs(), s.missing_inputs()), (vec![0, 1], vec![1]));
    assert_eq!((s.labels().len(), s.labels_there().len()), (2, 1));
    assert_eq!(s.frames, 4800, "the tracks there");
    let b = s.read(960, 4).unwrap().unwrap();
    assert_eq!(b.len(), 2);
    assert_eq!(b[0], (0, vec![0.25; 960]));
    assert_eq!(b[1], (1, vec![0.0; 960]), "silent");
    // Its file comes, behind where the others are read: not taken yet.
    let mut bass = wav_out(&root.join("02 Bass.wav"), 48_000, Format::Float32).unwrap();
    bass.write(&ramp(0, 480)).unwrap();
    bass.sync().unwrap();
    s.look();
    assert_eq!(s.missing(), ["02 Bass.wav"]);
    // Past there: taken in, read from where the others are.
    bass.write(&ramp(480, 4800)).unwrap();
    bass.sync().unwrap();
    s.look();
    assert!(s.missing().is_empty());
    assert_eq!(s.frames, 4800);
    let b = s.read(960, 4).unwrap().unwrap();
    assert_eq!(b[1], (1, ramp(960, 1920)));
    // A recording not followed: opened with it silent, as said.
    drop(bass);
    std::fs::remove_file(root.join("02 Bass.wav")).unwrap();
    idn_library::recording::clear_growing(&root).unwrap();
    let s = Session::open_now(&root).unwrap();
    assert!(!s.following());
    assert_eq!(s.missing(), ["02 Bass.wav"]);
    let sc = Soundcheck::open(&root, 96, 4, 48_000).unwrap();
    assert_eq!(sc.inputs, [0, 1]);
    assert_eq!(sc.status()["missing"], json!(["02 Bass.wav"]));
    // None of its tracks there: no recording.
    drop((sc, vox));
    std::fs::remove_file(root.join("01 Vox.wav")).unwrap();
    assert!(Session::open(&root).is_err());
}

/// A recording whose desk stopped before it finished it (killed: its mark left, its
/// headers behind what it wrote): a follower takes it as ended once nothing of it
/// changed for [`GONE_AFTER`] (not the library's minute), and plays all that was
/// written, its lengths from the files' sizes; opened afresh, the same. A mark touched
/// is a desk still at it.
#[test]
fn a_recording_whose_desk_stopped_is_played_to_all_it_wrote() {
    let root = dir("stopped");
    manifest(&root, &["01 Vox.wav"]);
    idn_library::recording::mark_growing(&root).unwrap();
    let mut w = wav_out(&root.join("01 Vox.wav"), 48_000, Format::Float32).unwrap();
    w.write(&[0.25; 4800]).unwrap();
    w.sync().unwrap();
    // Written since its header was last brought up to date.
    w.write(&[0.25; 2400]).unwrap();
    std::io::Write::flush(w.get_mut()).unwrap();
    drop(w);
    let mut s = Session::open_now(&root).unwrap();
    assert!(s.following() && being_made(&root));
    assert_eq!(s.frames, 7200);
    // Nothing changed for longer than the follower waits: ended, though the library
    // still keeps it out of a backup for a while.
    age(&root, GONE_AFTER + Duration::from_secs(5));
    assert!(!being_made(&root) && idn_library::recording::growing(&root));
    s.look();
    assert!(!s.following());
    assert_eq!(
        s.frames, 7200,
        "all that was written, not the header's 4800"
    );
    let mut again = Session::open_now(&root).unwrap();
    assert!(!again.following());
    assert_eq!(again.frames, 7200);
    // Its mark touched: being made again.
    let lock = root.join(idn_library::recording::LOCK);
    std::fs::File::options()
        .write(true)
        .open(&lock)
        .unwrap()
        .set_modified(std::time::SystemTime::now())
        .unwrap();
    assert!(being_made(&root));
    // (It had only paused: followed again, by the one that followed it and the one opened
    // meanwhile.)
    s.look();
    again.look();
    assert!(s.following() && again.following());
    // Its folder gone from sight (its disk is away): neither ended nor cut short.
    let away = root.with_extension("away");
    std::fs::rename(&root, &away).unwrap();
    s.look();
    assert!(s.following());
    assert_eq!((s.frames, making(&root)), (7200, Making::Unknown));
    std::fs::rename(&away, &root).unwrap();
    // Nothing changed for longer than the library waits: ended for good.
    age(
        &root,
        idn_library::recording::STALE + Duration::from_secs(5),
    );
    s.look();
    assert!(!s.looking());
    assert_eq!(making(&root), Making::Ended);
}

/// What the desk plays of every WAV it may meet: its rate, a frame's bytes, where its
/// sound starts, and its frames as its header has them and by the file's size (as a
/// recording being made is followed).
#[test]
fn the_sound_of_odd_wavs() {
    let root = dir("odd-wavs");
    let want = [
        ("as written", Some((48_000, 4, 58, 4, 4))),
        ("not brought up to date", Some((48_000, 4, 58, 4, 4))),
        ("no size known", Some((48_000, 4, 58, 4, 4))),
        ("cut short", Some((48_000, 4, 58, 2, 2))),
        ("header behind its sound", Some((48_000, 4, 58, 2, 4))),
        ("markers after its sound", Some((48_000, 4, 58, 4, 4))),
        ("chunks before its sound", Some((44_100, 4, 68, 2, 2))),
        ("an extensible format", Some((48_000, 3, 68, 2, 2))),
        ("sixty-four chunks first", Some((48_000, 2, 556, 2, 2))),
        ("its sound past 64 KB", Some((48_000, 2, 70_052, 2, 2))),
        ("a long format", None),
        ("8-bit samples", None),
        ("no channels", None),
        ("no rate", Some((0, 2, 44, 2, 2))),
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
        let got = WavIn::open(&path).ok().map(|mut w| {
            // Read without a seek first: from its first sample.
            let mut out = vec![Vec::new(); usize::from(w.channels)];
            assert_eq!(w.read(100, &mut out).unwrap() as u64, w.frames, "{name}");
            assert!(
                out.iter().flatten().all(|s| *s == 0.0),
                "{name}: sound only"
            );
            let by_size = frames_now(&path, w.data_at, w.frame_bytes(), true).unwrap();
            (w.rate, w.frame_bytes(), w.data_at, w.frames, by_size)
        });
        assert_eq!(got, want, "{name}");
    }
}
