use super::*;
use idn_common::testing::{TempDir, skip, wait_until};
use std::sync::mpsc::{Receiver, Sender, channel};

/// A worker's input that is open as long as its sender is there.
struct Held {
    from: Receiver<Vec<u8>>,
    left: std::io::Cursor<Vec<u8>>,
}

fn held() -> (Sender<Vec<u8>>, BufReader<Held>) {
    let (to, from) = channel();
    let left = std::io::Cursor::default();
    (to, BufReader::new(Held { from, left }))
}

impl Read for Held {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        loop {
            match self.left.read(b)? {
                0 => match self.from.recv() {
                    Ok(more) => self.left = std::io::Cursor::new(more),
                    Err(_) => return Ok(0),
                },
                n => return Ok(n),
            }
        }
    }
}

/// `sound` as a piece of a worker's input.
fn piece(sound: &[f32]) -> Vec<u8> {
    let mut b = ((4 * sound.len()) as u32).to_le_bytes().to_vec();
    b.extend(sound.iter().flat_map(|s| s.to_le_bytes()));
    b
}

/// What tells that the input closed, and whether it has.
fn told() -> (impl FnOnce() + Send + 'static, Arc<AtomicBool>) {
    let closed = Arc::new(AtomicBool::new(false));
    let c = closed.clone();
    (move || c.store(true, Ordering::Relaxed), closed)
}

/// A worker does its job while its input is open, and ends once it closes.
#[test]
fn a_worker_ends_when_its_input_closes() {
    let (to, input) = held();
    let (gone, closed) = told();
    let mut out = Vec::new();
    serve(Job::Can, input, &mut out, gone).unwrap();
    let able: Able = serde_json::from_slice(&out).unwrap();
    assert_eq!(able.media_worker, PROTOCOL);
    assert_eq!(able.copy, super::super::library::can_copy().err());
    to.send(b"nothing it knows".to_vec()).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    assert!(!closed.load(Ordering::Relaxed));
    drop(to);
    assert!(wait_until(Duration::from_secs(20), || {
        closed.load(Ordering::Relaxed)
    }));
}

/// A file that isn't media is a failed job, with the reason; what is a job is all it takes.
#[test]
fn a_file_that_isnt_media_fails() {
    let d = TempDir::new("media-worker-bad");
    let path = d.join("bad.mp4");
    std::fs::write(&path, b"not a video").unwrap();
    for job in [
        Job::Facts { path: path.clone() },
        Job::Thumbnail { path, at_ms: 1000 },
    ] {
        let (_to, input) = held();
        let mut out = Vec::new();
        assert!(serve(job, input, &mut out, || {}).is_err());
        assert!(out.is_empty());
    }
    // (An exit status compares by its words only.)
    let refused = format!("{:?}", main_with(["--help".into()]));
    assert_eq!(refused, format!("{:?}", ExitCode::from(NOT_THE_JOB)));
}

/// Sound from the input is encoded into its file; an input that closes before the sound's
/// end gives the file up.
#[test]
fn sound_is_encoded_to_its_end() {
    if let Err(e) = can_make_sound(SoundFormat::Flac) {
        skip("ffmpeg", e);
        return;
    }
    let d = TempDir::new("media-worker-sound");
    let job = |name: &str| Job::Sound {
        to: d.join(name),
        format: SoundFormat::Flac,
        rate: 48_000,
        channels: 2,
        about: SoundAbout::default(),
    };
    let second = vec![0.25f32; 2 * 48_000];
    let (to, input) = held();
    for _ in 0..3 {
        to.send(piece(&second)).unwrap();
    }
    to.send(piece(&[])).unwrap();
    let (gone, closed) = told();
    serve(job("whole.flac"), input, &mut Vec::new(), gone).unwrap();
    assert!(!closed.load(Ordering::Relaxed));
    let r = AudioReader::open(d.join("whole.flac"), AudioReaderConfig::default()).unwrap();
    assert_eq!(r.length(), Some(3 * 48_000));

    let (to, input) = held();
    to.send(piece(&second)).unwrap();
    drop(to);
    let (gone, closed) = told();
    let e = serve(job("cut.flac"), input, &mut Vec::new(), gone).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof);
    assert!(closed.load(Ordering::Relaxed));
}

/// Why a file has no sound to give is the first line of the answer, with its code.
#[test]
fn a_sound_refused_says_why_with_its_code() {
    let d = TempDir::new("media-worker-listen");
    let path = d.join("bad.mp3");
    std::fs::write(&path, b"not a song").unwrap();
    let (_to, input) = held();
    let mut out = Vec::new();
    let job = Job::Listen(Listen::whole(&path, 16_000));
    assert!(serve(job, input, &mut out, || {}).is_err());
    assert_eq!(out.last(), Some(&b'\n'));
    let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(v["code"], "unsupported", "{v}");
}
