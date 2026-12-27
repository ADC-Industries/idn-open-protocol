//! `idn-codec` as the media worker: files read and made by it for this process, which runs no
//! FFmpeg for them.

use idn_common::code::{Code, code_of};
use idn_common::media_worker::{
    self as worker, Job, Listen, SoundAbout, SoundFormat, SoundReader, SoundWriter,
};
use idn_common::testing::{TempDir, skip, wait_until};
use idn_ffmpeg::media::{AudioReader, AudioReaderConfig};
use idn_mixer::render::finish::{Chapter, Job as Export, Plan, RawWriter, Stream, finish};
use idn_mixer::render::{Fades, Format};
use std::io::{ErrorKind, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const LIMIT: Duration = Duration::from_secs(120);
const RATE: u32 = 48_000;

/// The built `idn-codec` is this process's media worker.
fn with_idn_codec() {
    let codec = env!("CARGO_BIN_EXE_idn-codec").into();
    worker::set_program(codec, vec![worker::ARGUMENT.into()]);
    worker::ready().unwrap();
}

fn go() -> AtomicBool {
    AtomicBool::new(false)
}

/// Whether `format` can be made here; said when not.
fn can_make(format: SoundFormat) -> bool {
    let there = worker::can_make(format);
    if let Err(e) = &there {
        skip("ffmpeg", e);
    }
    there.is_ok()
}

/// An uncompressed video at `path`: `n` grey pictures of `w` × `h`, 25 a second.
fn video(path: &Path, (w, h): (usize, usize), n: usize) {
    let f = std::fs::File::create(path).unwrap();
    let mut f = std::io::BufWriter::new(f);
    writeln!(f, "YUV4MPEG2 W{w} H{h} F25:1 Ip A1:1 C420mpeg2").unwrap();
    for i in 0..n {
        f.write_all(b"FRAME\n").unwrap();
        for y in 0..h {
            let line: Vec<u8> = (0..w).map(|x| (x * 7 + y * 5 + 3 * i) as u8).collect();
            f.write_all(&line).unwrap();
        }
        f.write_all(&vec![128u8; w * h / 2]).unwrap();
    }
    f.flush().unwrap();
}

/// A video's facts, its thumbnail and its copy come from the worker; a file that isn't
/// media is that file's error, not a missing worker's.
#[test]
fn a_librarys_work_is_done_by_idn_codec() {
    with_idn_codec();
    let d = TempDir::new("idn-worker-files");
    let src = d.join("in.y4m");
    video(&src, (640, 360), 50);
    let f = worker::facts(&src, LIMIT, &go()).unwrap();
    assert_eq!(
        (f["width"].as_u64(), f["height"].as_u64()),
        (Some(640), Some(360))
    );
    let jpeg = worker::thumbnail(&src, Duration::from_secs(1), LIMIT, &go()).unwrap();
    assert!(jpeg.starts_with(&[0xff, 0xd8]), "{:?}", jpeg.get(..4));

    let bad = d.join("bad.mp4");
    std::fs::write(&bad, b"not a video").unwrap();
    let e = worker::facts(&bad, LIMIT, &go()).unwrap_err();
    assert!(!worker::is_missing(&e), "{e}");

    if let Err(e) = worker::can_copy() {
        skip("ffmpeg", e);
        return;
    }
    let to = d.join("copy.mp4");
    worker::copy(&src, &to, 180, 500, 96, LIMIT, &go()).unwrap();
    let f = worker::facts(&to, LIMIT, &go()).unwrap();
    assert_eq!(
        (f["height"].as_u64(), f["codec"].as_str()),
        (Some(180), Some("h264"))
    );
}

/// A copy is ended by its stop flag and by its time limit, at once.
#[test]
fn a_copy_told_to_stop_ends() {
    with_idn_codec();
    if let Err(e) = worker::can_copy() {
        skip("ffmpeg", e);
        return;
    }
    let d = TempDir::new("idn-worker-stop");
    // (Several seconds of work at the least.)
    let (src, to) = (d.join("in.y4m"), d.join("copy.mp4"));
    video(&src, (1920, 1080), 100);
    let copy = |limit, stop: &AtomicBool| {
        let t = Instant::now();
        let r = worker::copy(&src, &to, 1080, 8000, 96, limit, stop);
        (r, t.elapsed())
    };
    let (r, took) = copy(Duration::from_millis(100), &go());
    assert_eq!(r.unwrap_err().kind(), ErrorKind::TimedOut);
    assert!(took < Duration::from_secs(10), "{took:?}");
    let stop = Arc::new(go());
    let later = stop.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        later.store(true, Ordering::Relaxed);
    });
    let (r, took) = copy(LIMIT, &stop);
    assert_eq!(r.unwrap_err().kind(), ErrorKind::Interrupted);
    assert!(took < Duration::from_secs(10), "{took:?}");
}

/// A worker whose input closes in the middle of its job (whoever asked has died) ends, and
/// takes the file it was making with it; one given no job ends too.
#[test]
fn a_worker_left_alone_ends() {
    with_idn_codec();
    let start = || -> Child {
        let mut c = Command::new(env!("CARGO_BIN_EXE_idn-codec"));
        c.arg(worker::ARGUMENT)
            .stdin(Stdio::piped())
            .stderr(Stdio::null());
        c.spawn().unwrap()
    };
    let mut idle = start();
    drop(idle.stdin.take());
    let status = idle.wait().unwrap();
    assert_eq!(status.code(), Some(i32::from(worker::NOT_THE_JOB)));

    if !can_make(SoundFormat::Flac) {
        return;
    }
    let d = TempDir::new("idn-worker-alone");
    let to = d.join("a.flac");
    let job = Job::Sound {
        to: to.clone(),
        format: SoundFormat::Flac,
        rate: RATE,
        channels: 2,
        about: SoundAbout::default(),
    };
    let mut busy = start();
    let mut input = busy.stdin.take().unwrap();
    writeln!(input, "{}", serde_json::to_string(&job).unwrap()).unwrap();
    input.flush().unwrap();
    assert!(wait_until(Duration::from_secs(20), || to.exists()));
    drop(input);
    assert!(!busy.wait().unwrap().success());
    assert!(!to.exists());
}

/// A sound writer dropped before the end leaves no worker, and its stop flag ends one.
#[test]
fn a_sound_file_told_to_stop_ends() {
    with_idn_codec();
    if !can_make(SoundFormat::Flac) {
        return;
    }
    let d = TempDir::new("idn-worker-sound-stop");
    let stop = Arc::new(go());
    let about = SoundAbout::default();
    let to = d.join("a.flac");
    let mut w = SoundWriter::create(&to, SoundFormat::Flac, RATE, 2, &about, stop.clone()).unwrap();
    let second = vec![0.1f32; 2 * RATE as usize];
    w.write(&second).unwrap();
    stop.store(true, Ordering::Relaxed);
    let e = (0..10_000).find_map(|_| w.write(&second).err());
    assert_eq!(e.unwrap().kind(), ErrorKind::Interrupted);
}

/// Whether `text` is somewhere in `file`.
fn has(file: &[u8], text: &[u8]) -> bool {
    file.windows(text.len()).any(|w| w == text)
}

/// The desk's MP3, Opus and FLAC, each a file of the sound's length and level, with its tags
/// and its chapters, whether finished from a raw copy or written as it comes; nothing else is
/// left.
#[test]
fn exports_with_tags_and_chapters() {
    with_idn_codec();
    let d = TempDir::new("idn-worker-export");
    let level = 10f32.powf(-12.0 / 20.0);
    let s: Vec<f32> = (0..4 * RATE)
        .map(|k| level * (std::f32::consts::TAU * 440.0 * (k % RATE) as f32 / RATE as f32).sin())
        .collect();
    let mut raw = RawWriter::create(&d.join("a.f32"), RATE, 2).unwrap();
    raw.write(&[&s, &s], s.len()).unwrap();
    let raw = raw.done().unwrap();
    let tags = [
        ("title".to_owned(), "Sunday".to_owned()),
        ("artist".to_owned(), "The band".to_owned()),
    ];
    let chapters = [
        Chapter {
            at_s: 0.0,
            name: "Welcome".into(),
        },
        // (Past the half second: the Ogg writer's own comment had it a second late.)
        Chapter {
            at_s: 2.891,
            name: "Song one".into(),
        },
    ];
    for (format, codec) in [
        (Format::Mp3 { kbps: 128 }, "mp3"),
        (Format::Opus { kbps: 96 }, "opus"),
        (Format::Flac, "flac"),
    ] {
        if !can_make(format.encoder().unwrap()) {
            continue;
        }
        let job = Export {
            plan: Plan::AS_IT_IS,
            fades: Fades::default(),
            format,
            tags: &tags,
            chapters: &chapters,
        };
        let dst = d.join(format!("out.{}", format.ext()));
        finish(&raw, &dst, &job, &go(), &|_| {}).unwrap_or_else(|e| panic!("{format:?}: {e}"));
        let streamed = d.join(format!("streamed.{}", format.ext()));
        let mut w = Stream::open(&streamed, RATE, 2, s.len() as u64, &job).unwrap();
        for x in s.chunks(1000) {
            w.write(&[x, x], x.len(), &go()).unwrap();
        }
        w.close(&go()).unwrap();
        for file in [&dst, &streamed] {
            let bytes = std::fs::read(file).unwrap();
            assert!(has(&bytes, b"Sunday") && has(&bytes, b"The band"));
            assert!(has(&bytes, b"Welcome") && has(&bytes, b"Song one"));
            match format {
                Format::Mp3 { .. } => {
                    // (A chapter's start and end, ms.)
                    let times = [2891u32.to_be_bytes(), 4000u32.to_be_bytes()].concat();
                    assert!(has(&bytes, b"CHAP") && has(&bytes, &times));
                }
                _ => assert!(has(&bytes, b"CHAPTER002=00:00:02.891")),
            }
            let cfg = AudioReaderConfig {
                sample_rate: RATE,
                ..Default::default()
            };
            let mut a = AudioReader::open(file, cfg).unwrap();
            assert_eq!(a.info().codec, codec);
            assert_eq!((a.info().sample_rate, a.info().channels), (RATE, 2));
            let frames = a.length().unwrap() as f64;
            let seconds = frames / f64::from(RATE);
            assert!((seconds - 4.0).abs() < 0.1, "{format:?}: {seconds}");
            let mut second = vec![0f32; 2 * RATE as usize];
            a.read(u64::from(RATE), &mut second).unwrap();
            let peak = second.iter().fold(0f32, |m, x| m.max(x.abs()));
            let db = 20.0 * peak.log10();
            assert!((db + 12.0).abs() < 1.0, "{format:?}: {db}");
        }
    }
    let left: Vec<_> = std::fs::read_dir(d.path())
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains(".part"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

/// The sound of an MP3, an Opus and a FLAC file as a transcript takes it: mono at 16 kHz, as
/// long as the file, everything at its own time; a part of it from its own place.
#[test]
fn a_files_sound_comes_from_the_worker() {
    with_idn_codec();
    let d = TempDir::new("idn-worker-listen");
    // Four seconds, a tone from the first second on, on one side only.
    let s: Vec<f32> = (0..4 * RATE)
        .flat_map(|k| {
            let on = if k < RATE { 0.0 } else { 0.5 };
            let t = 440.0 * (k % RATE) as f32 / RATE as f32;
            [on * (std::f32::consts::TAU * t).sin(), 0.0]
        })
        .collect();
    let starts = |s: &[f32]| s.iter().position(|x| x.abs() > 0.15).unwrap() as f64 / 16_000.0;
    let read = |what: &Listen| {
        let mut r = SoundReader::open(what, LIMIT, Arc::new(go())).unwrap();
        assert_eq!(r.rate(), 16_000);
        let (mut all, mut buf) = (Vec::new(), vec![0f32; 7000]);
        loop {
            let n = r.read(&mut buf).unwrap();
            all.extend_from_slice(&buf[..n]);
            if n < buf.len() {
                return (all, r.length_ms());
            }
        }
    };
    for (format, name) in [
        (SoundFormat::Mp3 { kbps: 128 }, "a.mp3"),
        (SoundFormat::Opus { kbps: 96 }, "a.opus"),
        (SoundFormat::Flac, "a.flac"),
    ] {
        if !can_make(format) {
            continue;
        }
        let path = d.join(name);
        let about = SoundAbout::default();
        let mut w = SoundWriter::create(&path, format, RATE, 2, &about, Arc::new(go())).unwrap();
        w.write(&s).unwrap();
        w.finish(LIMIT).unwrap();
        let whole = Listen::whole(&path, 16_000);
        let (all, ms) = read(&whole);
        let secs = all.len() as f64 / 16_000.0;
        assert!((secs - 4.0).abs() < 0.1, "{name}: {secs}");
        assert!(
            ms.is_some_and(|ms| ms.abs_diff(4000) < 100),
            "{name}: {ms:?}"
        );
        assert!(
            (starts(&all) - 1.0).abs() < 0.05,
            "{name}: {}",
            starts(&all)
        );
        let (part, ms) = read(&Listen {
            from_ms: 750,
            to_ms: Some(1750),
            ..whole
        });
        assert_eq!((part.len(), ms), (16_000, Some(1000)), "{name}");
        assert!(
            (starts(&part) - 0.25).abs() < 0.05,
            "{name}: {}",
            starts(&part)
        );
    }
}

/// A file's sound refused: one without sound, one that isn't media. Its stop flag ends one
/// that is read.
#[test]
fn a_files_sound_refused_or_stopped() {
    with_idn_codec();
    let d = TempDir::new("idn-worker-listen-no");
    let silent = d.join("silent.y4m");
    video(&silent, (64, 36), 5);
    let bad = d.join("bad.m4a");
    std::fs::write(&bad, b"not a song").unwrap();
    for path in [&silent, &bad] {
        let what = Listen::whole(path, 16_000);
        let e = SoundReader::open(&what, LIMIT, Arc::new(go()))
            .err()
            .unwrap();
        assert_eq!(code_of(&e), Code::Unsupported, "{e}");
        assert_eq!(e.to_string() == worker::NO_SOUND, path == &silent, "{e}");
    }
    if !can_make(SoundFormat::Flac) {
        return;
    }
    let long = d.join("long.flac");
    let about = SoundAbout::default();
    let mut w =
        SoundWriter::create(&long, SoundFormat::Flac, RATE, 1, &about, Arc::new(go())).unwrap();
    let ten = vec![0.1f32; 10 * RATE as usize];
    for _ in 0..12 {
        w.write(&ten).unwrap();
    }
    w.finish(LIMIT).unwrap();
    let stop = Arc::new(go());
    let what = Listen::whole(&long, 16_000);
    let mut r = SoundReader::open(&what, LIMIT, stop.clone()).unwrap();
    let mut second = vec![0f32; 16_000];
    assert_eq!(r.read(&mut second).unwrap(), 16_000);
    stop.store(true, Ordering::Relaxed);
    // (What came already may be read first.)
    let e = (0..120).find_map(|_| r.read(&mut second).err());
    assert_eq!(e.map(|e| e.kind()), Some(ErrorKind::Interrupted));
}
