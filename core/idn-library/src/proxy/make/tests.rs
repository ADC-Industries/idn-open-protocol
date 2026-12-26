use super::*;
use idn_common::cmd::RunWithin as _;
use std::process::Stdio;

/// What a video needs for its preview copy: one when higher than a copy; none when
/// small already; nothing while its facts are for another file, its height or length
/// is unknown, or copies are off; made again for other settings, a copy gone, or one
/// left `making`; a failure kept until the file changes, or until its wait is over.
#[test]
fn what_a_video_needs_for_its_preview_copy() {
    let set = Previews::default();
    let file = (40_000_000, 1000);
    let facts = |proxy: Value| {
        json!({"size": 40_000_000, "modified": 1000, "height": 1080, "duration": 60.0,
                   "proxy": proxy})
    };
    let need = |m: &Value| copy_need(m, file, &set, true, 5000);
    assert_eq!(need(&facts(Value::Null)), CopyNeed::Make);
    assert_eq!(
        copy_need(&facts(Value::Null), (1, 1000), &set, true, 5000),
        CopyNeed::Nothing
    );
    let off = Previews { on: false, ..set };
    assert_eq!(
        copy_need(&facts(Value::Null), file, &off, true, 5000),
        CopyNeed::Nothing
    );
    // No picture: sound alone. Not looked at without FFmpeg's programs, or nothing
    // found by the probe: it can't be made.
    assert_eq!(
        need(&json!({"size": 40_000_000, "modified": 1000, "duration": 60.0})),
        CopyNeed::None
    );
    assert_eq!(
        need(&json!({"size": 40_000_000, "modified": 1000, "unprobed": "no ffmpeg"})),
        CopyNeed::Cannot("no ffmpeg".into())
    );
    assert!(matches!(
        need(&json!({"size": 40_000_000, "modified": 1000})),
        CopyNeed::Cannot(w) if w.contains("can't read")
    ));
    // 480 lines at 2 Mbit/s: its own preview.
    let small = json!({"size": 15_000_000, "modified": 1000, "height": 480, "duration": 60.0});
    assert_eq!(
        copy_need(&small, (15_000_000, 1000), &set, true, 5000),
        CopyNeed::None
    );
    let made = json!([540, 1500]);
    let ready = facts(json!({"state": "ready", "size": 1, "height": 540, "made_for": made}));
    assert_eq!(need(&ready), CopyNeed::Nothing);
    assert_eq!(copy_need(&ready, file, &set, false, 5000), CopyNeed::Make);
    let higher = Previews { height: 720, ..set };
    assert_eq!(copy_need(&ready, file, &higher, true, 5000), CopyNeed::Make);
    assert_eq!(
        need(&facts(json!({"state": "none", "made_for": made}))),
        CopyNeed::Nothing
    );
    assert_eq!(
        need(&facts(
            json!({"state": "failed", "error": "x", "retry_at": null, "made_for": made})
        )),
        CopyNeed::Nothing
    );
    assert_eq!(
        need(&facts(
            json!({"state": "failed", "retry_at": 6000, "made_for": made})
        )),
        CopyNeed::Nothing
    );
    assert_eq!(
        need(&facts(
            json!({"state": "failed", "retry_at": 4000, "made_for": made})
        )),
        CopyNeed::Make
    );
    assert_eq!(
        need(&facts(json!({"state": "making", "made_for": made}))),
        CopyNeed::Make
    );
    // The waits: an hour, doubling, at most a day; the time limit grows with the
    // video's length.
    let hours: Vec<u64> = (1..=7)
        .map(|t| copy_retry_wait(t).as_secs() / 3600)
        .collect();
    assert_eq!(hours, [1, 2, 4, 8, 16, 24, 24]);
    assert_eq!(copy_limit(0.0), Duration::from_secs(300));
    assert_eq!(copy_limit(600.0), Duration::from_secs(2100));
}

/// Facts kept in memory, as a [`CopyStore`] keeps them.
struct Kept(Mutex<BTreeMap<String, Value>>);

impl CopyStore for Kept {
    fn facts(&self, id: &str) -> Value {
        self.0.lock_ok().get(id).cloned().unwrap_or(Value::Null)
    }

    fn set_proxy(&self, id: &str, file: (u64, u64), v: Value, place: Option<Place<'_>>) -> bool {
        let mut k = self.0.lock_ok();
        match k.get_mut(id) {
            Some(m)
                if m["size"].as_u64() == Some(file.0) && m["modified"].as_u64() == Some(file.1) =>
            {
                m["proxy"] = placed(v, place);
                true
            }
            _ => false,
        }
    }
}

/// A copy said ready whose file was removed, or cut short, is no longer told ready and
/// is made again; one there, and copies in other states, are left as they are.
#[test]
fn a_ready_copy_not_there_is_made_again() {
    let dir = idn_common::testing::TempDir::new("lib-copy-gone");
    let ready = |size: Option<u64>| {
        json!({"size": 40_000_000, "modified": 1000, "height": 1080, "duration": 60.0,
                   "proxy": {"state": "ready", "size": size, "height": 540,
                             "made_for": [540, 1500]}})
    };
    let (here, gone, short, nosize) = ("a", "b", "c", "d");
    for (id, bytes) in [(here, 4), (short, 2), (nosize, 9)] {
        let at = super::super::proxy_file(&dir, id);
        std::fs::create_dir_all(at.parent().unwrap()).unwrap();
        std::fs::write(at, vec![0u8; bytes]).unwrap();
    }
    let failed = json!({"state": "failed", "error": "x", "retry_at": null});
    assert!(!ready_but_gone(&dir, here, &ready(Some(4))["proxy"]));
    assert!(ready_but_gone(&dir, gone, &ready(Some(4))["proxy"]));
    assert!(ready_but_gone(&dir, short, &ready(Some(4))["proxy"]));
    assert!(!ready_but_gone(&dir, nosize, &ready(None)["proxy"]));
    assert!(!ready_but_gone(&dir, gone, &failed));
    assert!(!ready_but_gone(&dir, gone, &Value::Null));
    let mut known: BTreeMap<String, Value> = [
        (here, ready(Some(4))),
        (gone, ready(Some(4))),
        (short, ready(Some(4))),
        (nosize, ready(None)),
    ]
    .into_iter()
    .map(|(id, m)| (id.to_owned(), m))
    .collect();
    let store = Kept(Mutex::new(known.clone()));
    let c = Copies::new(&dir, Arc::new(AtomicBool::new(false)));
    assert_eq!(c.forget_gone(&store, &mut known), 2);
    for id in [gone, short] {
        assert!(known[id]["proxy"].is_null(), "{id}");
        assert!(store.facts(id)["proxy"].is_null(), "{id}");
    }
    for id in [here, nosize] {
        assert_eq!(known[id]["proxy"]["state"], "ready", "{id}");
        assert_eq!(store.facts(id)["proxy"]["state"], "ready", "{id}");
    }
    // Not told ready now: to be made again.
    let set = Previews::default();
    assert_eq!(
        copy_need(&known[gone], (40_000_000, 1000), &set, true, 5000),
        CopyNeed::Make
    );
    assert_eq!(c.forget_gone(&store, &mut known), 0);
}

/// The H.264 encoder picked from ffmpeg's list: libx264 first, else libopenh264.
#[test]
fn the_h264_encoder_picked() {
    let x264 = " V....D libx264              libx264 H.264\n V....D libx264rgb  x";
    let open = " V....D libopenh264          OpenH264 H.264\n V....D h264_vaapi  x";
    assert_eq!(pick_h264(x264), Some("libx264"));
    assert_eq!(pick_h264(open), Some("libopenh264"));
    assert_eq!(pick_h264(&format!("{open}\n{x264}")), Some("libx264"));
    assert_eq!(pick_h264(" V....D h264_nvenc  NVIDIA"), None);
}

/// A copy that failed for want of ffmpeg says so in the catalog with its code; one
/// ffmpeg refused has no code.
#[test]
fn a_missing_program_has_its_code_in_the_catalog() {
    let of = |e: String| {
        let kept = json!({"state": "failed", "error": e, "tries": 1, "retry_at": null});
        crate::proxy::Proxy::from_json(&kept).unwrap().to_json()
    };
    let v = of(Program::Ffmpeg.missing().to_string());
    assert_eq!(v["code"], idn_common::ffmpeg::NOT_FOUND, "{v}");
    let v = of("ffmpeg: Invalid data found when processing input".into());
    assert!(v.get("code").is_none(), "{v}");
}

/// A program that runs too long, or is told to stop, is stopped at once; its errors'
/// text is kept when it ends by itself.
#[cfg(unix)]
#[test]
fn a_copy_is_stopped_when_told() {
    let stop = AtomicBool::new(false);
    let mut c = Command::new("sh");
    c.args(["-c", "echo said; echo why >&2; exit 3"]);
    let r = run_until(&mut c, Duration::from_secs(10), &stop).unwrap();
    assert_eq!(
        (r.status.code(), r.out.as_slice(), r.err.trim()),
        (Some(3), &b"said\n"[..], "why")
    );
    let t0 = Instant::now();
    let e = run_until(
        Command::new("sleep").arg("30"),
        Duration::from_millis(200),
        &stop,
    )
    .unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::TimedOut);
    stop.store(true, Ordering::Relaxed);
    let e = run_until(
        Command::new("sleep").arg("30"),
        Duration::from_secs(60),
        &stop,
    )
    .unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::Interrupted);
    assert!(t0.elapsed() < Duration::from_secs(5));
}

/// FFmpeg's programs open nothing but files, whatever a media file names inside, and take no
/// block of memory without a limit; all three commands begin so. What one says beyond the
/// limit is an error, not a buffer that grows with it.
#[cfg(unix)]
#[test]
fn a_hostile_file_is_read_within_limits() {
    let c = reading(PathBuf::from("ffmpeg"));
    let args: Vec<_> = c.get_args().map(|a| a.to_str().unwrap()).collect();
    assert_eq!(
        args,
        ["-protocol_whitelist", "file", "-max_alloc", BLOCK_MOST]
    );
    let made = include_str!("../make.rs");
    assert_eq!(made.matches("let mut c = reading(").count(), 3);
    assert_eq!(made.matches("\"-i\"").count(), 2, "every input after it");
    let mut c = Command::new("sh");
    c.args(["-c", "while :; do echo more of the same text || exit; done"]);
    let e = run_until(&mut c, Duration::from_secs(60), &AtomicBool::new(false)).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::FileTooLarge);
}

/// With ffmpeg here (and its H.264 encoder): a real copy of a short test video, 360
/// lines from 720, H.264 with its sound; a file that isn't a video refused with
/// ffmpeg's reason, not to be tried again.
#[test]
fn a_real_copy_with_ffmpeg() {
    let Ok(ff) = Program::Ffmpeg.find() else {
        idn_common::testing::skip("ffmpeg", "no ffmpeg here");
        return;
    };
    let dir = idn_common::testing::TempDir::new("lib-copy-real");
    let src = dir.join("in.mp4");
    let made = Command::new(ff)
        .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
        .arg("testsrc2=size=1280x720:rate=25:duration=3")
        .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=3"])
        .args([
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-c:a",
            "aac",
            "-shortest",
        ])
        .arg(&src)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status_within(Duration::from_secs(60))
        .is_ok_and(|s| s.success());
    if !made {
        // (Copies can't be made here either.)
        idn_common::testing::skip("ffmpeg", "no H.264 encoder in this ffmpeg");
        return;
    }
    let plan = CopyPlan {
        height: 360,
        kbps: 500,
        limit: Duration::from_secs(120),
    };
    let stop = AtomicBool::new(false);
    let to = dir.join("out.mp4");
    make_copy(&src, &to, &plan, &stop).unwrap();
    match probe(&to) {
        Some(p) => assert_eq!(
            (
                p["width"].as_u64(),
                p["height"].as_u64(),
                p["codec"].as_str(),
                p["audio_tracks"].as_u64()
            ),
            (Some(640), Some(360), Some("h264"), Some(1)),
            "{p}"
        ),
        None => assert!(std::fs::metadata(&to).unwrap().len() > 1000),
    }
    std::fs::write(dir.join("bad.mp4"), b"not a video").unwrap();
    let e = make_copy(&dir.join("bad.mp4"), &dir.join("bad-out.mp4"), &plan, &stop).unwrap_err();
    assert!(!e.again && e.error.starts_with("ffmpeg"), "{e:?}");
    // Its thumbnail: a JPEG 320 wide, in a folder made for it; none of a file that
    // isn't media.
    let thumb = dir.join("thumbs/t.jpg");
    assert!(thumbnail(&src, "video", Some(3.0), &thumb, &stop));
    let jpeg = std::fs::read(&thumb).unwrap();
    assert_eq!(&jpeg[..2], &[0xFF, 0xD8]);
    assert!(!thumbnail(
        &dir.join("bad.mp4"),
        "video",
        None,
        &dir.join("thumbs/bad.jpg"),
        &stop
    ));
}

/// With ffmpeg here: the thumbnail of a BT.709 video has the video's colours, as a viewer
/// (BT.601 for every JPEG) shows it.
#[test]
fn a_thumbnail_keeps_an_hd_videos_colours() {
    let Ok(ff) = Program::Ffmpeg.find() else {
        idn_common::testing::skip("ffmpeg", "no ffmpeg here");
        return;
    };
    let dir = idn_common::testing::TempDir::new("lib-thumb-colour");
    let run = |c: &mut Command| {
        c.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status_within(Duration::from_secs(60))
            .is_ok_and(|s| s.success())
    };
    let src = dir.join("in.mp4");
    let made = run(Command::new(&ff)
        .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
        .arg("color=c=0xCC2222:s=1280x720:r=25:d=2")
        .args(["-vf", "scale=out_color_matrix=bt709,format=yuv420p"])
        .args(["-colorspace", "bt709", "-color_range", "tv"])
        .args(["-c:v", "libx264", "-preset", "ultrafast"])
        .arg(&src));
    if !made {
        idn_common::testing::skip("ffmpeg", "no H.264 encoder in this ffmpeg");
        return;
    }
    let thumb = dir.join("t.jpg");
    let stop = AtomicBool::new(false);
    assert!(thumbnail(&src, "video", Some(2.0), &thumb, &stop));
    let raw = dir.join("t.rgb");
    assert!(run(Command::new(&ff)
        .args(["-v", "error", "-y", "-i"])
        .arg(&thumb)
        .args(["-f", "rawvideo", "-pix_fmt", "rgb24"])
        .arg(&raw)));
    let rgb = std::fs::read(&raw).unwrap();
    let mid = (90 * 320 + 160) * 3;
    let px = &rgb[mid..mid + 3];
    assert!(
        px.iter()
            .zip([204u8, 34, 34])
            .all(|(a, b)| a.abs_diff(b) <= 5),
        "{px:?}"
    );
}

/// A probe that keeps running out of time waits for the next look, then longer each
/// time up to 10 minutes; its file changed, from the first wait again; probed, none.
#[test]
fn probe_waits_grow() {
    let mut b = probe_backoff();
    let secs: Vec<u64> = (0..7).map(|_| b.next().as_secs()).collect();
    assert_eq!(secs, [20, 40, 80, 160, 320, 600, 600]);
    let mut w = ProbeWaits::default();
    let file = (100, 5);
    assert!(!w.waiting("a", file));
    w.timed_out("a", file);
    assert!(w.waiting("a", file));
    assert!(!w.waiting("a", (101, 6)), "another file: not waiting");
    assert!(!w.waiting("b", file));
    let next = |w: &ProbeWaits| w.0["a"].next.duration_since(Instant::now()).as_secs();
    assert!((15..=20).contains(&next(&w)));
    w.timed_out("a", file);
    assert!((35..=40).contains(&next(&w)));
    w.timed_out("a", (101, 6));
    assert!((15..=20).contains(&next(&w)), "a changed file starts again");
    w.retain(|id| id != "a");
    assert!(!w.waiting("a", (101, 6)));
    w.timed_out("b", file);
    w.probed("b");
    assert!(!w.waiting("b", file));
}

/// Thumbnails for videos and pictures; a sound file's only from its cover; none for
/// other kinds.
#[test]
fn what_gets_a_thumbnail() {
    let none = Value::Null;
    assert!(wants_thumb("video", &none));
    assert!(wants_thumb("picture", &json!({"width": 10})));
    assert!(!wants_thumb("sound", &none));
    assert!(!wants_thumb("sound", &json!({"picture": false})));
    assert!(wants_thumb("sound", &json!({"picture": true})));
    assert!(!wants_thumb("font", &none));
    assert!(!wants_thumb("recording", &none));
}

/// An item without a thumbnail: the programs missing are named, each, with their code, only
/// when it was looked at without them; never for one that has none of its own.
#[test]
fn no_thumbnail_names_the_programs_missing() {
    use idn_common::ffmpeg::{NOT_FOUND, code_of};
    let d = idn_common::testing::TempDir::new("lib-no-thumb");
    std::fs::create_dir_all(d.join(crate::META_DIR)).unwrap();
    let facts = json!({"items": {
        "aa": {"unprobed": "ffprobe not found"},
        "bb": {"unprobed": null, "thumb": false},
    }});
    let at = d.join(crate::META_DIR).join(crate::META_FILE);
    std::fs::write(at, facts.to_string()).unwrap();
    let both = [Program::Ffmpeg.missing(), Program::Ffprobe.missing()];
    let said = no_thumbnail(&d, "aa", &both);
    assert!(said.starts_with("no thumbnail: ffmpeg not found"), "{said}");
    assert!(said.contains("; ffprobe not found"), "{said}");
    assert_eq!(code_of(&said), Some(NOT_FOUND));
    // Looked at with them, unknown, or the programs there again.
    assert_eq!(no_thumbnail(&d, "bb", &both), NO_THUMB);
    assert_eq!(no_thumbnail(&d, "cc", &both), NO_THUMB);
    assert_eq!(no_thumbnail(&d, "aa", &[]), NO_THUMB);
}

/// The program the next test runs as (`IDN_LIB_ORPHAN_CHILD` set, the PID file in it):
/// a long `sleep` started as the library starts its programs, its PID written.
#[cfg(target_os = "linux")]
#[test]
fn orphan_child_runner() {
    let Some(at) = std::env::var_os("IDN_LIB_ORPHAN_CHILD") else {
        return;
    };
    let at = PathBuf::from(at);
    let mut c = Command::new("sh");
    c.arg("-c")
        .arg(format!("echo $$ > '{}'; exec sleep 60", at.display()));
    let _ = run_until(&mut c, Duration::from_secs(60), &NEVER);
}

/// A program the library started ends with the library's program, killed: not left
/// running as an orphan (a copy under way finished and left its part file).
#[cfg(target_os = "linux")]
#[test]
fn a_child_ends_when_its_program_is_killed() {
    let dir = idn_common::testing::TempDir::new("lib-orphan");
    let at = dir.join("pid");
    let mut runner = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "proxy::make::tests::orphan_child_runner",
            "--nocapture",
            "--test-threads",
            "1",
        ])
        .env("IDN_LIB_ORPHAN_CHILD", &at)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let pid = |at: &Path| {
        std::fs::read_to_string(at)
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
    };
    assert!(
        idn_common::testing::wait_until(Duration::from_secs(20), || pid(&at).is_some()),
        "the runner never started its program"
    );
    let child = pid(&at).unwrap();
    // (Gone, or a zombie not yet taken by whoever adopted it.)
    let alive = |p: u32| {
        std::fs::read_to_string(format!("/proc/{p}/stat")).is_ok_and(|s| {
            s.rsplit_once(')')
                .is_some_and(|(_, r)| !r.trim_start().starts_with('Z'))
        })
    };
    assert!(alive(child));
    runner.kill().unwrap();
    let _ = runner.wait();
    assert!(
        idn_common::testing::wait_until(Duration::from_secs(5), || !alive(child)),
        "its program outlived it"
    );
}
