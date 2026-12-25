use super::puts::{PutFile, Sent, TheirCopy, aside_name, fitting};
use super::*;
use serde_json::Value;
use std::sync::Mutex;

/// What a test's put answers.
type Got = Result<Option<(u64, u64)>, String>;

/// [`Puts::send`] with no edit list open anywhere: how many files went.
fn send(p: &mut Puts, dir: &Path, put: &mut PutFile<'_>) -> Result<usize, String> {
    p.send(dir, &[], &BTreeSet::new(), put, &mut |_| Ok(None))
        .map(|s| s.files)
}

/// A recording at a fake source, changed by the test as the mirror runs.
#[derive(Default)]
struct Fake {
    files: BTreeMap<String, (Vec<u8>, u64)>,
    finished: bool,
    /// Whether it was finished when last listed (as a library says it).
    listed_finished: bool,
    /// Its length (seconds), said once it is listed finished.
    seconds: f64,
    /// The reads asked for: file, from, length.
    reads: Vec<(String, u64, u64)>,
}

#[derive(Clone, Default)]
struct Shared(Arc<Mutex<Fake>>);

impl Shared {
    fn put(&self, file: &str, bytes: &[u8], stamp: u64) {
        let mut f = self.0.lock().unwrap();
        f.files.insert(file.to_owned(), (bytes.to_vec(), stamp));
    }
    fn append(&self, file: &str, bytes: &[u8]) {
        let mut f = self.0.lock().unwrap();
        f.files.get_mut(file).unwrap().0.extend_from_slice(bytes);
    }
    fn bytes(&self, file: &str) -> Vec<u8> {
        self.0.lock().unwrap().files[file].0.clone()
    }
    fn finish(&self) {
        self.0.lock().unwrap().finished = true;
    }
    fn reads(&self) -> Vec<(String, u64, u64)> {
        std::mem::take(&mut self.0.lock().unwrap().reads)
    }
}

impl Source for Shared {
    fn files(&mut self) -> Result<Vec<Remote>, String> {
        let mut f = self.0.lock().unwrap();
        f.listed_finished = f.finished;
        Ok(f.files
            .iter()
            .map(|(n, (b, s))| Remote {
                file: n.clone(),
                bytes: b.len() as u64,
                stamp: Some(*s),
            })
            .collect())
    }
    fn read(&mut self, file: &str, from: u64, len: u64) -> Result<Vec<u8>, String> {
        let mut f = self.0.lock().unwrap();
        f.reads.push((file.to_owned(), from, len));
        let b = &f.files.get(file).ok_or("no such file")?.0;
        let from = (from as usize).min(b.len());
        let to = (from + len as usize).min(b.len());
        Ok(b[from..to].to_vec())
    }
    #[allow(clippy::misnamed_getters)]
    fn finished(&self) -> bool {
        self.0.lock().unwrap().listed_finished
    }
    fn seconds(&self) -> Option<f64> {
        let f = self.0.lock().unwrap();
        f.listed_finished.then_some(f.seconds)
    }
}

/// Bytes that differ from place to place (a copy put together wrong shows).
fn noise(n: usize, seed: u8) -> Vec<u8> {
    (0..n)
        .map(|i| (i as u32).wrapping_mul(2_654_435_761).to_le_bytes()[1] ^ seed)
        .collect()
}

/// A mono float WAV of `frames` frames at 48 kHz, its header saying `said` frames.
fn wav(frames: usize, said: u64, seed: u8) -> Vec<u8> {
    let mut b = idn_common::wav::header(idn_common::pcm::Pcm::F32, 1, 48_000, said * 4);
    b.extend_from_slice(&noise(frames * 4, seed));
    b
}

fn session(files: &[&str]) -> Vec<u8> {
    let tracks: Vec<Value> = files
        .iter()
        .enumerate()
        .map(|(i, f)| serde_json::json!({"channel": i + 1, "name": f, "input": i + 1, "file": f}))
        .collect();
    serde_json::json!({"rate": 48_000, "tracks": tracks})
        .to_string()
        .into_bytes()
}

fn mirror(dir: &Path, src: &Shared) -> Mirror<Shared> {
    Mirror::new(src.clone(), dir, Arc::new(Progress::default()))
}

/// Steps until nothing more is there to take now.
fn settle(m: &mut Mirror<Shared>) {
    for _ in 0..1000 {
        if !m.step().unwrap() {
            return;
        }
    }
    panic!("the mirror never settled");
}

#[test]
fn small_files_first_then_the_tracks_in_step_then_the_waveform_data() {
    let d = idn_common::testing::TempDir::new("idn-node-mirror-step");
    let src = Shared::default();
    let (a, b) = (noise(9 << 20, 1), noise(5 << 20, 2));
    src.put("01 Vox.wav", &a, 1);
    src.put("02 Keys.wav", &b, 1);
    src.put("01 Vox.peaks", &noise(1000, 3), 1);
    src.put(
        recording::SESSION,
        &session(&["01 Vox.wav", "02 Keys.wav"]),
        1,
    );
    src.put(recording::MARKERS, b"{\"markers\": []}", 1);
    src.finish();
    let dir = d.join("Sunday");
    let mut m = mirror(&dir, &src);
    src.0.lock().unwrap().seconds = 49.0;
    m.begin().unwrap();
    assert!(recording::growing(&dir), "marked while not whole");
    // The whole length is in the mark from the start (a desk started now waits at a
    // place past what is here).
    assert_eq!(recording::whole_seconds(&dir), Some(49.0));
    settle(&mut m);
    let reads = src.reads();
    let order: Vec<(&str, u64, u64)> = reads
        .iter()
        .map(|(f, at, n)| (f.as_str(), *at, *n))
        .collect();
    let step = STEP;
    // The small files first, then 4 MB of each track in turn, then the waveform data,
    // then the headers once more.
    assert!(
        order[..2].iter().all(|(f, _, _)| f.ends_with(".json")),
        "{order:?}"
    );
    assert_eq!(
        &order[2..7],
        &[
            ("01 Vox.wav", 0, step),
            ("02 Keys.wav", 0, step),
            ("01 Vox.wav", step, step),
            ("02 Keys.wav", step, (5 << 20) - step),
            ("01 Vox.wav", 2 * step, (9 << 20) - 2 * step),
        ]
    );
    assert_eq!(order[7], ("01 Vox.peaks", 0, 1000));
    assert!(
        order[8..].iter().all(|(_, at, n)| *at == 0 && *n <= HEAD),
        "{order:?}"
    );
    assert_eq!(std::fs::read(dir.join("01 Vox.wav")).unwrap(), a);
    assert_eq!(std::fs::read(dir.join("02 Keys.wav")).unwrap(), b);
    assert!(m.whole() && !recording::growing(&dir) && !dir.join(recording::LOCK).exists());
    let p = &m.progress;
    assert_eq!(
        p.done.load(Ordering::Relaxed),
        p.size.load(Ordering::Relaxed)
    );
    assert!(!p.following.load(Ordering::Relaxed));
    // Whole: nothing more is asked for.
    assert!(!m.step().unwrap());
    assert!(src.reads().is_empty());
}

#[test]
fn a_mirror_goes_on_from_what_is_here_and_starts_a_longer_track_again() {
    let d = idn_common::testing::TempDir::new("idn-node-mirror-resume");
    let src = Shared::default();
    let (a, b) = (noise(6 << 20, 4), noise(1 << 20, 5));
    src.put("01 Vox.wav", &a, 1);
    src.put("02 Keys.wav", &b, 1);
    src.put(
        recording::SESSION,
        &session(&["01 Vox.wav", "02 Keys.wav"]),
        1,
    );
    src.put("mix.follow.jsonl", b"theirs", 1);
    src.finish();
    let dir = d.join("Sunday");
    std::fs::create_dir_all(&dir).unwrap();
    // An earlier mirror's: half of one track, the other longer than the source's, and
    // a mix version of this machine's own.
    std::fs::write(dir.join("01 Vox.wav"), &a[..3 << 20]).unwrap();
    std::fs::write(dir.join("02 Keys.wav"), noise(2 << 20, 9)).unwrap();
    std::fs::write(dir.join("mix.follow.jsonl"), b"ours").unwrap();
    let mut m = mirror(&dir, &src);
    m.begin().unwrap();
    settle(&mut m);
    let reads = src.reads();
    let vox: Vec<u64> = reads
        .iter()
        .filter(|(f, _, n)| f == "01 Vox.wav" && *n > HEAD)
        .map(|(_, at, _)| *at)
        .collect();
    assert_eq!(vox, [3 << 20], "goes on from what is here");
    assert!(
        reads
            .iter()
            .any(|r| *r == ("02 Keys.wav".to_owned(), 0, 1 << 20))
    );
    assert!(!reads.iter().any(|(f, _, _)| f.starts_with("mix.")));
    assert_eq!(std::fs::read(dir.join("01 Vox.wav")).unwrap(), a);
    assert_eq!(std::fs::read(dir.join("02 Keys.wav")).unwrap(), b);
    assert_eq!(
        std::fs::read(dir.join("mix.follow.jsonl")).unwrap(),
        b"ours"
    );
    assert!(m.whole());
}

#[test]
fn the_desk_starts_once_every_track_has_ten_seconds() {
    // The threshold from a header: 10 s of 48 kHz mono float after it.
    let h = idn_common::wav::header(idn_common::pcm::Pcm::F32, 1, 48_000, 0);
    let w = wav_layout(&h).unwrap();
    assert_eq!((w.data_at, w.frame, w.rate), (h.len() as u64, 4, 48_000));
    let ten = w.data_at + 48_000 * 10 * 4;
    assert!(enough(ten, &w, 48_000) && !enough(ten - 1, &w, 48_000));
    let stereo24 = idn_common::wav::header(idn_common::pcm::Pcm::I24, 2, 44_100, 0);
    assert_eq!(wav_layout(&stereo24).unwrap().frame, 6);
    // Not a WAV, or its header not all here yet.
    assert!(wav_layout(b"RIFF").is_none() && wav_layout(&h[..20]).is_none());
    assert!(wav_layout(b"OggS\0\0\0\0\0\0\0\0\0\0\0\0").is_none());

    // A recording being made: started once both tracks have 10 s; a finished one whose
    // track is shorter, once it is all here.
    let d = idn_common::testing::TempDir::new("idn-node-mirror-ready");
    let src = Shared::default();
    src.put("01 Vox.wav", &wav(48_000 * 12, 0, 1), 1);
    src.put("02 Keys.wav", &wav(48_000 * 6, 0, 2), 1);
    src.put(
        recording::SESSION,
        &session(&["01 Vox.wav", "02 Keys.wav"]),
        1,
    );
    let dir = d.join("Live");
    let mut m = mirror(&dir, &src);
    m.begin().unwrap();
    assert!(!m.ready());
    settle(&mut m);
    assert!(!m.ready(), "one track has 6 s");
    src.append("02 Keys.wav", &noise(48_000 * 4 * 4, 3));
    m.look_now();
    settle(&mut m);
    assert!(m.ready());
    assert!(m.progress.following.load(Ordering::Relaxed) && !m.whole());

    let src = Shared::default();
    src.put("01 Vox.wav", &wav(48_000 * 2, 48_000 * 2, 1), 1);
    src.put(recording::SESSION, &session(&["01 Vox.wav"]), 1);
    src.finish();
    let mut m = mirror(&d.join("Short"), &src);
    m.begin().unwrap();
    assert!(!m.ready());
    m.step().unwrap();
    assert!(m.ready());
}

/// A track `session.json` names that the source doesn't list: once every other track
/// is ready, waited for [`MISSING_WAIT`] at most (said missing meanwhile); one that
/// comes is a track as any; a finished recording's isn't waited for at all.
#[test]
fn a_track_the_source_does_not_have_is_waited_for_a_while_only() {
    let d = idn_common::testing::TempDir::new("idn-node-mirror-missing");
    let src = Shared::default();
    src.put("01 Vox.wav", &wav(48_000 * 12, 0, 1), 1);
    src.put(
        recording::SESSION,
        &session(&["01 Vox.wav", "02 Bass.wav"]),
        1,
    );
    let mut m = mirror(&d.join("Live"), &src);
    m.begin().unwrap();
    settle(&mut m);
    assert!(!m.ready(), "waited for a while");
    assert_eq!(*m.progress.missing.lock().unwrap(), ["02 Bass.wav"]);
    m.missing_waited();
    assert!(m.ready());
    // It comes after all: its first seconds waited for as any track's.
    src.put("02 Bass.wav", &wav(48_000 * 2, 0, 2), 1);
    m.look_now();
    settle(&mut m);
    assert!(m.progress.missing.lock().unwrap().is_empty());
    assert!(!m.ready());

    let src = Shared::default();
    src.put("01 Vox.wav", &wav(48_000 * 2, 48_000 * 2, 1), 1);
    src.put(
        recording::SESSION,
        &session(&["01 Vox.wav", "02 Bass.wav"]),
        1,
    );
    src.finish();
    let mut m = mirror(&d.join("Done"), &src);
    m.begin().unwrap();
    m.step().unwrap();
    assert!(!m.whole() && m.ready(), "finished: not waited for");
    assert_eq!(*m.progress.missing.lock().unwrap(), ["02 Bass.wav"]);
    settle(&mut m);
    assert!(m.whole());
}

/// A recording being made at its source of which nothing changes there for
/// [`GONE_AFTER`] (its desk stopped, the library not saying so yet): taken as finished,
/// the mirror made whole and its mark removed.
#[test]
fn a_source_whose_desk_stopped_is_taken_as_finished() {
    let d = idn_common::testing::TempDir::new("idn-node-mirror-gone");
    let src = Shared::default();
    src.put("01 Vox.wav", &wav(48_000 * 12, 0, 1), 1);
    src.put(recording::SESSION, &session(&["01 Vox.wav"]), 1);
    let dir = d.join("Live");
    let mut m = mirror(&dir, &src);
    m.begin().unwrap();
    settle(&mut m);
    // Listed again, unchanged, soon after: still being made.
    m.look_now();
    settle(&mut m);
    assert!(!m.whole() && m.progress.following.load(Ordering::Relaxed));
    m.went_quiet();
    m.look_now();
    settle(&mut m);
    assert!(m.whole() && !recording::growing(&dir));
    assert!(!m.progress.following.load(Ordering::Relaxed));
    assert_eq!(
        std::fs::read(dir.join("01 Vox.wav")).unwrap(),
        src.bytes("01 Vox.wav")
    );
}

/// The mark is kept fresh while the mirror goes on, never made again once removed.
#[test]
fn the_mark_is_kept_fresh_until_the_mirror_is_whole() {
    let d = idn_common::testing::TempDir::new("idn-node-mirror-mark");
    let dir = d.join("Live");
    std::fs::create_dir_all(&dir).unwrap();
    recording::mark_growing(&dir).unwrap();
    let lock = dir.join(recording::LOCK);
    let old = std::time::SystemTime::now() - Duration::from_secs(120);
    let age = || {
        std::fs::File::options()
            .write(true)
            .open(&lock)
            .unwrap()
            .set_modified(old)
            .unwrap();
    };
    age();
    let progress = Arc::new(Progress::default());
    let keep = KeepMarked::start(&dir, progress.clone());
    let fresh = || {
        std::fs::metadata(&lock)
            .and_then(|m| m.modified())
            .is_ok_and(|t| t > old + Duration::from_secs(60))
    };
    let end = Instant::now() + Duration::from_secs(10);
    while !fresh() {
        assert!(Instant::now() < end, "the mark was not touched");
        std::thread::sleep(Duration::from_millis(20));
    }
    recording::clear_growing(&dir).unwrap();
    std::thread::sleep(MARK_EVERY + Duration::from_millis(200));
    assert!(!lock.exists(), "never made again");
    progress.whole.store(true, Ordering::Relaxed);
    drop(keep);
}

#[test]
fn a_recording_being_made_is_followed_and_its_headers_taken_again_at_the_end() {
    let d = idn_common::testing::TempDir::new("idn-node-mirror-follow");
    let src = Shared::default();
    // Being made: its header doesn't say its length yet.
    src.put("01 Vox.wav", &wav(48_000, 0, 1), 1);
    src.put("01 Vox.peaks", &noise(100, 2), 1);
    src.put(recording::SESSION, &session(&["01 Vox.wav"]), 1);
    src.put(recording::MARKERS, b"{\"markers\": [1]}", 1);
    let dir = d.join("Live");
    let mut m = mirror(&dir, &src);
    m.begin().unwrap();
    settle(&mut m);
    assert_eq!(
        std::fs::read(dir.join("01 Vox.wav")).unwrap(),
        src.bytes("01 Vox.wav")
    );
    assert!(m.progress.following.load(Ordering::Relaxed));
    // Grown, and its markers changed (the same size, a new time); listed again only
    // when looked at.
    src.append("01 Vox.wav", &noise(48_000 * 4, 4));
    src.append("01 Vox.peaks", &noise(50, 5));
    src.put(recording::MARKERS, b"{\"markers\": [2]}", 2);
    src.reads();
    m.look_now();
    settle(&mut m);
    let reads = src.reads();
    let vox: Vec<(u64, u64)> = reads
        .iter()
        .filter(|(f, _, _)| f == "01 Vox.wav")
        .map(|(_, at, n)| (*at, *n))
        .collect();
    let before = wav(48_000, 0, 1).len() as u64;
    assert_eq!(vox, [(before, 48_000 * 4)], "only what it grew by");
    assert_eq!(
        std::fs::read(dir.join(recording::MARKERS)).unwrap(),
        b"{\"markers\": [2]}"
    );
    assert!(recording::growing(&dir) && !m.whole());
    // Not looked at again before its time: nothing asked for.
    assert!(!m.step().unwrap());
    // Finished: its header now says its length; taken again, the mark removed.
    let mut last = src.bytes("01 Vox.wav");
    let frames = (last.len() - wav(0, 0, 0).len()) as u64 / 4;
    let head = idn_common::wav::header(idn_common::pcm::Pcm::F32, 1, 48_000, frames * 4);
    last[..head.len()].copy_from_slice(&head);
    last.extend_from_slice(&noise(400, 6));
    src.put("01 Vox.wav", &last, 3);
    src.finish();
    m.look_now();
    settle(&mut m);
    assert_eq!(std::fs::read(dir.join("01 Vox.wav")).unwrap(), last);
    assert_eq!(
        std::fs::read(dir.join("01 Vox.peaks")).unwrap(),
        src.bytes("01 Vox.peaks")
    );
    assert!(m.whole() && !recording::growing(&dir));
    assert!(!m.progress.following.load(Ordering::Relaxed));
    // No temporary file left from the small files replaced.
    let left: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".tmp"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

/// A whole mirror goes on looking for the mix versions another machine stored in the
/// library or took out of it.
#[test]
fn a_whole_mirror_follows_the_librarys_versions() {
    let d = idn_common::testing::TempDir::new("idn-node-mirror-versions");
    let src = Shared::default();
    src.put("01 Vox.wav", &wav(480, 480, 1), 1);
    src.put(recording::SESSION, &session(&["01 Vox.wav"]), 1);
    src.put("mix.radio.jsonl", b"theirs", 1);
    src.finish();
    let dir = d.join("Sunday");
    let mut m = mirror(&dir, &src);
    m.begin().unwrap();
    settle(&mut m);
    assert!(m.whole());
    let mut puts = Puts::new(&dir);
    assert_eq!(
        std::fs::read(dir.join("mix.radio.jsonl")).unwrap(),
        b"theirs"
    );
    // Taken out of the library from another machine: gone here at the next look,
    // and nothing is sent for it.
    src.0.lock().unwrap().files.remove("mix.radio.jsonl");
    m.look_now();
    m.step().unwrap();
    let dropped = m.take_dropped();
    assert_eq!(dropped, ["mix.radio.jsonl"]);
    puts.dropped(&dir, &dropped);
    assert!(!dir.join("mix.radio.jsonl").exists());
    let mut none = |f: &str, _: Option<&[u8]>, _: From| -> Got { Err(f.to_owned()) };
    assert_eq!(send(&mut puts, &dir, &mut none).unwrap(), 0);
    // Stored in the library again later, and another one new: both taken.
    src.put("mix.radio.jsonl", b"theirs, again", 2);
    src.put("mix.podcast.jsonl", b"new", 2);
    m.look_now();
    m.step().unwrap();
    assert!(m.take_dropped().is_empty());
    assert_eq!(
        std::fs::read(dir.join("mix.radio.jsonl")).unwrap(),
        b"theirs, again"
    );
    assert_eq!(
        std::fs::read(dir.join("mix.podcast.jsonl")).unwrap(),
        b"new"
    );
    // One taken away here is not brought back while the library still has it.
    std::fs::remove_file(dir.join("mix.podcast.jsonl")).unwrap();
    m.look_now();
    m.step().unwrap();
    assert!(!dir.join("mix.podcast.jsonl").exists());
    assert!(m.whole());
    // The mirror begun again later: a version the library dropped meanwhile is
    // removed, one made here meanwhile is kept and sent, one changed here is kept.
    let mut any = |_: &str, _: Option<&[u8]>, _: From| -> Got { Ok(None) };
    send(&mut puts, &dir, &mut any).unwrap();
    drop(m);
    src.0.lock().unwrap().files.remove("mix.radio.jsonl");
    std::fs::write(dir.join("mix.mine.jsonl"), b"made here").unwrap();
    let mut m = mirror(&dir, &src);
    m.begin().unwrap();
    let (listed, taken) = m.desk_files_listed();
    assert_eq!(listed, ["mix.podcast.jsonl"]);
    let mut puts = Puts::resume(&dir, &listed, &taken);
    assert!(!dir.join("mix.radio.jsonl").exists());
    assert!(dir.join("mix.mine.jsonl").is_file());
    let mut sent: Vec<String> = Vec::new();
    let mut note = |f: &str, b: Option<&[u8]>, _: From| -> Got {
        sent.push(format!("{f} {}", b.is_some()));
        Ok(None)
    };
    send(&mut puts, &dir, &mut note).unwrap();
    assert_eq!(sent, ["mix.mine.jsonl true"]);
}

#[test]
fn mix_versions_changed_here_are_sent_back() {
    let d = idn_common::testing::TempDir::new("idn-node-mirror-puts");
    let dir = d.join("Sunday");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("mix.taken.jsonl"), b"from the library").unwrap();
    let mut puts = Puts::new(&dir);
    assert!(puts.due());
    let mut got: Vec<(String, Vec<u8>)> = Vec::new();
    let mut put = |f: &str, b: Option<&[u8]>, _: From| -> Got {
        got.push((f.to_owned(), b.unwrap_or(b"(taken out)").to_vec()));
        Ok(None)
    };
    // Those taken from the library are not sent back as they are.
    assert_eq!(send(&mut puts, &dir, &mut put).unwrap(), 0);
    assert!(!puts.due());
    // A new version and a changed one are; other files never.
    std::fs::write(dir.join("mix.follow.jsonl"), b"{\"at\": 0}\n").unwrap();
    std::fs::write(dir.join("mix.taken.jsonl"), b"changed here").unwrap();
    std::fs::write(dir.join("mix.follow.jsonl.bak"), b"old").unwrap();
    std::fs::write(dir.join("moves.jsonl"), b"moves").unwrap();
    assert_eq!(send(&mut puts, &dir, &mut put).unwrap(), 2);
    // Sent once: not again until it changes.
    assert_eq!(send(&mut puts, &dir, &mut put).unwrap(), 0);
    let mut names: Vec<&str> = got.iter().map(|(f, _)| f.as_str()).collect();
    names.sort();
    assert_eq!(names, ["mix.follow.jsonl", "mix.taken.jsonl"]);
    assert!(got.contains(&("mix.taken.jsonl".to_owned(), b"changed here".to_vec())));
    // One the library refused is tried again.
    std::fs::write(dir.join("mix.follow.jsonl"), b"{\"at\": 0}\n{\"at\": 1}\n").unwrap();
    let mut refuse = |_: &str, _: Option<&[u8]>, _: From| -> Got { Err("away".into()) };
    assert_eq!(send(&mut puts, &dir, &mut refuse).unwrap_err(), "away");
    let mut n = 0;
    let mut count = |_: &str, _: Option<&[u8]>, _: From| -> Got {
        n += 1;
        Ok(None)
    };
    assert_eq!(send(&mut puts, &dir, &mut count).unwrap(), 1);
    assert_eq!(n, 1);
    // One taken away here (kept on this machine only now, or deleted) is taken out
    // of the library's copy, once; never when the recording's folder itself is gone.
    std::fs::remove_file(dir.join("mix.taken.jsonl")).unwrap();
    let mut out: Vec<(String, bool)> = Vec::new();
    let mut note = |f: &str, b: Option<&[u8]>, _: From| -> Got {
        out.push((f.to_owned(), b.is_none()));
        Ok(None)
    };
    assert_eq!(
        send(&mut puts, &dir, &mut note).unwrap(),
        0,
        "no manifest here"
    );
    std::fs::write(dir.join(recording::SESSION), b"{}").unwrap();
    assert_eq!(send(&mut puts, &dir, &mut note).unwrap(), 1);
    assert_eq!(send(&mut puts, &dir, &mut note).unwrap(), 0);
    assert_eq!(out, [("mix.taken.jsonl".to_owned(), true)]);
    // One the library lists no more is removed here as it was last sent, and nothing
    // is sent for it; one changed here since is kept and sent again.
    let mut count = |_: &str, _: Option<&[u8]>, _: From| -> Got { Ok(None) };
    std::fs::write(dir.join("mix.kept.jsonl"), b"sent").unwrap();
    assert_eq!(send(&mut puts, &dir, &mut count).unwrap(), 1);
    std::fs::write(dir.join("mix.follow.jsonl.bak"), b"old").unwrap();
    std::fs::write(dir.join("mix.kept.jsonl"), b"changed since, longer").unwrap();
    puts.dropped(
        &dir,
        &["mix.follow.jsonl".to_owned(), "mix.kept.jsonl".to_owned()],
    );
    assert!(!dir.join("mix.follow.jsonl").exists());
    assert!(!dir.join("mix.follow.jsonl.bak").exists());
    assert!(dir.join("mix.kept.jsonl").is_file());
    let mut back: Vec<(String, bool)> = Vec::new();
    let mut note = |f: &str, b: Option<&[u8]>, _: From| -> Got {
        back.push((f.to_owned(), b.is_none()));
        Ok(None)
    };
    assert_eq!(send(&mut puts, &dir, &mut note).unwrap(), 1);
    assert_eq!(back, [("mix.kept.jsonl".to_owned(), false)]);
}

/// An edit list stored in the library travels as a mix version does: taken with its
/// history, kept here once here, dropped here when the library has it no more. Its
/// lock is never taken.
#[test]
fn edit_lists_and_their_histories_are_taken_but_never_a_lock() {
    let d = idn_common::testing::TempDir::new("idn-node-mirror-edits");
    let src = Shared::default();
    src.put("01 Vox.wav", &wav(480, 480, 1), 1);
    src.put(recording::SESSION, &session(&["01 Vox.wav"]), 1);
    src.put("edit.cut.json", b"{\"edit\": \"cut\"}", 1);
    src.put("edit.cut.undo.jsonl", b"{\"rev\": 1}\n", 1);
    // (A source that lists one: a desk there has the list open.)
    src.put("edit.cut.lock", b"", 1);
    src.finish();
    let dir = d.join("Sunday");
    let mut m = mirror(&dir, &src);
    m.begin().unwrap();
    settle(&mut m);
    assert!(m.whole());
    assert_eq!(
        std::fs::read(dir.join("edit.cut.json")).unwrap(),
        b"{\"edit\": \"cut\"}"
    );
    assert_eq!(
        std::fs::read(dir.join("edit.cut.undo.jsonl")).unwrap(),
        b"{\"rev\": 1}\n"
    );
    assert!(!dir.join("edit.cut.lock").exists());
    assert!(!src.reads().iter().any(|(f, _, _)| f.ends_with(".lock")));
    let (listed, taken) = m.desk_files_listed();
    assert_eq!(listed, ["edit.cut.json", "edit.cut.undo.jsonl"]);
    assert_eq!(taken, listed);
    let p = &m.progress;
    assert_eq!(
        p.done.load(Ordering::Relaxed),
        p.size.load(Ordering::Relaxed)
    );
    let mut puts = Puts::resume(&dir, &listed, &taken);
    // Changed at the library from another machine: the one here is kept.
    src.put("edit.cut.json", b"{\"edit\": \"cut\", \"theirs\": true}", 2);
    m.look_now();
    m.step().unwrap();
    assert_eq!(
        std::fs::read(dir.join("edit.cut.json")).unwrap(),
        b"{\"edit\": \"cut\"}"
    );
    // A new one stored there is taken.
    src.put("edit.radio.json", b"{\"edit\": \"radio\"}", 2);
    m.look_now();
    m.step().unwrap();
    assert!(dir.join("edit.radio.json").is_file());
    // Taken out of the library with its history: gone here too, nothing sent for it.
    // The lock of the desk here is left alone.
    std::fs::write(dir.join("edit.cut.lock"), b"").unwrap();
    {
        let mut f = src.0.lock().unwrap();
        f.files.remove("edit.cut.json");
        f.files.remove("edit.cut.undo.jsonl");
    }
    m.look_now();
    m.step().unwrap();
    let dropped = m.take_dropped();
    assert_eq!(dropped, ["edit.cut.json", "edit.cut.undo.jsonl"]);
    puts.dropped(&dir, &dropped);
    assert!(!dir.join("edit.cut.json").exists());
    assert!(!dir.join("edit.cut.undo.jsonl").exists());
    assert!(dir.join("edit.cut.lock").is_file());
    let mut sent: Vec<String> = Vec::new();
    let mut note = |f: &str, b: Option<&[u8]>, _: From| -> Got {
        sent.push(format!("{f} {}", b.is_some()));
        Ok(None)
    };
    send(&mut puts, &dir, &mut note).unwrap();
    assert!(!sent.iter().any(|s| s.starts_with("edit.cut")), "{sent:?}");
    assert!(m.whole());
}

/// An edit list's history over what a recording takes goes as its newest steps; a
/// mix version, or a history that fits, as it is.
#[test]
fn a_history_too_long_is_sent_as_its_newest_steps() {
    use idn_mixer::record::edit::history::{Delta, History, Step};
    let d = idn_common::testing::TempDir::new("idn-node-mirror-edit-long");
    let mut h = History::new(100);
    let long = "x".repeat(1 << 20);
    for i in 0..20 {
        h.push(Step::new(
            &format!("{i} {long}"),
            1,
            Delta::default(),
            Vec::new(),
        ));
    }
    h.save(d.path(), "cut").unwrap();
    let file = "edit.cut.undo.jsonl";
    let bytes = std::fs::read(d.path().join(file)).unwrap();
    assert!(bytes.len() as u64 > recording::PUT_MAX);
    let sent = fitting(file, bytes.clone());
    assert!(recording::put_ok(file, sent.len() as u64).is_ok());
    let got = History::parse(&String::from_utf8(sent).unwrap(), 100).json();
    let steps = got["steps"].as_array().unwrap();
    assert!((10..20).contains(&steps.len()), "{} steps", steps.len());
    assert!(
        steps.last().unwrap()["description"]
            .as_str()
            .unwrap()
            .starts_with("19 ")
    );
    assert_eq!(got["position"], steps.len());
    // Another file of that size is not touched (and is refused as before).
    assert_eq!(fitting("mix.big.jsonl", bytes.clone()).len(), bytes.len());
    assert_eq!(fitting(file, b"short".to_vec()), b"short");
}

/// An edit list made or changed on the mirror, and its history, go back to the
/// library; one deleted here is taken out there; a lock never goes.
#[test]
fn edit_lists_made_changed_or_deleted_here_go_back() {
    let d = idn_common::testing::TempDir::new("idn-node-mirror-edit-puts");
    let dir = d.join("Sunday");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(recording::SESSION), b"{}").unwrap();
    std::fs::write(dir.join("edit.taken.json"), b"from the library").unwrap();
    std::fs::write(dir.join("edit.taken.undo.jsonl"), b"its history").unwrap();
    let mut puts = Puts::new(&dir);
    let mut got: Vec<(String, Option<Vec<u8>>)> = Vec::new();
    let mut put = |f: &str, b: Option<&[u8]>, _: From| -> Got {
        got.push((f.to_owned(), b.map(<[u8]>::to_vec)));
        Ok(None)
    };
    assert_eq!(send(&mut puts, &dir, &mut put).unwrap(), 0);
    // Made here, open on the desk here (its lock beside it): the list and its history
    // sent, the lock not.
    std::fs::write(dir.join("edit.mine.json"), b"{\"rev\": 1}").unwrap();
    std::fs::write(dir.join("edit.mine.undo.jsonl"), b"step 1\n").unwrap();
    std::fs::write(dir.join("edit.mine.lock"), b"").unwrap();
    assert_eq!(send(&mut puts, &dir, &mut put).unwrap(), 2);
    assert_eq!(send(&mut puts, &dir, &mut put).unwrap(), 0);
    // Changed here: sent again.
    std::fs::write(dir.join("edit.mine.json"), b"{\"rev\": 22}").unwrap();
    std::fs::write(dir.join("edit.mine.undo.jsonl"), b"step 1\nstep 2\n").unwrap();
    assert_eq!(send(&mut puts, &dir, &mut put).unwrap(), 2);
    // Deleted here with its history: taken out of the library's copy, once.
    std::fs::remove_file(dir.join("edit.taken.json")).unwrap();
    std::fs::remove_file(dir.join("edit.taken.undo.jsonl")).unwrap();
    assert_eq!(send(&mut puts, &dir, &mut put).unwrap(), 2);
    assert_eq!(send(&mut puts, &dir, &mut put).unwrap(), 0);
    let mut names: Vec<String> = got
        .iter()
        .map(|(f, b)| format!("{f} {}", b.is_some()))
        .collect();
    names.sort();
    assert_eq!(
        names,
        [
            "edit.mine.json true",
            "edit.mine.json true",
            "edit.mine.undo.jsonl true",
            "edit.mine.undo.jsonl true",
            "edit.taken.json false",
            "edit.taken.undo.jsonl false",
        ]
    );
    assert!(got.contains(&("edit.mine.json".to_owned(), Some(b"{\"rev\": 22}".to_vec()))));
    assert!(!got.iter().any(|(f, _)| f.ends_with(".lock")));
}

#[test]
fn what_a_file_is_to_the_mirror() {
    assert_eq!(kind_of("01 Vox.wav"), Some(Kind::Track));
    assert_eq!(kind_of("02 Keys part 2.WAV"), Some(Kind::Track));
    assert_eq!(kind_of("01 Vox.peaks"), Some(Kind::Waveform));
    for small in [
        "session.json",
        "desk.json",
        "markers.json",
        "moves.jsonl",
        "mix.a.jsonl",
        "edit.a.json",
        "edit.a.undo.jsonl",
    ] {
        assert_eq!(kind_of(small), Some(Kind::Small), "{small}");
    }
    // An edit list's lock is its machine's own: never taken.
    assert_eq!(kind_of("edit.a.lock"), None);
}
/// The library as a test's put sees it: a file put as made from another copy than
/// the one it has is refused, as the library refuses it; the copy it has from then.
fn library_put(src: &Shared, f: &str, b: Option<&[u8]>, from: From, at: u64) -> Got {
    let mut l = src.0.lock().unwrap();
    let has = l.files.get(f).map(|(b, t)| (b.len() as u64, *t));
    if from.is_some_and(|was| was != has) {
        return Err(format!("{f}: {}", recording::CHANGED_SINCE));
    }
    match b {
        Some(b) => {
            l.files.insert(f.to_owned(), (b.to_vec(), at));
            Ok(Some((b.len() as u64, at)))
        }
        None => {
            l.files.remove(f);
            Ok(None)
        }
    }
}

/// The library's copy of a file, as a test's look sees it.
fn library_look(src: &Shared, f: &str) -> Result<Option<TheirCopy>, String> {
    let l = src.0.lock().unwrap();
    Ok(l.files
        .get(f)
        .map(|(b, t)| ((b.len() as u64, *t), b.clone())))
}

/// One pass as the Node makes it: a step, what the library dropped and what was
/// taken from it noted, then the lists that may follow the library said.
fn pass(m: &mut Mirror<Shared>, puts: &mut Puts, dir: &Path, open: &[String]) {
    m.look_now();
    m.step().unwrap();
    puts.dropped(dir, &m.take_dropped());
    for (f, copy) in m.take_fetched() {
        puts.fetched(dir, &f, copy);
    }
    m.keep_only(puts.busy(dir, open));
}

/// An edit list here follows the library's copy while nothing of it is this
/// machine's own: not open here, not changed here. One open here is left alone;
/// one open on another machine is not sent.
#[test]
fn an_edit_list_follows_the_library_unless_it_is_in_use_here() {
    let d = idn_common::testing::TempDir::new("idn-node-mirror-edit-follow");
    let src = Shared::default();
    src.put("01 Vox.wav", &wav(480, 480, 1), 1);
    src.put(recording::SESSION, &session(&["01 Vox.wav"]), 1);
    src.put("edit.cut.json", b"one", 1);
    src.finish();
    let dir = d.join("Sunday");
    let mut m = mirror(&dir, &src);
    m.begin().unwrap();
    settle(&mut m);
    let (listed, taken) = m.desk_files_listed();
    let mut puts = Puts::resume(&dir, &listed, &taken);
    let none: [String; 0] = [];
    let cut = ["cut".to_owned()];
    pass(&mut m, &mut puts, &dir, &none);
    let mut look = |f: &str| library_look(&src, f);
    let mut sent: Vec<String> = Vec::new();
    let mut put = |f: &str, b: Option<&[u8]>, from: From| -> Got {
        sent.push(f.to_owned());
        library_put(&src, f, b, from, 50)
    };
    // Changed at the library from another machine: taken, and not sent back.
    src.put("edit.cut.json", b"two, theirs", 2);
    pass(&mut m, &mut puts, &dir, &none);
    pass(&mut m, &mut puts, &dir, &none);
    assert_eq!(
        std::fs::read(dir.join("edit.cut.json")).unwrap(),
        b"two, theirs"
    );
    let all = BTreeSet::new();
    assert_eq!(
        puts.send(&dir, &none, &all, &mut put, &mut look).unwrap(),
        Sent::default()
    );
    // Open here: the library's change is not taken while it is.
    pass(&mut m, &mut puts, &dir, &cut);
    src.put("edit.cut.json", b"three, theirs", 3);
    pass(&mut m, &mut puts, &dir, &cut);
    assert_eq!(
        std::fs::read(dir.join("edit.cut.json")).unwrap(),
        b"two, theirs"
    );
    // Closed again, nothing changed here: taken.
    pass(&mut m, &mut puts, &dir, &none);
    pass(&mut m, &mut puts, &dir, &none);
    assert_eq!(
        std::fs::read(dir.join("edit.cut.json")).unwrap(),
        b"three, theirs"
    );
    // Changed here while it is open on another machine: not sent, until it is let
    // go there.
    std::fs::write(dir.join("edit.cut.json"), b"four, changed here").unwrap();
    let theirs: BTreeSet<String> = cut.iter().cloned().collect();
    assert_eq!(
        puts.send(&dir, &none, &theirs, &mut put, &mut look)
            .unwrap()
            .files,
        0
    );
    assert_eq!(src.bytes("edit.cut.json"), b"three, theirs");
    assert_eq!(
        puts.send(&dir, &none, &all, &mut put, &mut look)
            .unwrap()
            .files,
        1
    );
    assert_eq!(src.bytes("edit.cut.json"), b"four, changed here");
    // The copy sent is in step: not taken back, not sent again; what was sent and
    // the library's copy are known to a later mirror in this folder.
    pass(&mut m, &mut puts, &dir, &none);
    pass(&mut m, &mut puts, &dir, &none);
    assert_eq!(
        puts.send(&dir, &none, &all, &mut put, &mut look)
            .unwrap()
            .files,
        0
    );
    let later = Puts::resume(&dir, &["edit.cut.json".to_owned()], &[]);
    assert_eq!(later.from("edit.cut.json"), Some(Some((18, 50))));
    assert_eq!(later.from("edit.new.json"), Some(None));
    assert_eq!(later.from("mix.radio.jsonl"), None);
    assert_eq!(sent, ["edit.cut.json"]);
}

/// An edit list deleted here just before the mirror ended, the library not yet told:
/// the next mirror in the folder doesn't take it back from the library, and tells
/// the library, which drops it.
#[test]
fn a_list_deleted_just_before_the_mirror_ended_stays_deleted() {
    let d = idn_common::testing::TempDir::new("idn-node-mirror-edit-deleted");
    let src = Shared::default();
    src.put("01 Vox.wav", &wav(480, 480, 1), 1);
    src.put(recording::SESSION, &session(&["01 Vox.wav"]), 1);
    src.put("edit.cut.json", b"one", 1);
    src.put("edit.keep.json", b"kept", 1);
    src.finish();
    let dir = d.join("Sunday");
    let none: [String; 0] = [];
    {
        let mut m = mirror(&dir, &src);
        m.begin().unwrap();
        settle(&mut m);
        let (listed, taken) = m.desk_files_listed();
        let mut puts = Puts::resume(&dir, &listed, &taken);
        pass(&mut m, &mut puts, &dir, &none);
    }
    // Deleted by the desk; the Node ends before its next send.
    std::fs::remove_file(dir.join("edit.cut.json")).unwrap();
    assert_eq!(Puts::taken_away(&dir), ["edit.cut.json"]);
    let mut m = mirror(&dir, &src);
    m.had_here(Puts::taken_away(&dir));
    m.begin().unwrap();
    settle(&mut m);
    assert!(!dir.join("edit.cut.json").exists());
    let (listed, taken) = m.desk_files_listed();
    let mut puts = Puts::resume(&dir, &listed, &taken);
    pass(&mut m, &mut puts, &dir, &none);
    assert!(!dir.join("edit.cut.json").exists());
    let mut look = |f: &str| library_look(&src, f);
    let mut put =
        |f: &str, b: Option<&[u8]>, from: From| -> Got { library_put(&src, f, b, from, 70) };
    let all = BTreeSet::new();
    assert_eq!(
        puts.send(&dir, &none, &all, &mut put, &mut look)
            .unwrap()
            .files,
        1
    );
    assert!(!src.0.lock().unwrap().files.contains_key("edit.cut.json"));
    // Told: nothing more to say, and the other list untouched.
    pass(&mut m, &mut puts, &dir, &none);
    assert!(Puts::taken_away(&dir).is_empty());
    assert!(!dir.join("edit.cut.json").exists());
    assert_eq!(std::fs::read(dir.join("edit.keep.json")).unwrap(), b"kept");
    assert_eq!(src.bytes("edit.keep.json"), b"kept");
}

/// An edit list changed here and in the library both: this machine's is not written
/// over the library's, and not lost. It is kept under a new name once closed here,
/// the library's taken under the old.
#[test]
fn an_edit_list_changed_here_and_there_is_kept_twice() {
    let d = idn_common::testing::TempDir::new("idn-node-mirror-edit-twice");
    let src = Shared::default();
    src.put("01 Vox.wav", &wav(480, 480, 1), 1);
    src.put(recording::SESSION, &session(&["01 Vox.wav"]), 1);
    src.put("edit.cut.json", b"one", 1);
    src.put("edit.cut.undo.jsonl", b"{\"rev\": 1}\n", 1);
    src.finish();
    let dir = d.join("Sunday");
    let mut m = mirror(&dir, &src);
    m.begin().unwrap();
    settle(&mut m);
    let (listed, taken) = m.desk_files_listed();
    let mut puts = Puts::resume(&dir, &listed, &taken);
    let none: [String; 0] = [];
    let cut = ["cut".to_owned()];
    let all = BTreeSet::new();
    pass(&mut m, &mut puts, &dir, &cut);
    let mut look = |f: &str| library_look(&src, f);
    let mut put =
        |f: &str, b: Option<&[u8]>, from: From| -> Got { library_put(&src, f, b, from, 60) };
    // Changed here (the list open, the library not reached) and at the library.
    std::fs::write(dir.join("edit.cut.json"), b"mine, changed here").unwrap();
    src.put("edit.cut.json", b"theirs", 2);
    pass(&mut m, &mut puts, &dir, &cut);
    // Still open here: refused, nothing renamed under the desk.
    let e = puts
        .send(&dir, &cut, &all, &mut put, &mut look)
        .unwrap_err();
    assert!(e.contains(recording::CHANGED_SINCE), "{e}");
    assert_eq!(src.bytes("edit.cut.json"), b"theirs");
    assert!(dir.join("edit.cut.json").is_file());
    // Closed: kept as a list of its own with its history, and sent as one.
    pass(&mut m, &mut puts, &dir, &none);
    let sent = puts.send(&dir, &none, &all, &mut put, &mut look).unwrap();
    assert_eq!(sent.aside, [("cut".to_owned(), "cut-kept".to_owned())]);
    assert_eq!(
        std::fs::read(dir.join("edit.cut-kept.json")).unwrap(),
        b"mine, changed here"
    );
    assert!(dir.join("edit.cut-kept.undo.jsonl").is_file());
    assert!(!dir.join("edit.cut.json").exists());
    assert_eq!(src.bytes("edit.cut.json"), b"theirs", "never taken out");
    pass(&mut m, &mut puts, &dir, &none);
    pass(&mut m, &mut puts, &dir, &none);
    assert_eq!(std::fs::read(dir.join("edit.cut.json")).unwrap(), b"theirs");
    assert_eq!(
        puts.send(&dir, &none, &all, &mut put, &mut look)
            .unwrap()
            .files,
        2
    );
    assert_eq!(src.bytes("edit.cut-kept.json"), b"mine, changed here");
    assert_eq!(src.bytes("edit.cut.json"), b"theirs");
    assert_eq!(
        puts.send(&dir, &none, &all, &mut put, &mut look).unwrap(),
        Sent::default()
    );
    // The names for a copy kept: the next free one, never over a list's longest.
    assert_eq!(aside_name("cut", 2), "cut-kept2");
    assert_eq!(aside_name(&"a".repeat(40), 1).len(), 40);
    // One taken away here that the library changed since stays in the library.
    std::fs::remove_file(dir.join("edit.cut.json")).unwrap();
    src.put("edit.cut.json", b"theirs, again", 3);
    puts.send(&dir, &none, &all, &mut put, &mut look).unwrap();
    assert_eq!(src.bytes("edit.cut.json"), b"theirs, again");
    pass(&mut m, &mut puts, &dir, &none);
    pass(&mut m, &mut puts, &dir, &none);
    assert_eq!(
        std::fs::read(dir.join("edit.cut.json")).unwrap(),
        b"theirs, again"
    );
}

/// An edit list the library took though its answer never came (its machine stopped
/// answering just then): what is changed here after that is made from that copy, and
/// replaces it, also when sent after the desk ended. No second list is made of it. A copy
/// another machine put there meanwhile is still a change: both are kept.
#[test]
fn a_list_the_library_took_without_an_answer_is_not_a_change_there() {
    let d = idn_common::testing::TempDir::new("idn-node-mirror-edit-unanswered");
    let src = Shared::default();
    let dir = d.join("Sunday");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(recording::SESSION), b"{}").unwrap();
    let none: [String; 0] = [];
    let open = ["cut".to_owned(), "radio".to_owned()];
    let all = BTreeSet::new();
    let files = ["edit.cut.json", "edit.radio.json"];
    let mut look = |f: &str| library_look(&src, f);
    let mut puts = Puts::new(&dir);
    // Two lists made here: both reach the library, neither answer comes back.
    for f in files {
        std::fs::write(dir.join(f), b"empty").unwrap();
    }
    let mut unanswered = |f: &str, b: Option<&[u8]>, from: From| -> Got {
        library_put(&src, f, b, from, 10)?;
        Err("no answer in time".into())
    };
    puts.send(&dir, &open, &all, &mut unanswered, &mut look)
        .unwrap_err();
    assert_eq!(src.bytes("edit.cut.json"), b"empty");
    // Changed here, the library away: nothing arrives.
    for f in files {
        std::fs::write(dir.join(f), b"empty, then a split").unwrap();
    }
    let mut away = |_: &str, _: Option<&[u8]>, _: From| -> Got { Err("away".into()) };
    puts.send(&dir, &open, &all, &mut away, &mut look)
        .unwrap_err();
    // One of them changed at the library by another machine meanwhile.
    src.put("edit.radio.json", b"theirs", 20);
    // The desk ended, the library back: gone on from what the folder keeps.
    let mut puts = Puts::begun(&dir).unwrap();
    let mut put =
        |f: &str, b: Option<&[u8]>, from: From| -> Got { library_put(&src, f, b, from, 30) };
    // While what the library has can't be asked for, nothing is set aside.
    let mut blind = |_: &str| -> Result<Option<TheirCopy>, String> { Err("no look".into()) };
    let e = puts
        .send(&dir, &none, &all, &mut put, &mut blind)
        .unwrap_err();
    assert_eq!(e, "no look");
    assert!(files.iter().all(|f| dir.join(f).is_file()));
    let sent = puts.send(&dir, &none, &all, &mut put, &mut look).unwrap();
    assert_eq!(sent.files, 1);
    assert_eq!(sent.aside, [("radio".to_owned(), "radio-kept".to_owned())]);
    assert_eq!(src.bytes("edit.cut.json"), b"empty, then a split");
    assert!(!dir.join("edit.cut-kept.json").exists());
    assert_eq!(src.bytes("edit.radio.json"), b"theirs");
    // The one set aside goes as a list of its own; then all is in step.
    let sent = puts.send(&dir, &none, &all, &mut put, &mut look).unwrap();
    assert_eq!(sent.files, 1);
    assert_eq!(src.bytes("edit.radio-kept.json"), b"empty, then a split");
    assert!(Puts::unsent(&dir).is_empty());
    assert_eq!(puts.from("edit.cut.json"), Some(Some((19, 30))));
}

/// Work kept without its recording's sound: the next mirror of the recording takes the
/// sound again and sends the work.
#[test]
fn work_kept_without_the_sound_goes_with_the_next_mirror() {
    use super::super::kept::{Item, make_room};
    let d = idn_common::testing::TempDir::new("idn-node-mirror-kept");
    let src = Shared::default();
    let vox = wav(480, 480, 1);
    src.put("01 Vox.wav", &vox, 1);
    src.put(recording::SESSION, &session(&["01 Vox.wav"]), 1);
    src.put("mix.radio.jsonl", b"theirs", 1);
    src.finish();
    let item = |id: &str, name: &str| Item {
        id: id.into(),
        name: name.into(),
    };
    let mut away = |_: &Path, _: &str| -> Result<(), String> { Err("away".into()) };
    let (sunday, monday) = (item("a", "Sunday"), item("b", "Monday"));
    let (dir, _) = make_room(&d, &sunday, &mut away, &|_| {}).unwrap();
    {
        let mut m = mirror(&dir, &src);
        m.begin().unwrap();
        settle(&mut m);
        let (listed, taken) = m.desk_files_listed();
        Puts::resume(&dir, &listed, &taken);
    }
    // Made with the library away, then another recording opened.
    std::fs::write(dir.join("mix.mine.jsonl"), b"made here").unwrap();
    let (_, left) = make_room(&d, &monday, &mut away, &|_| {}).unwrap();
    assert_eq!(left[0].files, ["mix.mine.jsonl"]);
    assert!(!dir.join("01 Vox.wav").exists());
    // The first one again.
    let (again, left) = make_room(&d, &sunday, &mut away, &|_| {}).unwrap();
    assert!(again == dir && left.is_empty());
    let mut m = mirror(&dir, &src);
    m.had_here(Puts::taken_away(&dir));
    m.begin().unwrap();
    settle(&mut m);
    assert!(m.whole());
    assert_eq!(std::fs::read(dir.join("01 Vox.wav")).unwrap(), vox);
    let (listed, taken) = m.desk_files_listed();
    let mut puts = Puts::resume(&dir, &listed, &taken);
    let mut sent = Vec::new();
    let mut note = |f: &str, b: Option<&[u8]>, _: From| -> Got {
        sent.push((f.to_owned(), b.unwrap().to_vec()));
        Ok(None)
    };
    assert_eq!(send(&mut puts, &dir, &mut note).unwrap(), 1);
    assert_eq!(sent, [("mix.mine.jsonl".to_owned(), b"made here".to_vec())]);
    assert!(Puts::unsent(&dir).is_empty());
}

/// What a mirror reads of the start of every WAV it may meet: where its sound starts, a
/// frame's bytes and its rate.
#[test]
fn the_layout_of_odd_wavs() {
    let want = [
        ("as written", Some((58, 4, 48_000))),
        ("not brought up to date", Some((58, 4, 48_000))),
        ("no size known", Some((58, 4, 48_000))),
        ("cut short", Some((58, 4, 48_000))),
        ("header behind its sound", Some((58, 4, 48_000))),
        ("markers after its sound", Some((58, 4, 48_000))),
        ("chunks before its sound", Some((68, 4, 44_100))),
        ("an extensible format", Some((68, 3, 48_000))),
        ("sixty-four chunks first", Some((556, 2, 48_000))),
        ("its sound past 64 KB", None),
        ("a long format", Some((2028, 2, 48_000))),
        ("8-bit samples", Some((44, 1, 48_000))),
        ("no channels", Some((44, 2, 48_000))),
        ("no rate", None),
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
        let got = wav_layout(&bytes[..bytes.len().min(HEAD as usize)]);
        assert_eq!(got.map(|w| (w.data_at, w.frame, w.rate)), want, "{name}");
    }
}
