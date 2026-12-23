use super::*;

impl Worker {
    /// A worker with no process: the test holds the other ends of its pipes (what it
    /// is sent; what it answers).
    fn fake() -> (
        Worker,
        mpsc::Receiver<Vec<u8>>,
        mpsc::Sender<io::Result<Frame>>,
    ) {
        let (tx, sent) = mpsc::channel();
        let (answers, rx) = mpsc::channel();
        let w = Worker {
            child: None,
            tx: Some(tx),
            rx: Mutex::new(rx),
            ended_at: Arc::new(OnceLock::new()),
            next_id: 1,
            heard: 0,
            program: PathBuf::from("fake"),
        };
        (w, sent, answers)
    }
}

fn header_of(frame: &[u8]) -> Value {
    read_frame(&mut io::Cursor::new(frame), MAX_FRAME)
        .unwrap()
        .unwrap()
        .0
}

#[test]
fn frames_round_trip() {
    let audio = vec![0.0f32, 1.5, -0.25, f32::MIN_POSITIVE];
    let p = PassParams {
        threads: 3,
        lang: "es".into(),
        prompt: "Pastor Okafor\nEphesians".into(),
        max_tokens: Some(32),
        temperature_inc: Some(0.0),
        timestamps: true,
    };
    let mut bytes = encode(&pass_header(&p), &audio_bytes(&audio));
    bytes.extend(encode(&json!({"op": "abort", "id": 7}), &[]));
    let mut r = io::Cursor::new(bytes);
    let (h, payload) = read_frame(&mut r, MAX_FRAME).unwrap().unwrap();
    assert_eq!(h["op"], "pass");
    assert_eq!(pass_params_of(&h), p);
    assert_eq!(audio_from(&payload).unwrap(), audio);
    let (h, payload) = read_frame(&mut r, MAX_FRAME).unwrap().unwrap();
    assert_eq!((h["op"].as_str(), payload.len()), (Some("abort"), 0));
    assert!(read_frame(&mut r, MAX_FRAME).unwrap().is_none(), "the end");
    // Measuring's settings only when given.
    let plain = PassParams {
        lang: "en".into(),
        ..Default::default()
    };
    let h = pass_header(&plain);
    assert!(h.get("max_tokens").is_none() && h.get("temperature_inc").is_none());
    assert!(h.get("timestamps").is_none());
    assert_eq!(pass_params_of(&h), plain);
    // Segments, a NaN kept as NaN.
    let s = Segment {
        text: " Hello.".into(),
        no_speech: f32::NAN,
        probs: vec![0.5, 0.25],
        start_ms: 1200,
        end_ms: 2400,
        lang: "es".into(),
    };
    let back = segment_of(&segment_json(&s)).unwrap();
    assert!(back.no_speech.is_nan());
    assert_eq!(
        (back.start_ms, back.end_ms, back.lang.as_str()),
        (1200, 2400, "es")
    );
    assert_eq!((back.text, back.probs), (s.text, s.probs));
    // A caption's segment: no times, no language, and none on the wire.
    let plain_segment = Segment {
        text: " Hi.".into(),
        ..Default::default()
    };
    let j = segment_json(&plain_segment);
    assert!(j.get("t0").is_none() && j.get("lang").is_none());
    assert_eq!(segment_of(&j).unwrap(), plain_segment);
    // A GPU, and none.
    let g = Gpu {
        index: 1,
        name: "Radeon 680M".into(),
        discrete: false,
        memory_mb: 512,
    };
    assert_eq!(gpu_of(&gpu_json(Some(&g))), Some(g));
    assert_eq!(gpu_of(&gpu_json(None)), None);
    // The hello: ours, another protocol's (1: before the GPU choice), and anything
    // else.
    assert!(check_hello(&hello()).is_ok());
    let mut other = hello();
    other["protocol"] = json!(1);
    assert!(check_hello(&other).is_err());
    assert!(check_hello(&json!({"op": "pass"})).is_err());
}

/// The GPU choice crosses to the worker as it was given, in `load` and `devices`;
/// missing or not understood is `auto`.
#[test]
fn the_gpu_choice_round_trips() {
    for d in [
        GpuDevice::Auto,
        GpuDevice::Integrated,
        GpuDevice::Index(0),
        GpuDevice::Index(3),
        GpuDevice::Name("RTX 3060".into()),
        // (A name that looks like another form stays a name.)
        GpuDevice::Name("auto".into()),
        GpuDevice::Name("12".into()),
    ] {
        assert_eq!(gpu_device_of(&gpu_device_json(&d)), d, "{d:?}");
        let h = header_of(&encode(&load_header("/m/ggml-base.en.bin", true, &d), &[]));
        assert_eq!(
            (h["op"].as_str(), h["gpu"].as_bool()),
            (Some("load"), Some(true))
        );
        assert_eq!(gpu_device_of(&h["gpu_device"]), d, "{h}");
    }
    assert_eq!(gpu_device_json(&GpuDevice::Auto), json!("auto"));
    assert_eq!(gpu_device_json(&GpuDevice::Integrated), json!("integrated"));
    assert_eq!(gpu_device_json(&GpuDevice::Index(2)), json!(2));
    assert_eq!(
        gpu_device_json(&GpuDevice::Name("Arc".into())),
        json!({"name": "Arc"})
    );
    for v in [
        Value::Null,
        json!("discrete"),
        json!(-1),
        json!(1.5),
        json!({"name": " "}),
        json!([0]),
    ] {
        assert_eq!(gpu_device_of(&v), GpuDevice::Auto, "{v}");
    }
    // The keywords in any case; `any` as `integrated`.
    for v in [
        json!("Integrated"),
        json!("INTEGRATED"),
        json!("any"),
        json!(" Any "),
    ] {
        assert_eq!(gpu_device_of(&v), GpuDevice::Integrated, "{v}");
    }
    assert_eq!(gpu_device_of(&json!("AUTO")), GpuDevice::Auto);
    // The GPUs listed, in the order sent; one not understood left out.
    let g = Gpu {
        index: 1,
        name: "NVIDIA GeForce RTX 3060".into(),
        discrete: true,
        memory_mb: 12288,
    };
    assert_eq!(
        gpus_of(&json!({"gpus": [gpu_json(Some(&g)), {"index": 0}]})),
        Ok(vec![g])
    );
    assert_eq!(gpus_of(&json!({"gpus": []})), Ok(vec![]));
    // No list: the worker's error, else that the list is missing; never an empty list.
    assert_eq!(
        gpus_of(&json!({"error": "unknown op"})),
        Err("the captions worker: unknown op".to_owned())
    );
    assert_eq!(
        gpus_of(&json!({"gpus": "none"})),
        Err("the captions worker: no \"gpus\" in its answer".to_owned())
    );
    // A request without the field (as protocol 1 sent it): auto.
    assert_eq!(
        gpu_device_of(&json!({"op": "devices", "gpu": true})["gpu_device"]),
        GpuDevice::Auto
    );
}

#[test]
fn bad_frames_are_refused() {
    let big = encode(&json!({"op": "pass"}), &[0u8; 64]);
    assert!(read_frame(&mut io::Cursor::new(big.clone()), 32).is_err());
    assert!(read_frame(&mut io::Cursor::new(big), 128).is_ok());
    // No header line; a header that isn't an object; cut short.
    let mut no_line = 3u32.to_le_bytes().to_vec();
    no_line.extend(b"{}x");
    assert!(read_frame(&mut io::Cursor::new(no_line), MAX_FRAME).is_err());
    let mut not_object = 3u32.to_le_bytes().to_vec();
    not_object.extend(b"[]\n");
    assert!(read_frame(&mut io::Cursor::new(not_object), MAX_FRAME).is_err());
    let mut short = 10u32.to_le_bytes().to_vec();
    short.extend(b"{}\n");
    assert!(read_frame(&mut io::Cursor::new(short), MAX_FRAME).is_err());
    assert!(audio_from(&[0u8; 5]).is_err());
}

/// The worker's loop without a model: a pass before a load, an unknown op, an abort
/// (no answer); each answer carries its request's id; it ends with its input.
#[test]
fn the_worker_answers_without_a_model() {
    let mut pass = pass_header(&PassParams::default());
    pass["id"] = json!(1);
    let mut input = encode(&pass, &audio_bytes(&[0.0]));
    input.extend(encode(&json!({"op": "abort", "id": 1}), &[]));
    input.extend(encode(&json!({"op": "dance", "id": 2}), &[]));
    let out = Arc::new(std::sync::Mutex::new(Vec::new()));
    struct Shared(Arc<std::sync::Mutex<Vec<u8>>>);
    impl Write for Shared {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    serve(
        Box::new(io::Cursor::new(input)),
        Box::new(Shared(out.clone())),
        Ok("test".into()),
    );
    let bytes = out.lock().unwrap().clone();
    let mut r = io::Cursor::new(bytes);
    let (a, _) = read_frame(&mut r, MAX_FRAME).unwrap().unwrap();
    assert_eq!(
        (a["error"].as_str(), a["id"].as_u64()),
        (Some("no model loaded"), Some(1))
    );
    let (a, _) = read_frame(&mut r, MAX_FRAME).unwrap().unwrap();
    assert!(a["error"].as_str().unwrap().contains("dance"), "{a}");
    assert_eq!(a["id"], 2);
    assert!(read_frame(&mut r, MAX_FRAME).unwrap().is_none());
}

/// A pass past its time is given up on (an abort sent for it) and the worker kept;
/// its late answer is discarded while the next request's is awaited.
#[test]
fn a_slow_pass_is_skipped_and_stale_answers_discarded() {
    let (mut w, sent, answers) = Worker::fake();
    let id = w.send(pass_header(&PassParams::default()), &[]).unwrap();
    assert_eq!(
        w.wait(id, Duration::from_millis(150), None),
        Err(Fail::Slow)
    );
    assert!(w.tx.is_some(), "the worker is kept");
    assert_eq!(header_of(&sent.recv().unwrap())["id"], id);
    let abort = header_of(&sent.recv().unwrap());
    assert_eq!(
        (abort["op"].as_str(), abort["id"].as_u64()),
        (Some("abort"), Some(id))
    );
    // The next pass: the late answer (the old id) comes first and is discarded.
    let next = w.send(pass_header(&PassParams::default()), &[]).unwrap();
    assert_eq!(next, id + 1);
    answers
        .send(Ok((json!({"id": id, "error": STOPPED}), Vec::new())))
        .unwrap();
    answers
        .send(Ok((json!({"id": next, "segments": []}), Vec::new())))
        .unwrap();
    let a = w.wait(next, Duration::from_secs(5), None).unwrap();
    assert_eq!(a["id"], next);
    assert!(a["segments"].is_array());
    // Without waiting: nothing yet, then the answer, an old one skipped.
    let third = w.send(pass_header(&PassParams::default()), &[]).unwrap();
    assert!(w.poll(third).is_none());
    answers
        .send(Ok((json!({"id": next, "segments": []}), Vec::new())))
        .unwrap();
    answers
        .send(Ok((json!({"id": third, "segments": []}), Vec::new())))
        .unwrap();
    assert_eq!(w.poll(third).unwrap().unwrap()["id"], third);
    // Its output ending is a death.
    drop(answers);
    let fourth = w.send(pass_header(&PassParams::default()), &[]).unwrap();
    assert!(matches!(
        w.wait(fourth, Duration::from_secs(5), None),
        Err(Fail::Dead(_))
    ));
}

/// A stop while measuring: an abort at once, then the worker killed a second later
/// if no answer came ([`Fail::Stopped`], not a death).
#[test]
fn a_stop_aborts_then_kills() {
    let (mut w, sent, _answers) = Worker::fake();
    let stop = AtomicBool::new(true);
    let id = w.send(pass_header(&PassParams::default()), &[]).unwrap();
    let started = Instant::now();
    assert_eq!(
        w.wait(id, Duration::from_secs(60), Some(&stop)),
        Err(Fail::Stopped)
    );
    assert!(started.elapsed() < Duration::from_secs(3));
    let _pass = sent.recv().unwrap();
    assert_eq!(header_of(&sent.recv().unwrap())["op"], "abort");
    assert!(w.tx.is_none(), "killed");
}

#[test]
fn restarts_back_off() {
    let secs: Vec<u64> = (0..7).map(|d| backoff(d).as_secs()).collect();
    assert_eq!(secs, [0, 1, 5, 30, 60, 60, 60]);
    assert_eq!(backoff(u32::MAX), Duration::from_secs(60));
}

/// Slow is not dead: passes past the timeout keep a worker that still says something
/// (a late answer). One that says nothing at all for `hung_after` passes in a row is
/// hung (a stuck GPU driver): stopped, and started again on the back-off.
#[test]
fn a_hung_worker_is_started_again_a_slow_one_kept() {
    let (w, _sent, _answers) = Worker::fake();
    let mut r = Remote {
        state: State::Up {
            w,
            since: Instant::now(),
        },
        program: PathBuf::from("/nowhere/idn-captions-worker-missing"),
        level: Priority::Low,
        model: "/nowhere/ggml-base.en.bin".into(),
        gpu: false,
        gpu_device: GpuDevice::Auto,
        timeout: Duration::from_secs(60),
        deaths: 0,
        silent: 0,
        hung_after: 3,
        why: String::new(),
        said: "up".into(),
        device: String::new(),
        priority: Priority::Low,
    };
    let t = Duration::from_secs(60);
    // Slow, but it answered an older pass meanwhile: kept, the count not started.
    for _ in 0..5 {
        assert!(r.passed(Err(Fail::Slow), true, t).is_err());
    }
    assert!(matches!(r.state, State::Up { .. }));
    // Two silent ones, then a late answer: the count starts again.
    assert!(r.passed(Err(Fail::Slow), false, t).is_err());
    assert!(r.passed(Err(Fail::Slow), false, t).is_err());
    assert!(r.passed(Err(Fail::Slow), true, t).is_err());
    assert!(matches!(r.state, State::Up { .. }), "not hung: it spoke");
    // Three silent ones in a row: hung, stopped, started again later.
    assert!(r.passed(Err(Fail::Slow), false, t).is_err());
    assert!(r.passed(Err(Fail::Slow), false, t).is_err());
    assert!(matches!(r.state, State::Up { .. }));
    let e = r.passed(Err(Fail::Slow), false, t).unwrap_err();
    assert!(matches!(r.state, State::Down { .. }), "stopped");
    assert_eq!(r.deaths, 1);
    assert!(e.contains("isn't running"), "{e}");
    assert!(r.said.contains("hung"), "{}", r.said);
}

/// A worker started again that says nothing to its load is waited for no longer than
/// the timeout: stopped, and started again on the back-off (it stayed
/// loading for good).
#[test]
fn a_worker_stuck_loading_is_started_again() {
    let (w, _sent, _answers) = Worker::fake();
    let mut r = Remote {
        state: State::Loading {
            w,
            id: 1,
            since: Instant::now(),
        },
        program: PathBuf::from("/nowhere/idn-captions-worker-missing"),
        level: Priority::Low,
        model: "/nowhere/ggml-base.en.bin".into(),
        gpu: false,
        gpu_device: GpuDevice::Auto,
        timeout: Duration::from_secs(60),
        deaths: 0,
        silent: 0,
        hung_after: crate::WORKER_HUNG_AFTER,
        why: String::new(),
        said: "starting".into(),
        device: String::new(),
        priority: Priority::Low,
    };
    // Within its time: still loading.
    r.tend();
    assert!(matches!(r.state, State::Loading { .. }));
    // Past it: stopped, the next start on the back-off.
    if let State::Loading { since, .. } = &mut r.state {
        *since = Instant::now() - Duration::from_secs(61);
    }
    r.tend();
    assert!(matches!(r.state, State::Down { .. }), "stopped");
    assert_eq!(r.deaths, 1);
    assert!(r.said.contains("didn't load"), "{}", r.said);
}

/// A worker that ends while nothing is asked of it is noticed by a look alone (no
/// pass), and its next start is due on the schedule counted from its death, not from
/// when that was noticed: 1 s, then 5 s, 30 s, 60 s. Starts that fail count as deaths.
#[test]
fn a_worker_that_ends_between_passes_is_started_again_on_time() {
    let (w, _sent, answers) = Worker::fake();
    let since = Instant::now();
    let mut r = Remote {
        state: State::Up { w, since },
        program: PathBuf::from("/nowhere/idn-captions-worker-missing"),
        level: Priority::Low,
        model: "/nowhere/ggml-base.en.bin".into(),
        gpu: false,
        gpu_device: GpuDevice::Auto,
        timeout: Duration::from_secs(60),
        deaths: 0,
        silent: 0,
        hung_after: crate::WORKER_HUNG_AFTER,
        why: String::new(),
        said: "up".into(),
        device: String::new(),
        priority: Priority::Low,
    };
    r.tend();
    assert!(matches!(r.state, State::Up { .. }), "alive: kept");
    // It died 3 s before it was looked at.
    let died = Instant::now() - Duration::from_secs(3);
    if let State::Up { w, .. } = &r.state {
        w.ended_at.set(died).unwrap();
    }
    drop(answers);
    r.tend();
    match r.state {
        State::Down { at } => assert_eq!(at, died + Duration::from_secs(1)),
        _ => panic!("not noticed"),
    }
    assert_eq!(r.deaths, 1);
    assert!(r.why.contains("isn't running"), "{}", r.why);
    // Due: started (this program can't be: a death), each next start further off.
    for (deaths, wait) in [(2, 5), (3, 30), (4, 60), (5, 60)] {
        let before = Instant::now();
        r.tend();
        assert_eq!(r.deaths, deaths);
        let State::Down { at } = r.state else {
            panic!("down");
        };
        let left = at.saturating_duration_since(before);
        // (Counted from the failed start, a moment after `before`.)
        assert!(
            left <= Duration::from_secs(wait) + Duration::from_millis(200)
                && left + Duration::from_secs(2) > Duration::from_secs(wait),
            "{deaths}: {left:?}"
        );
        // Not before it is due.
        r.tend();
        assert_eq!(r.deaths, deaths, "not started early");
        r.state = State::Down { at: Instant::now() };
    }
}

/// The worker programs: the one given alone, else the switch alone (off: none), else
/// `idn` next to this program, then each on PATH.
#[test]
fn the_worker_programs_are_found_in_order() {
    let here = idn_common::testing::TempDir::new("captions-worker-here");
    let on_path = idn_common::testing::TempDir::new("captions-worker-path");
    let empty = idn_common::testing::TempDir::new("captions-worker-empty");
    std::fs::write(here.join(idn_name()), b"").unwrap();
    std::fs::write(on_path.join(idn_name()), b"").unwrap();
    let path = std::env::join_paths([empty.path(), on_path.path(), here.path()]).unwrap();
    let given = Path::new("/opt/hostapp/hostapp");
    let find = |given: Option<&Path>, switch: Option<&str>, dir: Option<&Path>| {
        find_programs(
            given,
            switch.map(str::to_owned),
            None,
            dir.map(Path::to_path_buf),
            Some(path.clone()),
        )
    };
    assert_eq!(
        find(Some(given), Some("/x/idn"), Some(here.path())).unwrap(),
        [given]
    );
    assert_eq!(
        find(None, Some("/x/idn"), Some(here.path())).unwrap(),
        [PathBuf::from("/x/idn")]
    );
    assert!(find(None, Some("off"), Some(here.path())).is_err());
    assert_eq!(
        find(None, None, Some(here.path())).unwrap(),
        [here.join(idn_name()), on_path.join(idn_name())],
        "next to it first, then PATH, once each"
    );
    assert_eq!(
        find(None, None, Some(empty.path())).unwrap(),
        [on_path.join(idn_name()), here.join(idn_name())]
    );
    assert!(
        find_programs(None, None, None, Some(empty.path().to_owned()), None).is_err(),
        "none anywhere"
    );
    // A program that carries IDN's helpers: tried first, before `idn` next to it; one
    // given, or the switch, still stands alone.
    let host = here.join("hostapp");
    std::fs::write(&host, b"").unwrap();
    let with_host = |given: Option<&Path>, switch: Option<&str>| {
        find_programs(
            given,
            switch.map(str::to_owned),
            Some(host.clone()),
            Some(here.path().to_owned()),
            None,
        )
    };
    assert_eq!(
        with_host(None, None).unwrap(),
        [host.clone(), here.join(idn_name())]
    );
    assert_eq!(with_host(Some(given), None).unwrap(), [given]);
    assert_eq!(
        with_host(None, Some("/x/idn")).unwrap(),
        [PathBuf::from("/x/idn")]
    );
}

/// A program that isn't there, or doesn't say IDN's hello (one that ends at once, one
/// that says nothing), isn't used: the next in order is tried.
#[test]
fn programs_without_the_hello_are_skipped() {
    let missing = PathBuf::from("/nowhere/idn-captions-worker-missing");
    let e = connect(std::slice::from_ref(&missing), Priority::Low)
        .err()
        .unwrap();
    assert!(e.contains("starting"), "{e}");
    #[cfg(unix)]
    {
        let first = |names: &[&str]| names.iter().map(PathBuf::from).find(|p| p.exists());
        if let (Some(t), Some(cat)) = (
            first(&["/bin/true", "/usr/bin/true"]),
            first(&["/bin/cat", "/usr/bin/cat"]),
        ) {
            let started = Instant::now();
            let e = connect(&[missing, t, cat], Priority::Low).err().unwrap();
            assert_eq!(e.matches("; ").count(), 2, "each tried: {e}");
            // (GNU cat ends at once on the unknown option; another cat would say
            // nothing until the hello's wait is over: skipped either way.)
            assert!(
                e.contains("ended") || e.contains("no hello"),
                "cat isn't a worker: {e}"
            );
            assert!(started.elapsed() < HELLO_WITHIN + Duration::from_secs(3));
        }
    }
}

/// The real worker (`idn`, named by `IDN_CAPTIONS_WORKER`; skipped when it isn't set):
/// it says hello, names its device, and refuses a model it can't load.
#[test]
fn the_idn_program_serves_as_a_worker() {
    let Some(program) = idn_common::switches::value("IDN_CAPTIONS_WORKER")
        .filter(|v| !idn_common::switches::says_off(v))
    else {
        idn_common::testing::skip("programs", "IDN_CAPTIONS_WORKER (the built idn) is not set");
        return;
    };
    let programs = [PathBuf::from(program)];
    let (_, device) = probe_device(
        &programs,
        Priority::Low,
        false,
        &GpuDevice::Auto,
        Duration::from_secs(60),
    )
    .unwrap()
    .expect("it says hello");
    assert!(device.starts_with("CPU"), "{device}");
    let e = Remote::open(
        &programs,
        Priority::Low,
        Path::new("/nowhere/ggml-base.en.bin"),
        false,
        GpuDevice::Auto,
        Duration::from_secs(60),
    )
    .err()
    .unwrap();
    assert!(
        matches!(&e, OpenError::Model(w) if w.contains("the model")),
        "{e:?}"
    );
}
