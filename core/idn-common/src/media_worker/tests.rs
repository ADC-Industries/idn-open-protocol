use super::*;
use std::io::{BufReader, Cursor};

fn ended(code: Option<i32>, out: &[u8], err: &str) -> Ended {
    Ended {
        code,
        how: code.map_or("signal: 11 (SIGSEGV)".into(), |c| {
            format!("exit status: {c}")
        }),
        out: out.to_vec(),
        err: err.into(),
    }
}

/// A worker that isn't one: it ends as told after a few looks, or only when killed.
struct Fake {
    looks: u32,
    ends: Option<Ended>,
    killed: Arc<AtomicBool>,
}

fn fake(looks: u32, ends: Option<Ended>) -> (Fake, Arc<AtomicBool>) {
    let killed = Arc::new(AtomicBool::new(false));
    let k = killed.clone();
    let f = Fake {
        looks,
        ends,
        killed,
    };
    (f, k)
}

impl Run for Fake {
    fn ended(&mut self) -> io::Result<Option<Ended>> {
        if self.looks > 0 {
            self.looks -= 1;
            return Ok(None);
        }
        Ok(self.ends.clone())
    }

    fn kill(&mut self) {
        self.killed.store(true, Ordering::Relaxed);
    }
}

const LONG: Duration = Duration::from_secs(60);

/// Every job is one line, whatever the names in it, and read back as it was; the sound
/// after it is where the job's reader left the input.
#[test]
fn a_job_is_one_line_and_reads_back() {
    let about = SoundAbout {
        tags: vec![("title".into(), "Hope\n\"joy\" é".into())],
        chapters: vec![SoundChapter {
            start_ms: 0,
            end_ms: 61_500,
            name: "Song\none".into(),
        }],
    };
    let sound = |format| Job::Sound {
        to: "/x/out.part.mp3".into(),
        format,
        rate: 48_000,
        channels: 2,
        about: about.clone(),
    };
    let jobs = [
        Job::Can,
        Job::Facts {
            path: "/x/a b\n\"c\".mp4".into(),
        },
        Job::Thumbnail {
            path: "/x/é.mov".into(),
            at_ms: 2_500,
        },
        Job::Copy {
            from: "/x/a.mov".into(),
            to: "/x/a.part".into(),
            height: 540,
            kbps: 1500,
            sound_kbps: 128,
        },
        Job::Listen(Listen {
            path: "/x/talk é.mkv".into(),
            stream: 1,
            from_ms: 60_000,
            to_ms: Some(90_000),
            rate: 16_000,
        }),
        Job::Listen(Listen::whole(Path::new("/x/a.mp3"), 16_000)),
        sound(SoundFormat::Mp3 { kbps: 192 }),
        sound(SoundFormat::Opus { kbps: 96 }),
        sound(SoundFormat::Flac),
    ];
    for job in jobs {
        let mut line = job.line().unwrap();
        assert_eq!(line.iter().filter(|b| **b == b'\n').count(), 1, "{job:?}");
        line.extend_from_slice(b"after");
        let mut input = BufReader::new(Cursor::new(line));
        assert_eq!(Job::read(&mut input).unwrap(), job);
        let mut rest = String::new();
        input.read_to_string(&mut rest).unwrap();
        assert_eq!(rest, "after");
    }
    assert_eq!(
        sound(SoundFormat::Flac).makes(),
        Some(Path::new("/x/out.part.mp3"))
    );
    assert_eq!(Job::Can.makes(), None);
    for other in ["", "\n", "hello\n", "{\"job\": \"sing\"}\n"] {
        let e = Job::read(&mut Cursor::new(other)).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{other:?}");
    }
}

/// Sound reads back piece by piece to its end; an input that closes before the end, or a
/// length that can't be one, is an error.
#[test]
fn sound_reads_back_in_pieces() {
    let (mut all, mut b) = (Vec::new(), Vec::new());
    for piece in [&[0.5f32, -0.25, 1.0, f32::MIN_POSITIVE][..], &[0.0; 6], &[]] {
        put_piece(piece, &mut b);
        all.extend_from_slice(&b);
    }
    let mut input = Cursor::new(&all[..]);
    let mut x = Vec::new();
    assert!(read_piece(&mut input, &mut x).unwrap());
    assert_eq!(x, [0.5, -0.25, 1.0, f32::MIN_POSITIVE]);
    assert!(read_piece(&mut input, &mut x).unwrap());
    assert_eq!(x, [0.0; 6]);
    assert!(!read_piece(&mut input, &mut x).unwrap());
    assert!(x.is_empty());
    let gone = |bytes: &[u8]| read_piece(&mut Cursor::new(bytes), &mut Vec::new());
    for cut in [0, 2, 9] {
        let e = gone(&all[..cut]).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof, "{cut}");
    }
    for n in [3u32, u32::MAX] {
        let e = gone(&n.to_le_bytes()).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{n}");
    }
}

/// What a worker's end means: its output, its own reason, a crash of the file's, or that it
/// was no worker for this job.
#[test]
fn how_a_worker_ended_says_what_happened() {
    assert_eq!(outcome(ended(Some(0), b"{}", "a warning")).unwrap(), b"{}");
    let e = outcome(ended(Some(3), b"", "chatter\nno video in the file\n\n")).unwrap_err();
    assert_eq!(e.to_string(), "no video in the file");
    assert!(!is_missing(&e));
    for code in [None, Some(101), Some(-1_073_741_819)] {
        let e = outcome(ended(code, b"half", "note: a backtrace")).unwrap_err();
        assert!(
            e.to_string()
                .starts_with("the media worker broke on this file ("),
            "{e}"
        );
        assert_eq!(e.kind(), io::ErrorKind::Other);
        assert!(!is_missing(&e));
    }
    let e = outcome(ended(Some(2), b"", "idn: built without FFmpeg")).unwrap_err();
    assert!(is_missing(&e), "{e}");
    assert_eq!(e.to_string(), "no media worker: idn: built without FFmpeg");
}

/// A worker that ends is waited for; one past its limit or told to stop is killed at once,
/// each an error of its own kind.
#[test]
fn a_worker_is_killed_when_its_time_is_up() {
    let (mut f, killed) = fake(3, Some(ended(Some(0), b"x", "")));
    assert_eq!(wait(&mut f, LONG, &|| false).unwrap().out, b"x");
    assert!(!killed.load(Ordering::Relaxed));

    let began = Instant::now();
    let (mut f, killed) = fake(0, None);
    let e = wait(&mut f, Duration::from_millis(200), &|| false).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::TimedOut);
    assert_eq!(e.to_string(), "ffmpeg didn't finish within 0.2 s: stopped");
    assert!(killed.load(Ordering::Relaxed));

    let (mut f, killed) = fake(0, None);
    let e = wait(&mut f, LONG, &|| {
        began.elapsed() > Duration::from_millis(400)
    })
    .unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::Interrupted);
    assert!(killed.load(Ordering::Relaxed));
    assert!(began.elapsed() < Duration::from_secs(20));
}

/// Which program: the switch's, the one given, `idn-codec` where it is; with none a refusal
/// with its code, known by its text alone too.
#[test]
fn the_program_is_the_first_there_is() {
    let given = (PathBuf::from("/opt/app"), vec!["--media".to_owned()]);
    let codec = || Some(PathBuf::from("/opt/idn/idn-codec"));
    let env = vec![("IDN_HELPER_PROGRAM".to_owned(), "/opt/app".to_owned())];
    let own = vec![ARGUMENT.to_owned()];
    let h = program_from(Some("/opt/w".into()), Some(&given), codec(), env.clone()).unwrap();
    assert_eq!((h.program, &h.before), ("/opt/w".into(), &own));
    let h = program_from(None, Some(&given), codec(), Vec::new()).unwrap();
    assert_eq!((h.program, h.before), given);
    let h = program_from(None, None, codec(), env.clone()).unwrap();
    assert_eq!((Some(h.program), h.before, h.env), (codec(), own, env));

    let e = program_from(None, None, None, Vec::new()).unwrap_err();
    assert!(is_missing(&e), "{e}");
    let said = e.to_string();
    assert!(said.contains("idn-codec"), "{said}");
    assert_eq!(crate::code::Refusal::from(said).code, Code::NoMediaWorker);
}

/// Only a program that answers as a media worker of this version is one.
#[test]
fn another_program_is_no_media_worker() {
    let p = Path::new("/opt/x");
    let a = Able {
        media_worker: PROTOCOL,
        copy: Some("no H.264 encoder".into()),
        mp3: None,
        opus: None,
        flac: None,
    };
    let said = |a: &Able| serde_json::to_vec(a).unwrap();
    assert_eq!(able_of(p, Ok(ended(Some(0), &said(&a), ""))).unwrap(), a);
    let newer = Able {
        media_worker: PROTOCOL + 1,
        ..a
    };
    for r in [
        Ok(ended(Some(0), &said(&newer), "")),
        Ok(ended(Some(0), b"usage: x", "")),
        Ok(ended(Some(1), b"", "unknown command")),
        Ok(ended(None, b"", "")),
        Err(too_long(ABLE_LIMIT)),
        Err(no_worker("/opt/x didn't start")),
    ] {
        let e = able_of(p, r).unwrap_err();
        assert!(is_missing(&e) && e.to_string().contains("/opt/x"), "{e}");
    }
}

/// An input that keeps what it is given, and can be closed.
#[derive(Clone, Default)]
struct Kept {
    got: Arc<Mutex<Vec<u8>>>,
    closed: Arc<AtomicBool>,
}

impl Write for Kept {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        if self.closed.load(Ordering::Relaxed) {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        self.got.lock_ok().extend_from_slice(b);
        Ok(b.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// All the sound and its end reach the worker, and how it ends is how the file did.
#[test]
fn sound_goes_to_the_worker_whole() {
    let never = || Arc::new(AtomicBool::new(false));
    let kept = Kept::default();
    let (f, killed) = fake(10, Some(ended(Some(0), b"", "")));
    let input = Box::new(kept.clone());
    let mut w = SoundWriter::over(Box::new(f), input, 2, never()).unwrap();
    let sound: Vec<f32> = (0..2 * PIECE_MOST + 10).map(|i| i as f32).collect();
    w.write(&sound).unwrap();
    w.write(&[]).unwrap();
    w.finish(LONG).unwrap();
    assert!(!killed.load(Ordering::Relaxed));
    let got = kept.got.lock_ok().clone();
    let (mut input, mut back, mut x) = (Cursor::new(got), Vec::new(), Vec::new());
    while read_piece(&mut input, &mut x).unwrap() {
        assert!(x.len().is_multiple_of(2));
        back.extend_from_slice(&x);
    }
    assert!(back == sound);

    // One that fails in the middle says why at the next write.
    let kept = Kept::default();
    kept.closed.store(true, Ordering::Relaxed);
    let (f, _) = fake(0, Some(ended(Some(3), b"", "No space left on device")));
    let input = Box::new(kept);
    let mut w = SoundWriter::over(Box::new(f), input, 1, never()).unwrap();
    let e = w.write(&[0.0; 8]).unwrap_err();
    assert_eq!(e.to_string(), "No space left on device");
}

/// One that hangs is killed past the time to end its file, by the stop flag, and when the
/// writer is dropped.
#[test]
fn a_sound_worker_that_hangs_is_killed() {
    let over = |stop: &Arc<AtomicBool>| {
        let (f, killed) = fake(0, None);
        let input = Box::new(Kept::default());
        let w = SoundWriter::over(Box::new(f), input, 1, stop.clone()).unwrap();
        (w, killed)
    };
    let stop = Arc::new(AtomicBool::new(false));
    let (w, killed) = over(&stop);
    let e = w.finish(Duration::from_millis(100)).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::TimedOut);
    assert!(killed.load(Ordering::Relaxed));

    let (w, killed) = over(&stop);
    drop(w);
    assert!(killed.load(Ordering::Relaxed));

    let (w, killed) = over(&stop);
    stop.store(true, Ordering::Relaxed);
    let e = w.finish(LONG).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::Interrupted);
    assert!(killed.load(Ordering::Relaxed));
}

/// A file's sound over a worker that says `told`, then closes its output and ends as `f`.
fn hearing(f: Fake, told: Vec<Heard>, limit: Duration) -> io::Result<SoundReader> {
    let (tell, heard) = channel();
    for h in told {
        tell.send(h).unwrap();
    }
    drop(tell);
    let input = Box::new(Kept::default());
    let stop = Arc::new(AtomicBool::new(false));
    SoundReader::over(Box::new(f), input, heard, 16_000, limit, stop)
}

/// A file's sound is read in whatever stretches are asked for, to its end; the worker is
/// gone with its reader.
#[test]
fn a_files_sound_is_read_as_it_comes() {
    let head = |s: &str| Heard::Head(s.as_bytes().to_vec());
    let (f, killed) = fake(0, None);
    let told = vec![
        head("{\"length_ms\":1500}\n"),
        Heard::Sound(vec![1.0, 2.0, 3.0]),
        Heard::Sound(vec![4.0, 5.0]),
        Heard::End,
    ];
    let mut r = hearing(f, told, LONG).unwrap();
    assert_eq!((r.rate(), r.length_ms()), (16_000, Some(1500)));
    let mut two = [0.0; 2];
    assert_eq!((r.read(&mut two).unwrap(), two), (2, [1.0, 2.0]));
    assert_eq!((r.read(&mut two).unwrap(), two), (2, [3.0, 4.0]));
    assert_eq!((r.read(&mut two).unwrap(), two[0]), (1, 5.0));
    assert_eq!(r.read(&mut two).unwrap(), 0);
    drop(r);
    assert!(killed.load(Ordering::Relaxed));

    // Refused: the worker's own code and words.
    let (f, _) = fake(0, None);
    let mut line = Code::Unsupported.why(NO_SOUND).wire();
    line.push(b'\n');
    let e = hearing(f, vec![Heard::Head(line)], LONG).err().unwrap();
    assert_eq!(e.to_string(), NO_SOUND);
    assert_eq!(crate::code::code_of(&e), Code::Unsupported);
    // (Known by its text alone too.)
    let told = crate::code::Refusal::from(format!("its sound: {NO_SOUND}"));
    assert_eq!(told.code, Code::Unsupported);
}

/// A worker that breaks in the middle is a failed file, not the sound's end; one that is no
/// worker for this job says so; one that hangs is killed past the limit and by the stop flag.
#[test]
fn a_files_sound_cut_short_is_an_error() {
    let started = || {
        vec![
            Heard::Head(b"{\"length_ms\":null}\n".to_vec()),
            Heard::Sound(vec![0.5; 4]),
        ]
    };
    let mut out = [0.0; 8];
    let (f, _) = fake(1, Some(ended(None, b"", "")));
    let mut r = hearing(f, started(), LONG).unwrap();
    let e = r.read(&mut out).unwrap_err();
    assert!(e.to_string().contains("broke on this file"), "{e}");

    let (f, _) = fake(0, Some(ended(Some(2), b"", "not a job of mine")));
    let e = hearing(f, Vec::new(), LONG).err().unwrap();
    assert!(is_missing(&e), "{e}");

    // (Its output stays open and nothing comes.)
    let hangs = |limit: Duration, stop: &Arc<AtomicBool>| {
        let (tell, heard) = channel();
        for h in started() {
            tell.send(h).unwrap();
        }
        let (f, killed) = fake(0, None);
        let input = Box::new(Kept::default());
        let r = SoundReader::over(Box::new(f), input, heard, 16_000, limit, stop.clone());
        (r.unwrap(), tell, killed)
    };
    let stop = Arc::new(AtomicBool::new(false));
    let (mut r, _tell, killed) = hangs(Duration::from_millis(100), &stop);
    assert_eq!(
        r.read(&mut out).unwrap_err().kind(),
        io::ErrorKind::TimedOut
    );
    assert!(killed.load(Ordering::Relaxed));
    let (mut r, _tell, killed) = hangs(LONG, &stop);
    stop.store(true, Ordering::Relaxed);
    assert_eq!(
        r.read(&mut out).unwrap_err().kind(),
        io::ErrorKind::Interrupted
    );
    assert!(killed.load(Ordering::Relaxed));
}
