use super::*;
use crate::mux::{AacEncoder, About, Chapter, Muxer, StreamSpec};
use idn_common::testing::{TempDir, skip, wait_until};

const LIMIT: Duration = Duration::from_secs(120);

/// An uncompressed video at `path`, `n` pictures of `w` × `h` at `fps`, picture `i`'s luma
/// at (x, y) by `luma`, its chroma (Cb, Cr) the same all over: no encoder needed.
fn uncompressed(
    path: &Path,
    (w, h): (usize, usize),
    (fps, n): (u32, usize),
    luma: impl Fn(usize, usize, usize) -> u8,
    (cb, cr): (u8, u8),
) {
    let mut b = format!("YUV4MPEG2 W{w} H{h} F{fps}:1 Ip A1:1 C420mpeg2\n").into_bytes();
    let c = w.div_ceil(2) * h.div_ceil(2);
    for i in 0..n {
        b.extend_from_slice(b"FRAME\n");
        for y in 0..h {
            b.extend((0..w).map(|x| luma(i, x, y)));
        }
        b.resize(b.len() + c, cb);
        b.resize(b.len() + c, cr);
    }
    std::fs::write(path, b).unwrap();
}

/// A picture that moves.
fn moving(i: usize, x: usize, y: usize) -> u8 {
    (40 + (x + y / 2 + 8 * i) % 160) as u8
}

/// Whether copies can be made here; said when not.
fn an_encoder() -> bool {
    let there = can_copy();
    if let Err(e) = &there {
        skip("ffmpeg", e);
    }
    there.is_ok()
}

fn never() -> AtomicBool {
    AtomicBool::new(false)
}

/// The video of `from` as it is, with `secs` seconds of a tone, in the MP4 `to`.
fn with_sound(from: &Path, to: &Path, secs: usize) {
    const WAIT: Duration = Duration::from_secs(30);
    let mut d = Demuxer::open(&from.to_string_lossy()).unwrap();
    let mut aac = AacEncoder::open(44_100, 96, true).unwrap();
    let sound = aac.parameters().unwrap();
    let (s, tb) = (&d.streams[0], d.streams[0].time_base);
    let one = (f64::from(tb.1) / f64::from(tb.0) / rate_of(s.frame_rate)).round() as i64;
    let specs = [
        StreamSpec {
            params: &s.params,
            time_base: tb,
            frame_rate: None,
        },
        StreamSpec {
            params: &sound,
            time_base: (1, 44_100),
            frame_rate: None,
        },
    ];
    let mut mux = Muxer::open("mp4", &to.to_string_lossy(), &specs, &[], WAIT).unwrap();
    let tone: Vec<f32> = (0..44_100 * secs)
        .map(|i| 0.3 * (i as f32 * 0.0627).sin())
        .collect();
    let mut packets = aac.push(&[&tone]).unwrap();
    packets.extend(aac.finish().unwrap());
    for (data, pts) in packets {
        mux.write(1, &data, pts, 1024, (1, 44_100), true, WAIT)
            .unwrap();
    }
    while let Some(p) = d.read().unwrap() {
        mux.write(0, &p.data, p.pts.unwrap(), one, tb, p.keyframe, WAIT)
            .unwrap();
    }
    mux.finish(WAIT).unwrap();
}

/// A job that panics, that is told to stop, or that takes too long is an error of its own
/// kind to its caller, who isn't held; a finished one gives what it made.
#[test]
fn a_job_apart_ends_when_it_should() {
    assert_eq!(run_apart(LIMIT, &never(), |_| Ok(7)).unwrap(), 7);
    let e = run_apart(LIMIT, &never(), |_| -> io::Result<()> {
        panic!("as a decoder might")
    })
    .unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::Other, "{e}");
    let until_told = |stop: Arc<AtomicBool>| -> io::Result<()> {
        while !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(5));
        }
        Err(io::Error::other("ended"))
    };
    let t = Instant::now();
    let e = run_apart(Duration::from_millis(200), &never(), until_told).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::TimedOut);
    assert_eq!(
        e.to_string(),
        "ffmpeg didn't finish within 0.2 s: stopped",
        "as the program's was"
    );
    let stop = Arc::new(never());
    let later = stop.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        later.store(true, Ordering::Relaxed);
    });
    let e = run_apart(LIMIT, &stop, until_told).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::Interrupted);
    assert!(t.elapsed() < Duration::from_secs(4), "{:?}", t.elapsed());
}

/// The facts and the thumbnail of a video no program made: its size, codec and length; a
/// JPEG 320 wide of its shape, also for a time past its end. A file that isn't media has
/// neither.
#[test]
fn what_a_library_shows_of_a_video() {
    let dir = TempDir::new("media-library-facts");
    let src = dir.join("in.y4m");
    uncompressed(&src, (640, 360), (10, 20), moving, (128, 128));
    let f = facts(&src, LIMIT, &never()).unwrap();
    assert_eq!(
        (&f["width"], &f["height"], &f["codec"]),
        (&json!(640), &json!(360), &json!("rawvideo")),
        "{f}"
    );
    assert_eq!((&f["picture"], &f["alpha"]), (&json!(true), &json!(false)));
    assert_eq!(f["audio_tracks"], 0);
    let d = f["duration"].as_f64().unwrap();
    assert!((d - 2.0).abs() < 0.11, "{d}");
    for at in [0, 1, 90] {
        let jpeg = thumbnail(&src, Duration::from_secs(at), LIMIT, &never())
            .unwrap_or_else(|e| panic!("at {at} s: {e}"));
        let shown = dir.join("t.jpg");
        std::fs::write(&shown, jpeg).unwrap();
        let (w, h, _) = crate::player::still_rgba(&shown).unwrap();
        assert_eq!((w, h), (320, 180), "at {at} s");
    }
    let bad = dir.join("bad.mp4");
    std::fs::write(&bad, b"not a video").unwrap();
    assert!(facts(&bad, LIMIT, &never()).is_err());
    assert!(thumbnail(&bad, Duration::ZERO, LIMIT, &never()).is_err());
}

/// A sound file: its codec and its length, no picture; no thumbnail.
#[test]
fn what_a_library_shows_of_a_sound() {
    let dir = TempDir::new("media-library-sound");
    let src = dir.join("in.wav");
    let (rate, n) = (8000u32, 16_000u32);
    let mut b = b"RIFF".to_vec();
    b.extend_from_slice(&(36 + 2 * n).to_le_bytes());
    b.extend_from_slice(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
    b.extend_from_slice(&rate.to_le_bytes());
    b.extend_from_slice(&(2 * rate).to_le_bytes());
    b.extend_from_slice(b"\x02\0\x10\0data");
    b.extend_from_slice(&(2 * n).to_le_bytes());
    b.resize(b.len() + 2 * n as usize, 0);
    std::fs::write(&src, b).unwrap();
    let f = facts(&src, LIMIT, &never()).unwrap();
    assert_eq!(f["codec"], "pcm_s16le", "{f}");
    assert_eq!((&f["picture"], &f["width"]), (&json!(false), &Value::Null));
    assert_eq!(
        (&f["duration"], &f["audio_tracks"]),
        (&json!(2.0), &json!(1))
    );
    let e = thumbnail(&src, Duration::ZERO, LIMIT, &never()).unwrap_err();
    assert!(e.to_string().contains("no picture"), "{e}");
}

/// A preview copy: H.264 of fewer lines with a keyframe every second, its sound with it, as
/// long as its source; one of a smaller video isn't scaled up; a file that isn't a video
/// is refused, nothing begun.
#[test]
fn a_preview_copy_of_a_video_with_sound() {
    if !an_encoder() {
        return;
    }
    let dir = TempDir::new("media-library-copy");
    let (raw, video, src) = (dir.join("in.y4m"), dir.join("v.mp4"), dir.join("av.mp4"));
    uncompressed(&raw, (640, 360), (10, 30), moving, (110, 150));
    copy(&raw, &video, 540, 800, 128, LIMIT, &never()).unwrap();
    let f = facts(&video, LIMIT, &never()).unwrap();
    assert_eq!((&f["height"], &f["audio_tracks"]), (&json!(360), &json!(0)));
    with_sound(&video, &src, 3);
    let to = dir.join("copy.part");
    copy(&src, &to, 180, 500, 128, LIMIT, &never()).unwrap();
    let f = facts(&to, LIMIT, &never()).unwrap();
    assert_eq!(
        (&f["width"], &f["height"], &f["codec"], &f["audio_tracks"]),
        (&json!(320), &json!(180), &json!("h264"), &json!(1)),
        "{f}"
    );
    let d = f["duration"].as_f64().unwrap();
    assert!((d - 3.0).abs() < 0.2, "{d}");
    // Its index before its pictures, for a player to start at once.
    let bytes = std::fs::read(&to).unwrap();
    let at = |what: &[u8]| bytes.windows(4).position(|w| w == what).unwrap();
    assert!(at(b"moov") < at(b"mdat"));
    // Its sound at its source's rate, and a keyframe in every second.
    let mut demux = Demuxer::open(&to.to_string_lossy()).unwrap();
    let sound = demux.streams.iter().find(|s| !s.video).unwrap();
    assert_eq!((sound.sample_rate, sound.channels), (44_100, 2));
    let v = demux.streams.iter().find(|s| s.video).unwrap();
    let (index, tb) = (v.index, v.time_base);
    let mut keys = Vec::new();
    while let Some(p) = demux.read().unwrap() {
        if p.stream == index && p.keyframe {
            keys.push(p.pts.unwrap() as f64 * f64::from(tb.0) / f64::from(tb.1));
        }
    }
    assert!(keys.len() >= 3, "{keys:?}");
    assert!(keys.windows(2).all(|k| k[1] - k[0] < 1.01), "{keys:?}");
    let (bad, out) = (dir.join("bad.mp4"), dir.join("bad.part"));
    std::fs::write(&bad, b"not a video").unwrap();
    assert!(copy(&bad, &out, 180, 500, 128, LIMIT, &never()).is_err());
    assert!(!out.exists());
}

/// A preview copy has its source's tags and chapters, and a mono sound track shared by its
/// two sides, as loud in all as it was.
#[test]
fn a_preview_copy_says_what_its_source_said() {
    if !an_encoder() {
        return;
    }
    const WAIT: Duration = Duration::from_secs(30);
    let dir = TempDir::new("media-library-about");
    let (raw, video) = (dir.join("in.y4m"), dir.join("v.mp4"));
    uncompressed(&raw, (128, 96), (10, 30), moving, (128, 128));
    copy(&raw, &video, 96, 500, 128, LIMIT, &never()).unwrap();
    let wav = dir.join("in.wav");
    let tone: Vec<f32> = (0..3 * 48_000)
        .map(|i| 0.5 * (i as f32 * 1000.0 * std::f32::consts::TAU / 48_000.0).sin())
        .collect();
    let pcm = idn_common::pcm::Pcm::I16;
    let mut w = idn_common::wav::WavWriter::create(&wav, pcm, 1, 48_000).unwrap();
    w.write(&tone).unwrap();
    w.sync().unwrap();
    drop(w);
    // (The two in one file, with what it says of itself.)
    let src = dir.join("in.mkv");
    let mut v = Demuxer::open(&video.to_string_lossy()).unwrap();
    let mut a = Demuxer::open(&wav.to_string_lossy()).unwrap();
    let (vtb, atb) = (v.streams[0].time_base, a.streams[0].time_base);
    let specs = [&v, &a].map(|d| StreamSpec {
        params: &d.streams[0].params,
        time_base: d.streams[0].time_base,
        frame_rate: None,
    });
    let chapter = |start_ms, end_ms, name: &str| Chapter {
        start_ms,
        end_ms,
        name: name.into(),
    };
    let chapters = [chapter(0, 1500, "Welcome"), chapter(1500, 3000, "Song é")];
    let title = ("title".to_owned(), "Sunday".to_owned());
    let about = About {
        tags: std::slice::from_ref(&title),
        chapters: &chapters,
        ..Default::default()
    };
    let to = src.to_string_lossy().into_owned();
    let mut mux = Muxer::open_described("matroska", &to, &specs, &[], WAIT, &about).unwrap();
    while let Some(p) = a.read().unwrap() {
        let n = (p.data.len() / 2) as i64;
        mux.write(1, &p.data, p.pts.unwrap(), n, atb, true, WAIT)
            .unwrap();
    }
    let one = i64::from(vtb.1) / i64::from(vtb.0) / 10;
    while let Some(p) = v.read().unwrap() {
        mux.write(0, &p.data, p.pts.unwrap(), one, vtb, p.keyframe, WAIT)
            .unwrap();
    }
    mux.finish(WAIT).unwrap();

    let made = dir.join("copy.mp4");
    copy(&src, &made, 96, 500, 192, LIMIT, &never()).unwrap();
    let d = Demuxer::open(&made.to_string_lossy()).unwrap();
    assert!(d.tags().contains(&title), "{:?}", d.tags());
    let said = d.chapters();
    let names: Vec<&str> = said.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["Welcome", "Song é"]);
    assert!((said[1].start_ms - 1500).abs() < 5, "{said:?}");
    let cfg = AudioReaderConfig {
        sample_rate: 48_000,
        channels: 2,
        ..Default::default()
    };
    let mut r = AudioReader::open(&made, cfg).unwrap();
    let mut second = vec![0f32; 2 * 48_000];
    r.read(48_000, &mut second).unwrap();
    for side in 0..2 {
        let one = second.iter().skip(side).step_by(2);
        let peak = one.fold(0f32, |m, x| m.max(x.abs()));
        assert!((peak - 0.354).abs() < 0.03, "side {side}: {peak}");
    }
}

/// A copy stopped while it is made ends at once: what was made of it no longer grows, and
/// has no index.
#[test]
fn a_stopped_copy_ends_at_once() {
    if !an_encoder() {
        return;
    }
    let dir = TempDir::new("media-library-stop");
    let (src, to) = (dir.join("in.y4m"), dir.join("copy.part"));
    // (Long enough that it isn't done by the time it is stopped.)
    uncompressed(&src, (128, 96), (30, 3000), moving, (128, 128));
    let stop = Arc::new(never());
    let (begun, told) = (to.clone(), stop.clone());
    let stopping = std::thread::spawn(move || {
        assert!(wait_until(Duration::from_secs(60), || begun.exists()));
        told.store(true, Ordering::Relaxed);
        Instant::now()
    });
    let e = copy(&src, &to, 540, 500, 128, LIMIT, &stop).unwrap_err();
    let after = stopping.join().unwrap().elapsed();
    assert_eq!(e.kind(), io::ErrorKind::Interrupted, "{e}");
    assert!(after < Duration::from_secs(4), "{after:?}");
    let made = std::fs::read(&to).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(std::fs::metadata(&to).unwrap().len(), made.len() as u64);
    assert!(!made.windows(4).any(|w| w == b"moov"));
}

/// The thumbnail of a BT.709 video has the video's colours, as a viewer (BT.601 for every
/// JPEG) shows it.
#[test]
fn a_thumbnail_keeps_an_hd_videos_colours() {
    let dir = TempDir::new("media-library-colour");
    let (raw, src) = (dir.join("in.y4m"), dir.join("in.mp4"));
    // (204, 34, 34) in BT.709, limited range.
    uncompressed(&raw, (640, 360), (10, 10), |_, _, _| 76, (111, 203));
    let cfg = ConvertConfig {
        gpu: false,
        ..Default::default()
    };
    // (It says its pictures are BT.709's.)
    let made = convert(&raw, &src, &cfg, &crate::Ffmpeg::probe(), |_| {}, &never());
    if let Err(e) = made {
        skip("ffmpeg", format!("no H.264 encoder here: {e}"));
        return;
    }
    let shown = dir.join("t.jpg");
    std::fs::write(
        &shown,
        thumbnail(&src, Duration::ZERO, LIMIT, &never()).unwrap(),
    )
    .unwrap();
    let (w, h, rgba) = crate::player::still_rgba(&shown).unwrap();
    let px = &rgba[(h / 2 * w + w / 2) * 4..][..3];
    assert!(
        px.iter()
            .zip([204u8, 34, 34])
            .all(|(a, b)| a.abs_diff(b) <= 6),
        "{px:?}"
    );
}

/// A picture lying on its side is turned upright, then 320 wide.
#[test]
fn a_thumbnail_is_upright() {
    let plane = |width: usize, height: usize, v: fn(usize) -> u8| idn_open_protocol::shq::Plane {
        width,
        height,
        data: (0..width * height).map(|i| v(i % width)).collect(),
    };
    // Bright on the left, dark on the right: turned counter-clockwise, dark on top.
    let planes = [
        plane(64, 32, |x| if x < 32 { 200 } else { 40 }),
        plane(32, 16, |_| 128),
        plane(32, 16, |_| 128),
    ];
    let f = Frame::view(&planes, ff::AVPixelFormat::AV_PIX_FMT_YUV420P).unwrap();
    let dir = TempDir::new("media-library-upright");
    let shown = dir.join("t.jpg");
    std::fs::write(&shown, jpeg_of(f.as_ref(), 90).unwrap()).unwrap();
    let (w, h, rgba) = crate::player::still_rgba(&shown).unwrap();
    assert_eq!((w, h), (320, 640));
    let red = |y: usize| rgba[(y * w + w / 2) * 4];
    assert!(red(100) < 60 && red(540) > 180, "{} {}", red(100), red(540));
}

/// A file that names an address inside (a playlist) makes no connection.
#[test]
fn nothing_but_files_is_opened() {
    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    server.set_nonblocking(true).unwrap();
    let at = server.local_addr().unwrap();
    let dir = TempDir::new("media-library-playlist");
    let list = dir.join("in.m3u8");
    let text =
        format!("#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\nhttp://{at}/a.ts\n#EXT-X-ENDLIST\n");
    std::fs::write(&list, text).unwrap();
    let _ = facts(&list, LIMIT, &never());
    let _ = thumbnail(&list, Duration::ZERO, LIMIT, &never());
    let e = server.accept().expect_err("a connection was made");
    assert_eq!(e.kind(), io::ErrorKind::WouldBlock);
}
