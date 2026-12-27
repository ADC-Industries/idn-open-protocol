use super::*;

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
    // No picture: sound alone. Nothing found by the probe: it can't be made.
    assert_eq!(
        need(&json!({"size": 40_000_000, "modified": 1000, "duration": 60.0})),
        CopyNeed::None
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

/// Tools that make nothing but say what they were asked, or fail as their file's name says.
const STAND_INS: MediaTools = MediaTools {
    facts: |path, limit, _| {
        assert_eq!(limit, PROBE_LIMIT);
        fails_as_named(path)?;
        Ok(json!({"height": 360}))
    },
    thumbnail: |path, at, limit, _| {
        assert_eq!(limit, PROBE_LIMIT);
        fails_as_named(path)?;
        Ok(format!("jpeg at {} ms", at.as_millis()).into_bytes())
    },
    can_copy: || Ok(()),
    copy: |from, to, height, kbps, sound_kbps, limit, _| {
        std::fs::write(to, b"part of it")?;
        fails_as_named(from)?;
        let s = limit.as_secs();
        std::fs::write(to, format!("{height} {kbps} {sound_kbps} {s}"))
    },
    listen: |_, _, _| Ok(Box::new(|_: &mut [f32]| Ok(0))),
};

fn fails_as_named(path: &Path) -> io::Result<()> {
    let (kind, said) = match path.file_stem().and_then(|n| n.to_str()) {
        Some("slow") => (io::ErrorKind::TimedOut, "ffmpeg didn't finish"),
        Some("stopped") => (io::ErrorKind::Interrupted, "ffmpeg: stopped"),
        Some("nowhere") => return Err(idn_common::code::Code::NoMediaWorker.io("no worker")),
        Some("bad") => (io::ErrorKind::Other, "opening it: Invalid data"),
        _ => return Ok(()),
    };
    Err(io::Error::new(kind, said))
}

/// What a copy is asked to be, and its failures: a file nothing can be made of isn't tried
/// again until it changes; one out of time, stopped or gone is.
#[test]
fn a_copy_is_made_as_planned() {
    let dir = idn_common::testing::TempDir::new("lib-copy-tools");
    let plan = CopyPlan {
        height: 360,
        kbps: 500,
        limit: Duration::from_secs(120),
    };
    let stop = AtomicBool::new(false);
    let to = dir.join("out.part");
    let copy = |name: &str| copy_with(&STAND_INS, &dir.join(name), &to, &plan, &stop);
    for name in [
        "good.mp4",
        "bad.mp4",
        "slow.mp4",
        "stopped.mp4",
        "nowhere.mp4",
    ] {
        std::fs::write(dir.join(name), b"x").unwrap();
    }
    copy("good.mp4").unwrap();
    assert_eq!(std::fs::read(&to).unwrap(), b"360 500 128 120");
    let failed = |error: &str, again: bool| -> Result<(), CopyFailed> {
        Err(CopyFailed {
            error: error.into(),
            again,
        })
    };
    assert_eq!(
        copy("bad.mp4"),
        failed("ffmpeg: opening it: Invalid data", false)
    );
    assert_eq!(copy("slow.mp4"), failed("ffmpeg didn't finish", true));
    assert_eq!(copy("stopped.mp4"), failed("ffmpeg: stopped", true));
    assert_eq!(copy("nowhere.mp4"), failed("no worker", true));
    std::fs::remove_file(dir.join("bad.mp4")).unwrap();
    assert!(copy("bad.mp4").is_err_and(|e| e.again), "its file is away");
    let without = MediaTools {
        can_copy: || Err("no H.264 encoder".into()),
        ..STAND_INS
    };
    assert_eq!(
        copy_with(&without, &dir.join("good.mp4"), &to, &plan, &stop),
        failed("no H.264 encoder", true)
    );
}

/// A thumbnail's place in a video, its folder made for it; none written of a file it can't
/// be made of; later for one out of time or away. A probe out of time says so.
#[test]
fn a_thumbnail_is_made_from_a_tenth_of_the_way_in() {
    let dir = idn_common::testing::TempDir::new("lib-thumb-tools");
    let to = dir.join("thumbs/t.jpg");
    let stop = AtomicBool::new(false);
    let make = |name: &str, kind: &str, duration: Option<f64>| {
        thumbnail_with(&STAND_INS, &dir.join(name), kind, duration, &to, &stop)
    };
    for name in ["a.mp4", "bad.mp4", "slow.mp4", "nowhere.mp4"] {
        std::fs::write(dir.join(name), b"x").unwrap();
    }
    for (kind, duration, at) in [
        ("video", Some(30.0), "jpeg at 3000 ms"),
        ("video", Some(7200.0), "jpeg at 60000 ms"),
        ("video", None, "jpeg at 1000 ms"),
        ("picture", Some(30.0), "jpeg at 0 ms"),
        ("sound", Some(30.0), "jpeg at 0 ms"),
    ] {
        assert_eq!(make("a.mp4", kind, duration), Thumb::Made);
        assert_eq!(std::fs::read_to_string(&to).unwrap(), at);
    }
    std::fs::remove_file(&to).unwrap();
    assert_eq!(make("bad.mp4", "video", None), Thumb::Refused);
    assert_eq!(make("slow.mp4", "video", None), Thumb::Later);
    assert_eq!(make("nowhere.mp4", "video", None), Thumb::Later);
    std::fs::remove_file(dir.join("bad.mp4")).unwrap();
    assert_eq!(make("bad.mp4", "video", None), Thumb::Later);
    assert!(!to.exists());

    let probe = |name: &str| probe_with(&STAND_INS, &dir.join(name));
    assert_eq!(probe("a.mp4").unwrap()["height"], 360);
    assert!(probe("slow.mp4").is_none() && probe_timed_out());
    assert!(probe("bad.mp4").is_none() && !probe_timed_out());
    assert!(probe("nowhere.mp4").is_none() && probe_timed_out());
}

/// An item looked at without a media worker says so where its thumbnail or copy is asked
/// for; any other has none, and no more is said.
#[test]
fn an_item_not_looked_at_says_why() {
    let dir = idn_common::testing::TempDir::new("lib-thumb-why");
    let meta = dir.join(crate::META_DIR);
    std::fs::create_dir_all(&meta).unwrap();
    let why = "no media worker: this program was given none";
    let items = json!({"items": {"a": {"unprobed": why}, "b": {"unprobed": null}}});
    std::fs::write(meta.join(crate::META_FILE), items.to_string()).unwrap();
    let said = no_thumbnail(&dir, "a");
    assert_eq!(said, format!("no thumbnail: {why}"));
    let code = idn_common::code::Refusal::from(said).code;
    assert_eq!(code, idn_common::code::Code::NoMediaWorker);
    for id in ["b", "c"] {
        assert_eq!(no_thumbnail(&dir, id), "no thumbnail");
    }
    let set = Previews::default();
    let m = json!({"size": 5, "modified": 1, "unprobed": why});
    let need = copy_need(&m, (5, 1), &set, true, 5000);
    assert_eq!(need, CopyNeed::Cannot(why.into()));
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
