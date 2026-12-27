use super::job::Passes;
use super::*;
use crate::whisper::{PassParams, Segment};
use crate::{EngineConfig, RATE, STOPPED};
use idn_voice_audio::transcribe::AUTO;
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// A whisper stand-in: each pass reads the second it starts at from the sound (each
/// second of the test's sound holds its own number) and says one segment every four
/// seconds of what it was given, the last one running to the window's end.
struct Fake {
    /// Passes before it "ends" (an error as a dead worker gives); none: never.
    dies_after: Option<u32>,
    passes: u32,
    /// Held while set: each pass waits for it (a job kept under way).
    gate: Arc<(Mutex<bool>, Condvar)>,
    /// The languages it was asked for, in order.
    asked: Arc<Mutex<Vec<String>>>,
}

impl Passes for Fake {
    fn run_pass(
        &mut self,
        p: &PassParams,
        audio: &[f32],
        stop: &Arc<AtomicBool>,
    ) -> Result<Vec<Segment>, String> {
        {
            let (held, cv) = &*self.gate;
            let mut g = held.lock_ok();
            while *g {
                if stop.load(Ordering::Relaxed) {
                    return Err(STOPPED.to_owned());
                }
                g = cv
                    .wait_timeout(g, Duration::from_millis(10))
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
        }
        self.asked.lock_ok().push(p.lang.clone());
        self.passes += 1;
        if self.dies_after.is_some_and(|n| self.passes > n) {
            return Err("it ended (killed)".to_owned());
        }
        let r = RATE as usize;
        let len_ms = (audio.len() * 1000 / r) as i64;
        let mut out = Vec::new();
        let mut start = 0i64;
        while start < len_ms {
            let end = (start + 4000).min(len_ms);
            let i = (start as usize * r / 1000 + r / 2).min(audio.len() - 1);
            // (Each second is 0.1 + its number / 1000: the number read back.)
            let second = ((audio[i] - 0.1) * 1000.0).round() as i64;
            out.push(Segment {
                text: format!(" s{second}"),
                probs: vec![0.9; 4],
                start_ms: start,
                end_ms: end,
                lang: if p.lang == AUTO {
                    "es".to_owned()
                } else {
                    String::new()
                },
                ..Default::default()
            });
            start = end;
        }
        Ok(out)
    }
}

/// `secs` seconds at 16 kHz, each second holding its own number (0.1 + n / 1000).
fn numbered(secs: usize) -> Vec<f32> {
    (0..secs * RATE as usize)
        .map(|i| 0.1 + (i / RATE as usize) as f32 / 1000.0)
        .collect()
}

struct Rig {
    t: Transcriber,
    gate: Arc<(Mutex<bool>, Condvar)>,
    asked: Arc<Mutex<Vec<String>>>,
    _dir: idn_common::testing::TempDir,
}

/// A transcriber with fake models `base.en` and `small` installed and `fake` as
/// whisper (its job's first model load dies after `dies_after` passes).
fn rig(window_s: u64, queue: usize, dies_after: Option<u32>) -> Rig {
    let dir = idn_common::testing::TempDir::new("captions-transcribe");
    for m in ["base.en", "small"] {
        std::fs::write(dir.join(model_file(m).unwrap()), b"fake").unwrap();
    }
    let mut cfg = TranscribeConfig::new(dir.to_path_buf());
    cfg.window = Duration::from_secs(window_s);
    cfg.queue = queue;
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let asked = Arc::new(Mutex::new(Vec::new()));
    let loads = Arc::new(AtomicU64::new(0));
    let (g, a) = (gate.clone(), asked.clone());
    let loader: Loader = Arc::new(
        move |_: &str,
              _: &Path,
              _: &EngineConfig,
              _: &AtomicBool|
              -> Result<Box<dyn Passes>, String> {
            let first = loads.fetch_add(1, Ordering::Relaxed) == 0;
            Ok(Box::new(Fake {
                dies_after: dies_after.filter(|_| first),
                passes: 0,
                gate: g.clone(),
                asked: a.clone(),
            }))
        },
    );
    Rig {
        t: Transcriber::start_with(cfg, loader).unwrap(),
        gate,
        asked,
        _dir: dir,
    }
}

fn hold(gate: &Arc<(Mutex<bool>, Condvar)>, on: bool) {
    *gate.0.lock_ok() = on;
    gate.1.notify_all();
}

/// A job submitted: its number and where its result comes.
fn ask(
    t: &Transcriber,
    lang: &str,
    secs: usize,
    rate: u32,
) -> (u64, mpsc::Receiver<Result<Transcript, String>>) {
    let (tx, rx) = mpsc::channel();
    let samples = numbered(secs);
    let data = if rate == RATE {
        samples
    } else {
        // (The same seconds at `rate`: each sample repeated.)
        let k = (rate / RATE) as usize;
        samples
            .iter()
            .flat_map(|x| std::iter::repeat_n(*x, k))
            .collect()
    };
    let id = t
        .submit(
            Request {
                language: lang.into(),
                label: format!("{secs} s"),
                duration_ms: Some(secs as u64 * 1000),
                ..Default::default()
            },
            Box::new(move || Ok(Box::new(Samples::new(rate, data)) as Box<dyn Pcm>)),
            None,
            Box::new(move |r| {
                let _ = tx.send(r);
            }),
        )
        .unwrap();
    (id, rx)
}

fn result(rx: &mpsc::Receiver<Result<Transcript, String>>) -> Result<Transcript, String> {
    rx.recv_timeout(Duration::from_secs(20)).expect("a result")
}

/// A long sound is heard a window at a time; a segment cut by a window's end is heard
/// again whole from the next window's start, so each segment's time is right in the
/// whole sound, none twice, none missing.
#[test]
fn long_sound_is_heard_in_windows_with_times_from_its_start() {
    let r = rig(10, 16, None);
    // 25 s at 48 kHz: windows of 10 s.
    let (_, rx) = ask(&r.t, "en", 25, 48_000);
    let t = result(&rx).unwrap();
    assert_eq!((t.language.as_str(), t.model.as_str()), ("en", "base.en"));
    assert_eq!(t.duration_ms, 25_000);
    let got: Vec<(u64, u64, &str)> = t
        .segments
        .iter()
        .map(|s| (s.start_ms, s.end_ms, s.text.as_str()))
        .collect();
    // Windows [0, 10): s0, s4 kept, s8 cut → [8, 18): s8, s12, s16 cut → [16, 25):
    // s16, s20, s24 (the end).
    assert_eq!(
        got,
        [
            (0, 4000, "s0"),
            (4000, 8000, "s4"),
            (8000, 12_000, "s8"),
            (12_000, 16_000, "s12"),
            (16_000, 20_000, "s16"),
            (20_000, 24_000, "s20"),
            (24_000, 25_000, "s24"),
        ]
    );
    assert_eq!(t.text, "s0 s4 s8 s12 s16 s20 s24");
    // A short sound is one window; quiet is not passed at all.
    let (_, rx) = ask(&r.t, "en", 2, RATE);
    assert_eq!(result(&rx).unwrap().text, "s0");
    let before = r.asked.lock_ok().len();
    let (tx, rx) = mpsc::channel();
    r.t.submit(
        Request {
            language: "en".into(),
            ..Default::default()
        },
        Box::new(
            || Ok(Box::new(Samples::new(RATE, vec![0.0; 40 * RATE as usize])) as Box<dyn Pcm>),
        ),
        None,
        Box::new(move |r| {
            let _ = tx.send(r);
        }),
    )
    .unwrap();
    let quiet = result(&rx).unwrap();
    assert!(quiet.text.is_empty() && quiet.segments.is_empty());
    assert_eq!(quiet.duration_ms, 40_000);
    assert_eq!(r.asked.lock_ok().len(), before);
}

/// A part whisper starts in the quiet before its first word starts at that word: a
/// caption made of it comes up with the speech, not seconds before.
#[test]
fn a_part_starts_at_its_sound_not_in_the_quiet_before() {
    let r = rig(10, 16, None);
    // 6 s of quiet, then 4 s of sound: one window, the fake's parts every 4 s.
    let mut data = numbered(10);
    data[..6 * RATE as usize].fill(0.0);
    let (tx, rx) = mpsc::channel();
    r.t.submit(
        Request {
            language: "en".into(),
            ..Default::default()
        },
        Box::new(move || Ok(Box::new(Samples::new(RATE, data)) as Box<dyn Pcm>)),
        None,
        Box::new(move |r| {
            let _ = tx.send(r);
        }),
    )
    .unwrap();
    let t = result(&rx).unwrap();
    let part = |end: u64| {
        t.segments
            .iter()
            .find(|s| s.end_ms == end)
            .map(|s| s.start_ms)
    };
    // The part said from 4 s has its sound from 6 s; the one from 8 s is all sound.
    assert_eq!(part(8000), Some(5800), "{:?}", t.segments);
    assert_eq!(part(10_000), Some(8000));
}

/// `auto` is passed as asked until whisper says what it heard; then the rest is passed
/// in that language, and the transcript says it.
#[test]
fn auto_takes_the_language_whisper_heard() {
    let r = rig(10, 16, None);
    let (_, rx) = ask(&r.t, "auto", 15, RATE);
    let t = result(&rx).unwrap();
    // (`auto` takes a model that hears every language.)
    assert_eq!((t.language.as_str(), t.model.as_str()), ("es", "small"));
    assert_eq!(*r.asked.lock_ok(), ["auto", "es"]);
}

/// A language or model not installed is refused at once, saying what is; `auto` with
/// only English-only models is English.
#[test]
fn languages_and_models_not_installed_are_refused_with_what_is() {
    let dir = Path::new("/models");
    let m = |name: &str| InstalledModel {
        name: name.into(),
        english_only: name.ends_with(".en"),
        bytes: 1,
    };
    let english = [m("base.en")];
    assert_eq!(
        resolve_in(&english, None, dir, " EN ", None).unwrap(),
        ("en".to_owned(), "base.en".to_owned())
    );
    assert_eq!(
        resolve_in(&english, None, dir, "auto", None).unwrap(),
        ("en".to_owned(), "base.en".to_owned())
    );
    let e = resolve_in(&english, None, dir, "es", None).unwrap_err();
    assert!(e.contains("base.en (English only)"), "{e}");
    let e = resolve_in(&english, None, dir, "en", Some("small")).unwrap_err();
    assert!(
        e.contains("isn't installed") && e.contains("base.en"),
        "{e}"
    );
    let e = resolve_in(&english, None, dir, "xx", None).unwrap_err();
    assert!(e.contains("not one whisper knows"), "{e}");
    let e = resolve_in(&[], None, dir, "en", None).unwrap_err();
    assert!(e.contains("no whisper model is installed"), "{e}");
    // Spanish: a multilingual model; English: the English one first, unless the
    // default says otherwise; a model named that can't hear the language: refused.
    let both = [m("base.en"), m("small"), m("medium")];
    assert_eq!(resolve_in(&both, None, dir, "es", None).unwrap().1, "small");
    assert_eq!(
        resolve_in(&both, None, dir, "en", None).unwrap().1,
        "base.en"
    );
    assert_eq!(
        resolve_in(&both, Some("medium"), dir, "en", None)
            .unwrap()
            .1,
        "medium"
    );
    assert_eq!(
        resolve_in(&both, Some("base.en"), dir, "es", None)
            .unwrap()
            .1,
        "small"
    );
    assert!(resolve_in(&both, None, dir, "es", Some("base.en")).is_err());
    assert_eq!(
        resolve_in(&both, None, dir, "es", Some("medium")).unwrap(),
        ("es".to_owned(), "medium".to_owned())
    );
    // The models folder read as files are there.
    let r = rig(10, 16, None);
    let names: Vec<String> = r.t.models().into_iter().map(|m| m.name).collect();
    assert_eq!(names, ["base.en", "small"]);
    assert!(r.t.resolve("fr", None).is_ok());
    let mut cfg = TranscribeConfig::new(PathBuf::from("/m"));
    assert!(cfg.check().is_ok());
    cfg.jobs_at_once = 0;
    assert!(cfg.check().is_err());
    cfg.jobs_at_once = 1;
    cfg.window = Duration::from_secs(31);
    assert!(cfg.check().is_err());
    cfg.window = WINDOW;
    cfg.default_model = Some("huge".into());
    assert!(cfg.check().is_err());
}

/// One job at a time, the rest waiting in order (as many as the queue holds); one
/// waiting is cancelled at once, one under way within its pass.
#[test]
fn jobs_wait_their_turn_and_are_cancelled() {
    let r = rig(10, 2, None);
    hold(&r.gate, true);
    let (a, ra) = ask(&r.t, "en", 3, RATE);
    // (The first is under way, held in its pass.)
    let end = Instant::now() + Duration::from_secs(10);
    while r.t.status(a).is_none_or(|s| s.state != JobState::Running) {
        assert!(Instant::now() < end, "under way");
        std::thread::sleep(Duration::from_millis(5));
    }
    let (b, rb) = ask(&r.t, "en", 3, RATE);
    let (c, rc) = ask(&r.t, "en", 3, RATE);
    assert_eq!(r.t.status(b).unwrap().position, Some(0));
    assert_eq!(r.t.status(c).unwrap().position, Some(1));
    // Full: refused.
    let e =
        r.t.submit(
            Request {
                language: "en".into(),
                ..Default::default()
            },
            Box::new(|| Ok(Box::new(Samples::new(RATE, vec![])) as Box<dyn Pcm>)),
            None,
            Box::new(|_| {}),
        )
        .unwrap_err();
    assert!(e.contains("queue is full"), "{e}");
    // Waiting: off the queue at once.
    assert!(r.t.cancel(b));
    assert_eq!(result(&rb).unwrap_err(), CANCELLED);
    assert_eq!(r.t.status(b).unwrap().state, JobState::Cancelled);
    assert_eq!(r.t.status(c).unwrap().position, Some(0));
    // Under way: stopped in its pass.
    assert!(r.t.cancel(a));
    assert_eq!(result(&ra).unwrap_err(), CANCELLED);
    hold(&r.gate, false);
    assert_eq!(result(&rc).unwrap().text, "s0");
    assert!(!r.t.cancel(c), "ended already");
    let states: Vec<&str> = r.t.jobs().iter().map(|s| s.state.name()).collect();
    assert_eq!(states, ["done", "cancelled", "cancelled"]);
}

/// whisper's worker ending during a job fails that job with why; the next job loads
/// the model afresh and runs.
#[test]
fn a_worker_that_ends_fails_its_job_and_the_next_runs() {
    let r = rig(10, 16, Some(1));
    let (a, ra) = ask(&r.t, "en", 25, RATE);
    let (_, rb) = ask(&r.t, "en", 3, RATE);
    let e = result(&ra).unwrap_err();
    assert!(e.contains("it ended"), "{e}");
    let s = r.t.status(a).unwrap();
    assert_eq!(s.state, JobState::Failed);
    assert!(s.error.unwrap().contains("it ended"));
    assert_eq!(result(&rb).unwrap().text, "s0");
}

/// Letting the transcriber go tells the jobs still waiting.
#[test]
fn jobs_waiting_are_told_when_the_transcriber_goes() {
    let r = rig(10, 16, None);
    hold(&r.gate, true);
    let (_, ra) = ask(&r.t, "en", 3, RATE);
    let (_, rb) = ask(&r.t, "en", 3, RATE);
    let Rig { t, gate, .. } = r;
    drop(t);
    hold(&gate, false);
    assert_eq!(result(&rb).unwrap_err(), "the transcriber was stopped");
    assert!(result(&ra).is_err());
}
/// Handed to IDN Voice or the media library, it is the same queue: a job's sound goes
/// in and its progress (only while it runs) and its transcript come out whole.
#[test]
fn a_job_through_the_shared_transcriber() {
    let r = rig(10, 16, None);
    let t: Arc<dyn shared::Transcriber> = Arc::new(r.t.clone());
    let models: Vec<(String, bool)> = t
        .models()
        .into_iter()
        .map(|m| (m.name, m.english_only))
        .collect();
    assert_eq!(
        models,
        [("base.en".to_owned(), true), ("small".to_owned(), false)]
    );
    assert_eq!(t.resolve("en", None), r.t.resolve("en", None));
    assert!(t.resolve("es", Some("base.en")).is_err());
    let told = Arc::new(Mutex::new(Vec::new()));
    let job = |done: mpsc::Sender<Result<Transcript, String>>| {
        let told = told.clone();
        shared::TranscribeJob {
            language: "es".into(),
            model: "small".into(),
            label: "voice:7".into(),
            duration_ms: Some(15_000),
            source: Box::new(|| Ok(Box::new(Samples::new(RATE, numbered(15))) as Box<dyn Pcm>)),
            progress: Box::new(move |p, text| told.lock_ok().push((p, text.to_owned()))),
            done: Box::new(move |r| {
                let _ = done.send(r);
            }),
        }
    };
    let (tx, rx) = mpsc::channel();
    let id = t.submit(job(tx)).unwrap();
    let got = result(&rx).unwrap();
    assert_eq!((got.language.as_str(), got.model.as_str()), ("es", "small"));
    assert_eq!(
        (got.duration_ms, got.text.as_str()),
        (15_000, "s0 s4 s8 s12")
    );
    assert_eq!(got.segments.len(), 4);
    assert_eq!(
        (got.segments[3].start_ms, got.segments[3].end_ms),
        (12_000, 15_000)
    );
    let status = r.t.status(id).unwrap();
    assert_eq!(
        (status.label.as_str(), status.state),
        ("voice:7", JobState::Done)
    );
    let seen = std::mem::take(&mut *told.lock_ok());
    assert_eq!(seen.first(), Some(&(0.0, String::new())), "as it starts");
    assert!(seen.iter().all(|(p, _)| *p < 1.0), "its end is `done`'s");
    assert!(seen.iter().any(|(_, text)| text == "s0 s4"), "{seen:?}");
    // Stopped by its number.
    hold(&r.gate, true);
    let (tx, rx) = mpsc::channel();
    let id = t.submit(job(tx)).unwrap();
    assert!(t.cancel(id));
    assert_eq!(result(&rx).unwrap_err(), CANCELLED);
    assert!(!t.cancel(id));
    hold(&r.gate, false);
}
