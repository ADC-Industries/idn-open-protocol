use super::*;
use crate::proxy::make::MediaTools;
use idn_common::pcm::Pcm as Samples;
use idn_common::sync::LockOk as _;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

/// Segments to say: (from, to, the text).
type Said = Vec<(u64, u64, String)>;

/// What the fake transcriber shares with its job threads.
#[derive(Default)]
struct Inner {
    /// Held while set: each job waits before it reads its sound.
    held: Mutex<bool>,
    wake: Condvar,
    cancelled: Mutex<BTreeSet<u64>>,
    /// What each job read: its label, its sound's rate and how many samples.
    read: Mutex<Vec<(String, u32, usize)>>,
    /// The segments said, by label (else one: "hello world").
    say: Mutex<BTreeMap<String, Said>>,
    /// Jobs submitted.
    submitted: AtomicU64,
}

/// A whisper stand-in: each job reads its sound whole on a thread of its own, then says
/// what it was set to say for its label.
#[derive(Clone, Default)]
struct Fake(Arc<Inner>);

impl Fake {
    fn hold(&self, on: bool) {
        *self.0.held.lock_ok() = on;
        self.0.wake.notify_all();
    }

    fn say(&self, label: &str, segments: &[(u64, u64, &str)]) {
        self.0.say.lock_ok().insert(
            label.to_owned(),
            segments
                .iter()
                .map(|(a, b, t)| (*a, *b, (*t).to_owned()))
                .collect(),
        );
    }
}

impl Transcriber for Fake {
    fn models(&self) -> Vec<TranscriberModel> {
        vec![
            TranscriberModel {
                name: "base.en".into(),
                english_only: true,
            },
            TranscriberModel {
                name: "small".into(),
                english_only: false,
            },
        ]
    }

    fn resolve(&self, language: &str, model: Option<&str>) -> Result<(String, String), String> {
        if !language_form(language) {
            return Err(format!("language {language:?}: not one known"));
        }
        let model = model.unwrap_or("small");
        if !["base.en", "small"].contains(&model) {
            return Err(format!(
                "model {model:?} isn't installed here; installed: base.en, small"
            ));
        }
        Ok((language.to_owned(), model.to_owned()))
    }

    fn submit(&self, job: TranscribeJob) -> Result<u64, String> {
        let id = self.0.submitted.fetch_add(1, Ordering::Relaxed) + 1;
        let inner = self.0.clone();
        std::thread::spawn(move || {
            {
                let mut g = inner.held.lock_ok();
                while *g && !inner.cancelled.lock_ok().contains(&id) {
                    g = inner
                        .wake
                        .wait_timeout(g, Duration::from_millis(10))
                        .unwrap_or_else(|e| e.into_inner())
                        .0;
                }
            }
            if inner.cancelled.lock_ok().contains(&id) {
                (job.done)(Err(CANCELLED.to_owned()));
                return;
            }
            let mut src = match (job.source)() {
                Ok(s) => s,
                Err(e) => {
                    (job.done)(Err(format!("its sound: {e}")));
                    return;
                }
            };
            let mut buf = vec![0f32; 4096];
            let mut n = 0;
            loop {
                match src.fill(&mut buf) {
                    Ok(0) => break,
                    Ok(k) => n += k,
                    Err(e) => {
                        (job.done)(Err(format!("its sound: {e}")));
                        return;
                    }
                }
            }
            (job.progress)(0.5, "hello");
            inner
                .read
                .lock_ok()
                .push((job.label.clone(), src.rate(), n));
            let said = inner
                .say
                .lock_ok()
                .get(&job.label)
                .cloned()
                .unwrap_or_else(|| vec![(0, 1000, "hello world".to_owned())]);
            let segments: Vec<TranscriptSegment> = said
                .into_iter()
                .map(|(start_ms, end_ms, text)| TranscriptSegment {
                    start_ms,
                    end_ms,
                    text,
                })
                .collect();
            let text = segments
                .iter()
                .map(|s| s.text.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            (job.done)(Ok(Transcript {
                language: if job.language == AUTO {
                    "es".into()
                } else {
                    job.language.clone()
                },
                model: job.model.clone(),
                made_ms: idn_common::epoch::millis() as i64,
                duration_ms: n as u64 * 1000 / u64::from(src.rate().max(1)),
                text,
                segments,
            }));
        });
        Ok(id)
    }

    fn cancel(&self, id: u64) -> bool {
        self.0.cancelled.lock_ok().insert(id);
        self.0.wake.notify_all();
        true
    }
}

/// A mono float WAV of `secs` seconds at `rate` (a quiet tone).
fn wav_bytes(rate: u32, secs: f64) -> Vec<u8> {
    let n = (f64::from(rate) * secs) as usize;
    let mut b = idn_common::wav::header(Samples::F32, 1, rate, (n * 4) as u64);
    for i in 0..n {
        let x = 0.1 * (i as f32 * 0.05).sin();
        b.extend_from_slice(&x.to_le_bytes());
    }
    b
}

/// A test's folder, removed once the library in it has closed.
struct Folder(idn_common::testing::TempDir);

impl std::ops::Deref for Folder {
    type Target = idn_common::testing::TempDir;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        crate::server::wait_closed_in(&self.0);
    }
}

struct Rig {
    s: Arc<LibraryServer>,
    fake: Fake,
    /// The WAV item's id, and the recording's.
    item: String,
    rec: String,
    /// The folder all of it is in. Last: fields are dropped in their order, and the
    /// library writes its index as it closes, which made a folder removed before it again.
    base: Folder,
}

/// A library with a sound item (`Sunday/talk.wav`, a second at 48 kHz) and a recording
/// (`Recordings/Rec`, two tracks), its transcriber the fake.
fn rig(name: &str) -> Rig {
    let base = Folder(idn_common::testing::TempDir::new(name));
    let lib = base.join("library");
    std::fs::create_dir_all(&lib).unwrap();
    crate::recording::fake(&lib, "Rec", 48_000);
    let s = LibraryServer::open(&lib, "Lib").unwrap();
    let item = add(&base, &s, "talk.wav", &wav_bytes(48_000, 1.0));
    s.rescan();
    let rec = s.id_of("Recordings/Rec").unwrap();
    let fake = Fake::default();
    s.set_transcriber(Some(Arc::new(fake.clone())));
    Rig {
        s,
        fake,
        item,
        rec,
        base,
    }
}

/// A test's library leaves nothing behind.
#[test]
fn the_folder_of_a_rig_goes_with_it() {
    let r = rig("lib-transcripts-gone");
    let at = r.base.path().to_owned();
    assert!(at.join("library").is_dir());
    drop(r);
    assert!(!at.exists());
}

/// A file named `name` of `bytes` taken into `Sunday/`: its id.
fn add(base: &Path, s: &LibraryServer, name: &str, bytes: &[u8]) -> String {
    let src = base.join(name);
    std::fs::write(&src, bytes).unwrap();
    s.import(&src, "Sunday", false).unwrap().id
}

/// Request `op` with `v`'s fields, as a program on the library's machine asks it.
fn ask(s: &LibraryServer, op: &str, mut v: Value) -> Result<Value, String> {
    v["op"] = json!(op);
    s.local(&v)
}

/// Job `job` once it has ended.
fn ended(s: &LibraryServer, job: u64) -> Job {
    let end = Instant::now() + Duration::from_secs(20);
    loop {
        let j = s.transcripts.jobs.job(job).expect("the job");
        if j.state.ended() {
            return j;
        }
        assert!(Instant::now() < end, "job {job} ended");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The job a `transcribe` answered, run to its end: done.
fn made(s: &LibraryServer, answer: &Value) -> Job {
    let job = answer["job"]["job"].as_u64().expect("a job");
    let j = ended(s, job);
    assert_eq!(j.state, JobState::Done, "{:?}", j.error);
    j
}

fn item_file(r: &Rig, id: &str, lang: &str) -> PathBuf {
    r.s.dir()
        .join(crate::META_DIR)
        .join(ITEMS_DIR)
        .join(format!("{id}.{lang}.json"))
}

fn rec_file(r: &Rig, stem: &str, lang: &str) -> PathBuf {
    r.s.dir()
        .join("Recordings/Rec")
        .join(RECORDING_DIR)
        .join(format!("{stem}.{lang}.json"))
}

/// An item's, a recording's mix's and one track's transcripts made on request, kept beside
/// their subjects, given back at once after, and listed in the catalog; Spanish as well as
/// English.
#[test]
fn an_items_a_mix_and_a_tracks_transcripts_are_made_and_read_back() {
    let r = rig("lib-transcripts-made");
    // Nothing is made by itself.
    assert!(r.s.transcripts.jobs.list().is_empty());
    assert!(r.s.item(&r.item).unwrap().transcripts.is_empty());
    let a = ask(&r.s, "transcribe", json!({"id": r.item})).unwrap();
    assert_eq!(a["id"], json!(r.item));
    assert_eq!(a["job"]["language"], "en");
    made(&r.s, &a);
    assert!(item_file(&r, &r.item, "en").is_file());
    let t = ask(&r.s, "transcript", json!({"id": r.item})).unwrap();
    assert_eq!(t["transcript"]["text"], "hello world");
    assert_eq!(t["transcript"]["language"], "en");
    assert_eq!(t["transcript"]["model"], "small");
    assert_eq!(
        t["transcript"]["segments"],
        json!([{"start_ms": 0, "end_ms": 1000, "text": "hello world"}])
    );
    // Asked again: given at once, no job.
    let again = ask(&r.s, "transcribe", json!({"id": r.item})).unwrap();
    assert!(again["job"].is_null());
    assert_eq!(again["transcript"]["text"], "hello world");
    // Spanish too, and `auto` (the language heard).
    let es = ask(&r.s, "transcribe", json!({"id": r.item, "language": "ES"})).unwrap();
    assert_eq!(made(&r.s, &es).language, "es");
    assert_eq!(r.s.item(&r.item).unwrap().transcripts, ["en", "es"]);
    let t = ask(&r.s, "transcript", json!({"id": r.item, "language": "es"})).unwrap();
    assert_eq!(t["transcript"]["language"], "es");

    // The recording's mix (no track named) and its second track.
    let mix = ask(&r.s, "transcribe", json!({"id": r.rec})).unwrap();
    made(&r.s, &mix);
    let track = ask(&r.s, "transcribe", json!({"id": r.rec, "track": 1})).unwrap();
    assert_eq!(track["track"], 1);
    made(&r.s, &track);
    assert!(rec_file(&r, "mix", "en").is_file());
    assert!(rec_file(&r, "track-1", "en").is_file());
    let read = r.fake.0.read.lock_ok().clone();
    let of = |label: &str| read.iter().find(|x| x.0 == label).cloned().unwrap();
    // (The item at its own rate; the recording at the player's 48 kHz, a second long.)
    assert_eq!(of(&format!("library:{}", r.item)).1, 48_000);
    assert_eq!(of(&format!("library:{}/mix", r.rec)).2, 48_000);
    assert_eq!(of(&format!("library:{}/track 1", r.rec)).1, 48_000);
    let t = ask(&r.s, "transcript", json!({"id": r.rec, "track": "1"})).unwrap();
    assert_eq!(t["transcript"]["text"], "hello world");
    // The catalog: the mix's languages on the item, each track's in its facts.
    let c = r.s.catalog();
    let it = c.item(&r.rec).unwrap();
    assert_eq!(it.transcripts, ["en"]);
    let facts = it.recording.as_ref().unwrap();
    assert_eq!(facts["transcripts"], json!(["en"]));
    assert_eq!(facts["tracks"][0]["transcripts"], json!([]));
    assert_eq!(facts["tracks"][1]["transcripts"], json!(["en"]));
    let v = c.to_json();
    assert!(
        v["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["id"] == json!(r.item) && i["transcripts"] == json!(["en", "es"]))
    );
    assert_eq!(
        crate::Item::from_json(&r.s.item(&r.item).unwrap().to_json())
            .unwrap()
            .transcripts,
        ["en", "es"]
    );
    let rec = r.s.recording(&r.rec).unwrap();
    assert_eq!(rec["recording"]["tracks"][1]["transcripts"], json!(["en"]));
    // Told on the feed: the jobs as they went, and the items changed.
    let (ch, _, _) = r.s.changes(0, Duration::ZERO);
    assert!(ch.iter().any(|c| c.kind == "transcript"
        && c.id == r.item
        && c.detail.as_ref().is_some_and(|d| d["state"] == "done")));
    assert!(ch.iter().any(|c| {
        c.kind == "changed"
            && c.id == r.rec
            && c.detail
                .as_ref()
                .is_some_and(|d| d["what"] == "transcripts")
    }));
    // Read again from the disk at the next start (the jobs are not).
    let Rig {
        base, s, item, rec, ..
    } = r;
    let dir = s.dir().to_owned();
    s.close().unwrap();
    let s = LibraryServer::open(&dir, "Lib").unwrap();
    assert_eq!(s.item(&item).unwrap().transcripts, ["en", "es"]);
    assert!(s.transcripts.jobs.list().is_empty());
    let t = ask(&s, "transcript", json!({"id": rec, "track": 1})).unwrap();
    assert_eq!(t["transcript"]["text"], "hello world");
    drop(s);
    drop(base);
}

/// The same subject and language asked while its job is under way is that job; `again`
/// makes it anew, the one kept replaced.
#[test]
fn the_same_job_while_under_way_and_again_makes_it_anew() {
    let r = rig("lib-transcripts-again");
    r.fake.hold(true);
    let a = ask(&r.s, "transcribe", json!({"id": r.item})).unwrap();
    let b = ask(&r.s, "transcribe", json!({"id": r.item, "language": "en"})).unwrap();
    assert_eq!(a["job"]["job"], b["job"]["job"]);
    let t = ask(&r.s, "transcript", json!({"id": r.item})).unwrap();
    assert_eq!(t["job"]["job"], a["job"]["job"], "being made");
    r.fake.hold(false);
    made(&r.s, &a);
    assert_eq!(r.fake.0.submitted.load(Ordering::Relaxed), 1);
    r.fake.say(
        &format!("library:{}", r.item),
        &[(0, 500, "said"), (500, 900, "again")],
    );
    let c = ask(&r.s, "transcribe", json!({"id": r.item, "again": true})).unwrap();
    made(&r.s, &c);
    let t = ask(&r.s, "transcript", json!({"id": r.item})).unwrap();
    assert_eq!(t["transcript"]["text"], "said again");
    assert_eq!(r.s.item(&r.item).unwrap().transcripts, ["en"]);
}

/// A job waiting is cancelled at once, one under way through the transcriber; the jobs
/// list says so.
#[test]
fn jobs_are_cancelled_and_listed() {
    let r = rig("lib-transcripts-cancel");
    r.fake.hold(true);
    let a = ask(&r.s, "transcribe", json!({"id": r.item})).unwrap();
    // (One with the transcriber at a time: the mix waits in the library's queue.)
    let b = ask(&r.s, "transcribe", json!({"id": r.rec})).unwrap();
    let (ja, jb) = (
        a["job"]["job"].as_u64().unwrap(),
        b["job"]["job"].as_u64().unwrap(),
    );
    assert_eq!(r.fake.0.submitted.load(Ordering::Relaxed), 1);
    let jobs = ask(&r.s, "transcript_jobs", json!({})).unwrap();
    assert_eq!(jobs["available"], true);
    assert_eq!(jobs["waiting"], 2);
    assert_eq!(jobs["settings"]["jobs_at_once"], 1);
    assert_eq!(jobs["models"][1]["name"], "small");
    let x = ask(&r.s, "transcript_cancel", json!({"job": jb})).unwrap();
    assert_eq!(x["job"]["state"], "cancelled");
    ask(&r.s, "transcript_cancel", json!({"job": ja})).unwrap();
    assert_eq!(ended(&r.s, ja).state, JobState::Cancelled);
    let e = ask(&r.s, "transcript_cancel", json!({"job": ja})).unwrap_err();
    assert!(e.contains("has ended"), "{e}");
    assert!(
        ask(&r.s, "transcript_cancel", json!({"job": 999}))
            .unwrap_err()
            .contains("no such job")
    );
    r.fake.hold(false);
    assert!(!item_file(&r, &r.item, "en").exists());
    let e = ask(&r.s, "transcript", json!({"id": r.item})).unwrap_err();
    assert!(e.contains("no transcript"), "{e}");
    // Bulk: each subject's own answer; the queue's room kept.
    let bulk = ask(
        &r.s,
        "transcribe",
        json!({"subjects": [{"id": r.item}, {"id": r.rec, "track": 0}, {"id": "0000000000000000"}]}),
    )
    .unwrap();
    assert_eq!(bulk["queued"].as_array().unwrap().len(), 2);
    assert_eq!(bulk["refused"][0]["why"], "no such item");
    for j in bulk["queued"].as_array().unwrap() {
        made(&r.s, &json!({ "job": j }));
    }
    let set = TranscriptSettings {
        queue: 1,
        ..Default::default()
    };
    r.s.set_transcript_settings(set).unwrap();
    r.fake.hold(true);
    ask(&r.s, "transcribe", json!({"id": r.rec})).unwrap();
    let e = ask(&r.s, "transcribe", json!({"id": r.rec, "track": 1})).unwrap_err();
    assert!(e.contains("queue is full"), "{e}");
    r.fake.hold(false);
    assert!(
        r.s.set_transcript_settings(TranscriptSettings {
            jobs_at_once: 0,
            ..Default::default()
        })
        .is_err()
    );
    assert!(
        r.s.set_transcript_settings(TranscriptSettings {
            language: "english".into(),
            ..Default::default()
        })
        .is_err()
    );
}

/// Refused, saying why: no transcriber (what is kept is still read and searched), a
/// video, a format the library doesn't decode and an Ogg that isn't Opus without a media
/// worker, a recording still
/// being made, a track it hasn't, a track of an item, a read-only token.
#[test]
fn refusals() {
    let r = rig("lib-transcripts-refused");
    made(
        &r.s,
        &ask(&r.s, "transcribe", json!({"id": r.item})).unwrap(),
    );
    r.s.set_transcriber(None);
    let e = ask(&r.s, "transcribe", json!({"id": r.rec})).unwrap_err();
    assert_eq!(e, NO_TRANSCRIBER);
    assert!(ask(&r.s, "transcript", json!({"id": r.item})).is_ok());
    let hits = ask(&r.s, "transcript_search", json!({"text": "hello"})).unwrap();
    assert_eq!(hits["hits"].as_array().unwrap().len(), 1);
    assert_eq!(
        ask(&r.s, "transcript_jobs", json!({})).unwrap()["available"],
        false
    );
    r.s.set_transcriber(Some(Arc::new(r.fake.clone())));

    let video = add(&r.base, &r.s, "clip.mp4", b"not really a video");
    let e = ask(&r.s, "transcribe", json!({"id": video})).unwrap_err();
    let code = |e: &str| idn_common::code::Refusal::from(e.to_owned()).code;
    assert!(e.contains("a MP4 file"), "{e}");
    assert_eq!(code(&e), idn_common::code::Code::NoMediaWorker);
    let mp3 = add(&r.base, &r.s, "song.mp3", b"ID3 not really");
    let e = ask(&r.s, "transcribe", json!({"id": mp3})).unwrap_err();
    assert!(e.contains("MP3") && e.contains("WAV and Ogg Opus"), "{e}");
    assert_eq!(code(&e), idn_common::code::Code::NoMediaWorker);
    let mut vorbis = b"OggS\0\x02".to_vec();
    vorbis.resize(28, 0);
    vorbis.extend_from_slice(b"\x01vorbis");
    vorbis.resize(80, 0);
    let ogg = add(&r.base, &r.s, "hymn.ogg", &vorbis);
    let e = ask(&r.s, "transcribe", json!({"id": ogg})).unwrap_err();
    assert!(e.contains("isn't Opus"), "{e}");
    let wav = add(&r.base, &r.s, "broken.wav", b"RIFF....WAVEjunk");
    let e = ask(&r.s, "transcribe", json!({"id": wav})).unwrap_err();
    assert!(e.contains("WAV"), "{e}");
    let doc = add(&r.base, &r.s, "notes.pdf", b"%PDF-1.4");
    let e = ask(&r.s, "transcribe", json!({"id": doc})).unwrap_err();
    assert!(e.contains("sound items, videos and recordings"), "{e}");

    let e = ask(&r.s, "transcribe", json!({"id": r.rec, "track": 7})).unwrap_err();
    assert!(e.contains("no track 7"), "{e}");
    let e = ask(&r.s, "transcribe", json!({"id": r.item, "track": 1})).unwrap_err();
    assert!(e.contains("no sound track 1 in the file (it has 1,"), "{e}");
    assert_eq!(code(&e), idn_common::code::Code::BadRequest);
    for track in [json!("mix"), json!(-1), json!("")] {
        let e = ask(&r.s, "transcribe", json!({"id": r.item, "track": track})).unwrap_err();
        assert!(e.contains("a sound track's number"), "{e}");
    }
    let e = ask(
        &r.s,
        "transcribe",
        json!({"id": r.item, "language": "english"}),
    )
    .unwrap_err();
    assert!(e.contains("language"), "{e}");
    let e = ask(&r.s, "transcribe", json!({"id": r.item, "model": "huge"})).unwrap_err();
    assert!(e.contains("isn't installed"), "{e}");
    let e = ask(&r.s, "transcribe", json!({"id": r.item, "langauge": "es"})).unwrap_err();
    assert!(e.contains("unknown field"), "{e}");
    let rec_dir = r.s.recording_dir(&r.rec).unwrap();
    crate::recording::mark_growing(&rec_dir).unwrap();
    let e = ask(&r.s, "transcribe", json!({"id": r.rec})).unwrap_err();
    assert!(e.contains("still being made"), "{e}");
    crate::recording::clear_growing(&rec_dir).unwrap();

    let viewer = json!({"id": r.rec, "as": {"role": "viewer"}});
    let e = ask(&r.s, "transcribe", viewer.clone()).unwrap_err();
    assert_eq!(e, idn_common::code::LIBRARY_VIEWER);
    assert!(ask(&r.s, "transcript_remove", viewer).is_err());
    // (Reading is anyone's.)
    assert!(
        ask(
            &r.s,
            "transcript",
            json!({"id": r.item, "as": {"role": "viewer"}})
        )
        .is_ok()
    );
}

/// Tools whose files have two sound tracks, a second and a half and half a second; one named
/// `silent` has none.
const STAND_INS: MediaTools = MediaTools {
    facts: |_, _, _| Err(io::Error::other("not media")),
    thumbnail: |_, _, _, _| Err(io::Error::other("not media")),
    can_copy: || Ok(()),
    copy: |_, _, _, _, _, _, _| Err(io::Error::other("not media")),
    listen: |path, stream, rate| {
        if path.file_stem().is_some_and(|n| n == "silent") {
            return Err(idn_common::code::Code::Unsupported.io(NO_SOUND));
        }
        if path.file_stem().is_some_and(|n| n == "Broken") {
            // (As a reader that says where the file is would.)
            let why = format!(
                "{}: opening {}: Invalid data found when processing input",
                idn_common::media_worker::UNREADABLE,
                path.display()
            );
            return Err(idn_common::code::Code::Unsupported.io(why));
        }
        let mut left = match stream {
            0 => rate as usize * 3 / 2,
            1 => rate as usize / 2,
            _ => {
                let why = "stream: the file has 2 of sound, numbered from 0";
                return Err(idn_common::code::Code::BadRequest.io(why));
            }
        };
        Ok(Box::new(move |out: &mut [f32]| {
            let n = left.min(out.len());
            left -= n;
            Ok(n)
        }))
    },
};

/// With a media worker an MP3, a video and an Ogg that isn't Opus have their sound from it;
/// a WAV and an Ogg Opus file are read by the library as before. A file without sound fails
/// its job, saying so with its code.
#[test]
fn what_the_library_doesnt_decode_the_worker_does() {
    let r = rig("lib-transcripts-worker");
    r.s.transcripts.stand_in.set(STAND_INS).unwrap();
    let mut vorbis = b"OggS\0\x02".to_vec();
    vorbis.resize(28, 0);
    vorbis.extend_from_slice(b"\x01vorbis");
    vorbis.resize(80, 0);
    let opus = opus_bytes(48_000);
    let files: [(&str, &[u8], (u32, usize)); 6] = [
        ("song.mp3", b"ID3 a song", (16_000, 24_000)),
        ("memo.M4A", b"a memo", (16_000, 24_000)),
        ("clip.mp4", b"a video", (16_000, 24_000)),
        ("hymn.ogg", &vorbis, (16_000, 24_000)),
        ("odd.wav", b"RIFF....WAVEjunk", (16_000, 24_000)),
        ("psalm.opus", &opus, (48_000, 48_000)),
    ];
    let read_of = |id: &str| {
        made(&r.s, &ask(&r.s, "transcribe", json!({"id": id})).unwrap());
        let label = format!("library:{id}");
        let read = r.fake.0.read.lock_ok();
        read.iter().find(|x| x.0 == label).map(|x| (x.1, x.2))
    };
    for (name, bytes, read) in files {
        let id = add(&r.base, &r.s, name, bytes);
        assert_eq!(read_of(&id), Some(read), "{name}");
        assert_eq!(r.s.item(&id).unwrap().transcripts, ["en"], "{name}");
    }
    assert_eq!(read_of(&r.item), Some((48_000, 48_000)));

    let silent = add(&r.base, &r.s, "silent.mov", b"a silent video");
    let a = ask(&r.s, "transcribe", json!({"id": silent})).unwrap();
    let j = ended(&r.s, job_of(&a));
    assert_eq!(j.state, JobState::Failed);
    let v = jobs::job_json(&j);
    assert_eq!(v["error"], json!(format!("its sound: {NO_SOUND}")));
    assert_eq!(v["code"], "unsupported");
}

/// A damaged file's job fails as unsupported, and nothing told of it says where the file is:
/// the job, the list of jobs and the answer about its transcript.
#[test]
fn a_damaged_files_job_tells_no_path() {
    let r = rig("lib-transcripts-damaged");
    r.s.transcripts.stand_in.set(STAND_INS).unwrap();
    let id = add(&r.base, &r.s, "Broken.mp3", &[0xFF; 4000]);
    let a = ask(&r.s, "transcribe", json!({"id": id})).unwrap();
    let j = ended(&r.s, job_of(&a));
    assert_eq!(j.state, JobState::Failed);
    let v = jobs::job_json(&j);
    assert_eq!(v["code"], "unsupported", "{v}");
    let base = r.base.path().to_string_lossy().into_owned();
    let said = v["error"].as_str().unwrap();
    assert!(said.contains("opening Broken.mp3: Invalid"), "{said}");
    let list = ask(&r.s, "transcript_jobs", json!({})).unwrap().to_string();
    let last = ask(&r.s, "transcript", json!({"id": id})).unwrap_err();
    for told in [said, &list, &last] {
        assert!(!told.contains(&base), "{told}");
    }
}

/// The file of item `id`'s sound track `k`'s transcript.
fn track_file(r: &Rig, id: &str, k: usize) -> PathBuf {
    item_file(r, &format!("{id}.track-{k}"), "en")
}

/// What was found of item `id`'s file as it is now: `facts`.
fn found(r: &Rig, id: &str, facts: Value) {
    let e = r.s.index.lock_ok().get(id).cloned().unwrap();
    let mut known = r.s.known.facts.lock_ok();
    known.insert(id.to_owned(), (e.size, e.mtime, facts));
}

/// A video's second sound track has a transcript of its own beside the first's: made, read,
/// listed, searched, told and removed apart; no track named, or 0, is the first, kept where
/// an item's is. Read again from the disk.
#[test]
fn a_videos_sound_tracks_each_have_their_own() {
    let r = rig("lib-transcripts-sound-tracks");
    r.s.transcripts.stand_in.set(STAND_INS).unwrap();
    let id = add(&r.base, &r.s, "service.mkv", b"two languages");
    found(
        &r,
        &id,
        json!({"audio_tracks": 2, "sound_tracks": [
            {"language": "eng", "title": null}, {"language": "spa", "title": "Interpreter"}]}),
    );
    r.fake.say(
        &format!("library:{id}/track 1"),
        &[(0, 400, "hola a todos")],
    );
    made(&r.s, &ask(&r.s, "transcribe", json!({"id": id})).unwrap());
    let second = json!({"id": id, "track": 1});
    let e = ask(&r.s, "transcript", second.clone()).unwrap_err();
    assert!(e.contains("no transcript"), "the first's isn't it: {e}");
    let a = ask(&r.s, "transcribe", second.clone()).unwrap();
    assert_eq!((&a["track"], &a["job"]["track"]), (&json!(1), &json!(1)));
    made(&r.s, &a);
    assert!(item_file(&r, &id, "en").is_file() && track_file(&r, &id, 1).is_file());
    let read = r.fake.0.read.lock_ok().clone();
    assert_eq!(
        read,
        [
            (format!("library:{id}"), 16_000, 24_000),
            (format!("library:{id}/track 1"), 16_000, 8_000),
        ]
    );
    let text = |v: Value| ask(&r.s, "transcript", v).unwrap()["transcript"]["text"].clone();
    assert_eq!(text(json!({"id": id})), "hello world");
    assert_eq!(text(json!({"id": id, "track": 0})), "hello world");
    assert_eq!(text(json!({"id": id, "track": "1"})), "hola a todos");
    let kept = ask(&r.s, "transcribe", json!({"id": id, "track": 0})).unwrap();
    assert!(kept["job"].is_null(), "0 is the first, kept already");

    // Listed: the first's as the item's, each track's in its place.
    let it = r.s.item(&id).unwrap();
    assert_eq!(
        (it.audio_tracks, &it.transcripts[..]),
        (Some(2), &["en".to_owned()][..])
    );
    let v = it.to_json();
    assert_eq!(
        v["sound_tracks"],
        json!([{"language": "eng", "title": null, "transcripts": ["en"]},
            {"language": "spa", "title": "Interpreter", "transcripts": ["en"]}])
    );
    assert_eq!(
        crate::Item::from_json(&v).unwrap().sound_tracks,
        it.sound_tracks
    );
    let hits = ask(
        &r.s,
        "transcript_search",
        json!({"text": "hola", "in": "items"}),
    )
    .unwrap();
    assert_eq!(hits["hits"].as_array().unwrap().len(), 1);
    assert_eq!(hits["hits"][0]["track"], 1);
    let (ch, _, _) = r.s.changes(0, Duration::ZERO);
    assert!(ch.iter().any(|c| {
        c.kind == "transcript"
            && c.detail
                .as_ref()
                .is_some_and(|d| d["track"] == 1 && d["state"] == "done")
    }));

    // Read from the disk again.
    r.s.transcripts_tidy();
    assert_eq!(r.s.transcripts.parts_of(&id), [Part::Item, Part::Stream(1)]);
    // One removed, the other stays; then all of them.
    let gone = ask(&r.s, "transcript_remove", second.clone()).unwrap();
    assert_eq!(gone["removed"], json!([{"track": 1, "language": "en"}]));
    assert!(item_file(&r, &id, "en").is_file() && !track_file(&r, &id, 1).exists());
    made(&r.s, &ask(&r.s, "transcribe", second).unwrap());
    let gone = ask(&r.s, "transcript_remove", json!({"id": id, "track": "all"})).unwrap();
    assert_eq!(
        gone["removed"],
        json!([{"language": "en"}, {"track": 1, "language": "en"}])
    );
    assert!(!item_file(&r, &id, "en").exists() && !track_file(&r, &id, 1).exists());
}

/// A sound track the file hasn't is refused, saying how many it has, once that is known of
/// these very bytes; else its job fails with what the worker says.
#[test]
fn a_sound_track_the_file_hasnt_is_refused() {
    let r = rig("lib-transcripts-no-track");
    r.s.transcripts.stand_in.set(STAND_INS).unwrap();
    let id = add(&r.base, &r.s, "service.mp4", b"two languages");
    let third = json!({"id": id, "track": 2});
    let j = ended(
        &r.s,
        job_of(&ask(&r.s, "transcribe", third.clone()).unwrap()),
    );
    assert_eq!(j.state, JobState::Failed);
    let why = j.error.unwrap_or_default();
    assert!(why.contains("the file has 2 of sound"), "{why}");
    found(&r, &id, json!({"audio_tracks": 2}));
    let e = ask(&r.s, "transcribe", third).unwrap_err();
    assert!(e.contains("no sound track 2 in the file (it has 2,"), "{e}");
    let code = idn_common::code::Refusal::from(e).code;
    assert_eq!(code, idn_common::code::Code::BadRequest);
    // Facts of the file as it was before say nothing of this one.
    r.s.known
        .facts
        .lock_ok()
        .insert(id.clone(), (1, 1, json!({"audio_tracks": 1})));
    let a = ask(&r.s, "transcribe", json!({"id": id, "track": 1})).unwrap();
    made(&r.s, &a);
    // (An Ogg Opus file is read by the library itself: one sound track.)
    let opus = add(&r.base, &r.s, "psalm.opus", &opus_bytes(4800));
    let e = ask(&r.s, "transcribe", json!({"id": opus, "track": 1})).unwrap_err();
    assert!(e.contains("it has 1,"), "{e}");
    made(
        &r.s,
        &ask(&r.s, "transcribe", json!({"id": opus, "track": 0})).unwrap(),
    );
}

/// Every sound track's transcript goes with its item: into the trash and back, and gone once
/// the item's bytes are replaced or it has left the trash for good.
#[test]
fn sound_tracks_transcripts_go_with_their_item() {
    let r = rig("lib-transcripts-tracks-gone");
    r.s.transcripts.stand_in.set(STAND_INS).unwrap();
    let id = add(&r.base, &r.s, "service.mkv", b"two languages");
    let both = json!({"subjects": [{"id": id}, {"id": id, "track": 1}]});
    let make = || {
        let a = ask(&r.s, "transcribe", both.clone()).unwrap();
        assert_eq!(a["queued"].as_array().unwrap().len(), 2, "{a}");
        for j in a["queued"].as_array().unwrap() {
            made(&r.s, &json!({ "job": j }));
        }
    };
    let there = || [item_file(&r, &id, "en"), track_file(&r, &id, 1)].map(|f| f.exists());
    make();
    r.s.delete(&id, "test", None).unwrap();
    r.s.transcripts_tidy();
    assert_eq!(there(), [true, true], "kept for the trash's days");
    r.s.restore(&id).unwrap();
    let listed = r.s.item(&id).unwrap().sound_tracks;
    let langs: Vec<_> = listed.iter().map(|t| t.transcripts.len()).collect();
    assert_eq!(langs, [1, 1], "listed though how many it has isn't known");

    let new = r.base.join("new.mkv");
    std::fs::write(&new, b"another service, in two languages").unwrap();
    r.s.replace_from(&id, &new, crate::merge::Rev::default(), "test")
        .unwrap();
    assert!(ask(&r.s, "transcript", json!({"id": id, "track": 1})).is_err());
    assert!(r.s.item(&id).unwrap().sound_tracks.is_empty());
    r.s.transcripts_tidy();
    assert_eq!(there(), [false, false]);

    make();
    r.s.delete(&id, "test", None).unwrap();
    {
        let mut ix = r.s.index.lock_ok();
        ix.trash.get_mut(&id).unwrap().at = 1;
        ix.purge_trash();
    }
    r.s.transcripts_tidy();
    assert_eq!(there(), [false, false]);
}

/// How a file is read: by the library itself where it can, without looking for a worker.
#[test]
fn the_worker_is_asked_for_only_when_needed() {
    let d = idn_common::testing::TempDir::new("lib-transcripts-way");
    let file = |name: &str, bytes: &[u8]| {
        let p = d.join(name);
        std::fs::write(&p, bytes).unwrap();
        p
    };
    let never = || -> Result<MediaTools, String> { panic!("no worker is needed") };
    let wav = file("a.wav", &wav_bytes(16_000, 1.0));
    let way = sound::way_of("Sunday/a.WAV", &wav, never);
    assert_eq!(way, Ok((sound::Format::Wav, Some(1000))));
    let opus = file("a.opus", &opus_bytes(4800));
    let way = sound::way_of("a.opus", &opus, never);
    assert_eq!(way, Ok((sound::Format::OggOpus, None)));
    let odd = file("b.wav", b"RIFF....WAVEjunk");
    for (path, file) in [("b.wav", &odd), ("b.mp3", &odd), ("b.mkv", &odd)] {
        let way = sound::way_of(path, file, || Ok(STAND_INS));
        assert_eq!(way, Ok((sound::Format::Worker, None)), "{path}");
        let e = sound::way_of(path, file, || Err("no media worker: none".into()));
        assert!(e.unwrap_err().ends_with(": no media worker: none"));
    }
}

/// An item's transcripts go with it: not given while it is in the trash, back with it,
/// gone once it leaves the trash for good; none once its bytes are replaced. A
/// recording's are removed on request, one part or all of them.
#[test]
fn transcripts_go_with_their_subject() {
    let r = rig("lib-transcripts-removed");
    made(
        &r.s,
        &ask(&r.s, "transcribe", json!({"id": r.item})).unwrap(),
    );
    r.s.delete(&r.item, "test", None).unwrap();
    assert!(ask(&r.s, "transcript", json!({"id": r.item})).is_err());
    let hits = ask(&r.s, "transcript_search", json!({"text": "hello"})).unwrap();
    assert!(hits["hits"].as_array().unwrap().is_empty());
    r.s.transcripts_tidy();
    assert!(
        item_file(&r, &r.item, "en").is_file(),
        "kept for the trash's days"
    );
    r.s.restore(&r.item).unwrap();
    assert_eq!(r.s.item(&r.item).unwrap().transcripts, ["en"]);
    assert!(ask(&r.s, "transcript", json!({"id": r.item})).is_ok());

    // New bytes: the transcript of the old ones is no longer given, then removed.
    let new = r.base.join("new.wav");
    std::fs::write(&new, wav_bytes(44_100, 2.0)).unwrap();
    r.s.replace_from(&r.item, &new, crate::merge::Rev::default(), "test")
        .unwrap();
    assert!(r.s.item(&r.item).unwrap().transcripts.is_empty());
    let e = ask(&r.s, "transcript", json!({"id": r.item})).unwrap_err();
    assert!(e.contains("no transcript"), "{e}");
    r.s.transcripts_tidy();
    assert!(!item_file(&r, &r.item, "en").exists());
    // Made again of the new bytes, then the item deleted for good.
    made(
        &r.s,
        &ask(&r.s, "transcribe", json!({"id": r.item})).unwrap(),
    );
    r.s.delete(&r.item, "test", None).unwrap();
    {
        let mut ix = r.s.index.lock_ok();
        ix.trash.get_mut(&r.item).unwrap().at = 1;
        ix.purge_trash();
    }
    r.s.transcripts_tidy();
    assert!(!item_file(&r, &r.item, "en").exists());

    // A recording's: removed on request.
    for track in [json!(null), json!(0), json!(1)] {
        made(
            &r.s,
            &ask(&r.s, "transcribe", json!({"id": r.rec, "track": track})).unwrap(),
        );
    }
    let gone = ask(
        &r.s,
        "transcript_remove",
        json!({"id": r.rec, "track": 0, "language": "en"}),
    )
    .unwrap();
    assert_eq!(gone["removed"], json!([{"track": 0, "language": "en"}]));
    assert!(!rec_file(&r, "track-0", "en").exists());
    assert!(rec_file(&r, "track-1", "en").is_file());
    let gone = ask(
        &r.s,
        "transcript_remove",
        json!({"id": r.rec, "track": "all"}),
    )
    .unwrap();
    assert_eq!(gone["removed"].as_array().unwrap().len(), 2);
    assert!(!rec_file(&r, "mix", "en").exists());
    assert!(r.s.catalog().item(&r.rec).unwrap().transcripts.is_empty());
}

/// A search finds text in any case, as whole words when asked, a phrase running over two
/// segments (both given), in one language, of one subject or kind, a page at a time.
#[test]
fn transcripts_are_searched() {
    let r = rig("lib-transcripts-search");
    r.fake.say(
        &format!("library:{}", r.item),
        &[
            (0, 1000, "Truck at the North"),
            (1000, 2000, "Gate, open it."),
            (2000, 3000, "A tailgate party"),
        ],
    );
    r.fake.say(
        &format!("library:{}/mix", r.rec),
        &[(0, 1500, "the gate is closed")],
    );
    made(
        &r.s,
        &ask(&r.s, "transcribe", json!({"id": r.item})).unwrap(),
    );
    made(
        &r.s,
        &ask(&r.s, "transcribe", json!({"id": r.rec})).unwrap(),
    );
    let search = |v: Value| ask(&r.s, "transcript_search", v).unwrap();
    let starts = |h: &Value| -> Vec<u64> {
        h["segments"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["start_ms"].as_u64().unwrap())
            .collect()
    };

    let a = search(json!({"text": "north gate"}));
    let hits = a["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["id"], json!(r.item));
    assert_eq!(hits[0]["path"], "Sunday/talk.wav");
    assert_eq!(hits[0]["title"], "talk");
    assert_eq!(starts(&hits[0]), [0, 1000]);

    // Whole words: not "tailgate"; anywhere: it too. In the library's order (the
    // recording's path first).
    let a = search(json!({"text": "GATE", "whole_word": true}));
    let hits = a["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0]["id"], json!(r.rec));
    assert_eq!(hits[0]["track"], "mix");
    assert_eq!(starts(&hits[1]), [1000]);
    let a = search(json!({"text": "gate", "in": "items"}));
    assert_eq!(starts(&a["hits"][0]), [1000, 2000]);
    assert_eq!(a["hits"].as_array().unwrap().len(), 1);
    let a = search(json!({"text": "gate", "id": r.rec}));
    assert_eq!(a["hits"].as_array().unwrap().len(), 1);
    assert!(
        search(json!({"text": "gate", "language": "es"}))["hits"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    // A page at a time.
    let p1 = search(json!({"text": "gate", "limit": 1}));
    assert_eq!(p1["hits"].as_array().unwrap().len(), 1);
    assert_eq!(p1["next"], 1);
    let p2 = search(json!({"text": "gate", "limit": 1, "from": 1}));
    assert_eq!(p2["hits"][0]["id"], json!(r.item));
    assert!(p2["next"].is_null());

    assert!(ask(&r.s, "transcript_search", json!({"text": "  "})).is_err());
    assert!(
        ask(
            &r.s,
            "transcript_search",
            json!({"text": "gate", "in": "sets"})
        )
        .is_err()
    );
    assert!(
        ask(
            &r.s,
            "transcript_search",
            json!({"text": "gate", "limit": 0})
        )
        .is_err()
    );
}

/// A language is `auto`, or a code of two or three small letters.
#[test]
fn a_languages_form() {
    assert!(language_form("es") && language_form("haw") && language_form(AUTO));
    assert!(!language_form("EN") && !language_form("e") && !language_form("engl"));
}

/// The job a `transcribe` answered: its number.
fn job_of(answer: &Value) -> u64 {
    answer["job"]["job"].as_u64().expect("a job")
}

/// Folder `from` copied to `to`, its files' times kept.
fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap().flatten() {
        let dest = to.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            copy_dir(&e.path(), &dest);
        } else {
            std::fs::copy(e.path(), &dest).unwrap();
            let t = e.metadata().unwrap().modified().unwrap();
            let f = std::fs::File::options().write(true).open(&dest).unwrap();
            f.set_modified(t).unwrap();
        }
    }
}

/// An Ogg Opus stream of `samples` samples (mono, 48 kHz), its end trimmed by its last
/// page.
fn opus_bytes(samples: u64) -> Vec<u8> {
    use idn_voice_audio::{Encoder, EncoderConfig, ogg};
    let mut enc = Encoder::new(EncoderConfig::music(false, 64)).unwrap();
    let look = enc.look_ahead() as u64;
    let frames = (samples + look).div_ceil(960);
    let mut packets = Vec::new();
    for f in 0..frames {
        let pcm: Vec<f32> = (0..960u64)
            .map(|i| 0.1 * ((f * 960 + i) as f32 * 0.05).sin())
            .collect();
        packets.push((enc.encode(&pcm).unwrap().to_vec(), 960u32));
    }
    ogg::stream(1, look as u16, 7, "test", &packets, look + samples).unwrap()
}

/// Removing every part of a recording (`"track": "all"`) stops every job of it, those of
/// parts with nothing kept yet too, waiting or under way, and counts them; another item's
/// job goes on.
#[test]
fn removing_all_of_a_recording_cancels_all_its_jobs() {
    let r = rig("lib-transcripts-remove-all");
    r.s.set_transcript_settings(TranscriptSettings {
        jobs_at_once: 2,
        ..Default::default()
    })
    .unwrap();
    r.fake.hold(true);
    let item = job_of(&ask(&r.s, "transcribe", json!({"id": r.item})).unwrap());
    let t0 = job_of(&ask(&r.s, "transcribe", json!({"id": r.rec, "track": 0})).unwrap());
    let t1 = job_of(&ask(&r.s, "transcribe", json!({"id": r.rec, "track": "1"})).unwrap());
    // (The item's and track 0's with the transcriber, track 1's waiting.)
    assert_eq!(r.fake.0.submitted.load(Ordering::Relaxed), 2);
    let gone = ask(
        &r.s,
        "transcript_remove",
        json!({"id": r.rec, "track": "all"}),
    )
    .unwrap();
    assert_eq!(gone["cancelled"], 2);
    assert_eq!(gone["removed"], json!([]));
    assert_eq!(gone["id"], json!(r.rec));
    assert_eq!(ended(&r.s, t0).state, JobState::Cancelled);
    assert_eq!(ended(&r.s, t1).state, JobState::Cancelled);
    assert!(!r.s.transcripts.jobs.job(item).unwrap().state.ended());
    r.fake.hold(false);
    assert_eq!(ended(&r.s, item).state, JobState::Done);
}

/// A recording's transcripts are found where they lie as soon as it is asked about: one
/// back from the trash, and a copy of its folder with them; neither made again.
#[test]
fn a_recordings_transcripts_are_found_in_its_folder() {
    let r = rig("lib-transcripts-found");
    made(
        &r.s,
        &ask(&r.s, "transcribe", json!({"id": r.rec})).unwrap(),
    );
    // Back from the trash, the tidy run meanwhile (it forgot those of the trash's).
    r.s.delete(&r.rec, "test", None).unwrap();
    r.s.transcripts_tidy();
    assert!(r.s.transcripts.parts_of(&r.rec).is_empty());
    r.s.restore(&r.rec).unwrap();
    assert_eq!(r.s.item(&r.rec).unwrap().transcripts, ["en"]);
    // A copy of its folder (its files' times kept): its transcripts with it.
    let lib = r.s.dir().to_owned();
    copy_dir(&lib.join("Recordings/Rec"), &lib.join("Recordings/Copy"));
    r.s.rescan();
    let copy = r.s.id_of("Recordings/Copy").unwrap();
    assert_eq!(r.s.catalog().item(&copy).unwrap().transcripts, ["en"]);
    let t = ask(&r.s, "transcript", json!({"id": copy})).unwrap();
    assert_eq!(t["transcript"]["text"], "hello world");
    let a = ask(&r.s, "transcribe", json!({"id": copy})).unwrap();
    assert!(a["job"].is_null());
    assert_eq!(a["transcript"]["text"], "hello world");
    assert_eq!(r.fake.0.submitted.load(Ordering::Relaxed), 1);
    let hits = ask(
        &r.s,
        "transcript_search",
        json!({"text": "hello", "id": copy}),
    )
    .unwrap();
    assert_eq!(hits["hits"].as_array().unwrap().len(), 1);
}

/// A recording's mix's transcript is of the mix it was made of: once a mixdown lands in
/// the exports it is no longer given (nor listed), and the tidy removes it; a track's the
/// same once its file changes. Made again of the mixdown, it is given.
#[test]
fn a_mix_or_track_transcript_is_of_the_sound_it_was_made_of() {
    let r = rig("lib-transcripts-mix-changed");
    made(
        &r.s,
        &ask(&r.s, "transcribe", json!({"id": r.rec})).unwrap(),
    );
    made(
        &r.s,
        &ask(&r.s, "transcribe", json!({"id": r.rec, "track": 0})).unwrap(),
    );
    let lib = r.s.dir().to_owned();
    let d = lib.join(crate::index::EXPORTS).join("Rec main");
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join("Main.wav"), wav_bytes(48_000, 1.0)).unwrap();
    let about = json!({"recording": "Rec", "edit": null, "from_s": 0.0, "to_s": 1.0,
        "files": [{"what": "main", "file": "Main.wav"}]});
    std::fs::write(d.join("export.json"), about.to_string()).unwrap();
    let e = ask(&r.s, "transcript", json!({"id": r.rec})).unwrap_err();
    assert!(e.contains("no transcript"), "{e}");
    assert!(r.s.catalog().item(&r.rec).unwrap().transcripts.is_empty());
    let hits = ask(&r.s, "transcript_search", json!({"text": "hello"})).unwrap();
    assert_eq!(
        hits["hits"].as_array().unwrap().len(),
        1,
        "the track's only"
    );
    assert!(ask(&r.s, "transcript", json!({"id": r.rec, "track": 0})).is_ok());
    // Track 0's file changed.
    std::fs::write(
        lib.join("Recordings/Rec/01 Vox.wav"),
        wav_bytes(48_000, 2.0),
    )
    .unwrap();
    assert!(ask(&r.s, "transcript", json!({"id": r.rec, "track": 0})).is_err());
    let facts = r.s.recording(&r.rec).unwrap();
    assert_eq!(facts["recording"]["transcripts"], json!([]));
    r.s.transcripts_tidy();
    assert!(!rec_file(&r, "mix", "en").exists());
    assert!(!rec_file(&r, "track-0", "en").exists());
    // Made again: of the mixdown.
    made(
        &r.s,
        &ask(&r.s, "transcribe", json!({"id": r.rec})).unwrap(),
    );
    assert!(ask(&r.s, "transcript", json!({"id": r.rec})).is_ok());
    assert_eq!(r.s.catalog().item(&r.rec).unwrap().transcripts, ["en"]);
    r.s.transcripts_tidy();
    assert!(rec_file(&r, "mix", "en").is_file());
}

/// A job is stopped by the transcriber it was handed to, after another took its place
/// and when the library closes; never by another with its number.
#[test]
fn a_job_is_stopped_where_it_was_handed() {
    let r = rig("lib-transcripts-swap");
    r.fake.hold(true);
    let first = job_of(&ask(&r.s, "transcribe", json!({"id": r.item})).unwrap());
    let other = Fake::default();
    other.hold(true);
    r.s.set_transcriber(Some(Arc::new(other.clone())));
    ask(&r.s, "transcript_cancel", json!({"job": first})).unwrap();
    assert_eq!(ended(&r.s, first).state, JobState::Cancelled);
    assert!(r.fake.0.cancelled.lock_ok().contains(&1));
    assert!(other.0.cancelled.lock_ok().is_empty());
    // One with `other`, then a third given: closing stops it with `other`.
    let second = job_of(&ask(&r.s, "transcribe", json!({"id": r.rec})).unwrap());
    assert_eq!(other.0.submitted.load(Ordering::Relaxed), 1);
    let third = Fake::default();
    r.s.set_transcriber(Some(Arc::new(third.clone())));
    assert!(!r.s.transcripts.jobs.job(second).unwrap().state.ended());
    let Rig { base, s, fake, .. } = r;
    s.close().unwrap();
    let end = Instant::now() + Duration::from_secs(10);
    while !other.0.cancelled.lock_ok().contains(&1) {
        assert!(
            Instant::now() < end,
            "stopped with the transcriber it was handed to"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(third.0.cancelled.lock_ok().is_empty());
    assert_eq!(fake.0.cancelled.lock_ok().len(), 1);
    fake.hold(false);
    other.hold(false);
    drop(base);
}

/// Bulk answers give the item's own id wherever it was found (asked by an alias), the id
/// as asked where it wasn't; as a single answer does.
#[test]
fn bulk_answers_give_the_items_own_id() {
    let r = rig("lib-transcripts-bulk-ids");
    let alias = "00000000000000a1";
    r.s.index.lock_ok().put_alias(alias, &r.item);
    made(
        &r.s,
        &ask(&r.s, "transcribe", json!({"id": alias})).unwrap(),
    );
    let one = ask(&r.s, "transcribe", json!({"id": alias})).unwrap();
    assert_eq!(one["id"], json!(r.item));
    let bulk = ask(
        &r.s,
        "transcribe",
        json!({"subjects": [{"id": alias}, {"id": alias, "track": 1},
            {"id": "ffffffffffffff01"}]}),
    )
    .unwrap();
    assert_eq!(bulk["kept"], json!([{"id": r.item}]));
    assert_eq!(bulk["refused"][0]["id"], json!(r.item));
    assert_eq!(bulk["refused"][0]["track"], 1);
    assert_eq!(bulk["refused"][1]["id"], "ffffffffffffff01");
    assert_eq!(bulk["refused"][1]["why"], "no such item");
}

/// The jobs list keeps the jobs that ended last, whatever their numbers.
#[test]
fn the_jobs_that_ended_last_are_listed() {
    let r = rig("lib-transcripts-ended");
    r.s.set_transcriber(None);
    let s = Subject {
        id: r.item.clone(),
        part: Part::Item,
    };
    let jobs: Vec<u64> = (0..202)
        .map(|_| {
            let asked = Asked {
                subject: s.clone(),
                duration_ms: None,
                of: None,
            };
            let jobs = &r.s.transcripts.jobs;
            jobs.enqueue(asked, "en", "small", "test", false).job
        })
        .collect();
    // Ended from the newest to the oldest: the two newest ended first, and go.
    for j in jobs.iter().rev() {
        assert!(r.s.transcripts.jobs.cancel_job(*j));
    }
    let list = r.s.transcripts.jobs.list();
    assert_eq!(list.len(), 200);
    assert_eq!(list[0].job, jobs[0], "the one that ended last first");
    assert!(r.s.transcripts.jobs.job(jobs[201]).is_none());
    assert!(r.s.transcripts.jobs.job(jobs[200]).is_none());
    assert!(r.s.transcripts.jobs.job(jobs[199]).is_some());
}

/// An Ogg Opus item is read a page at a time (pages over the reads' ends), its pre-skip
/// dropped and its end where its last page says; one cut short fails, saying so.
#[test]
fn an_ogg_opus_item_is_read_a_piece_at_a_time() {
    let r = rig("lib-transcripts-opus");
    let b = opus_bytes(8 * 48_000);
    assert!(b.len() > 3 * 4096, "more than a few reads");
    let id = add(&r.base, &r.s, "hymn.opus", &b);
    made(&r.s, &ask(&r.s, "transcribe", json!({"id": id})).unwrap());
    let read = r.fake.0.read.lock_ok().clone();
    let got = read
        .iter()
        .find(|x| x.0 == format!("library:{id}"))
        .cloned()
        .unwrap();
    assert_eq!((got.1, got.2), (48_000, 8 * 48_000));
    // (Cut inside a page's header, past the middle.)
    let page = (b.len() / 2..b.len() - 4)
        .find(|&i| &b[i..i + 4] == b"OggS")
        .unwrap();
    let cut = add(&r.base, &r.s, "cut.opus", &b[..page + 10]);
    let j = ended(
        &r.s,
        job_of(&ask(&r.s, "transcribe", json!({"id": cut})).unwrap()),
    );
    assert_eq!(j.state, JobState::Failed);
    assert!(
        j.error.as_deref().unwrap_or("").contains("ogg"),
        "{:?}",
        j.error
    );
}

/// A transcriber that keeps the jobs it is handed for the test to run by hand.
#[derive(Default)]
struct ByHand(Mutex<Vec<TranscribeJob>>);

impl Transcriber for ByHand {
    fn models(&self) -> Vec<TranscriberModel> {
        Vec::new()
    }

    fn resolve(&self, language: &str, _: Option<&str>) -> Result<(String, String), String> {
        Ok((language.to_owned(), "small".to_owned()))
    }

    fn submit(&self, job: TranscribeJob) -> Result<u64, String> {
        let mut g = self.0.lock_ok();
        g.push(job);
        Ok(g.len() as u64)
    }

    fn cancel(&self, _: u64) -> bool {
        true
    }
}

/// `v` as text, each of its times (`…_ms`, a number) as `"T"`.
fn timeless(v: &Value) -> String {
    let mut v = v.clone();
    if let Some(o) = v.as_object_mut() {
        for (k, x) in o.iter_mut() {
            if k.ends_with("_ms") && x.is_i64() {
                *x = json!("T");
            }
        }
    }
    v.to_string()
}

/// A job as the requests and the changes feed give it, in each of its states, to the
/// letter: programs read them.
#[test]
fn a_jobs_json_in_each_state() {
    let r = rig("lib-transcripts-json");
    let hand = Arc::new(ByHand::default());
    r.s.set_transcriber(Some(hand.clone()));
    r.s.set_transcript_settings(TranscriptSettings {
        jobs_at_once: 2,
        ..Default::default()
    })
    .unwrap();
    let asked = |mut v: Value| {
        v["as"] = json!({"user": "ann"});
        ask(&r.s, "transcribe", v).unwrap()["job"].clone()
    };
    let item = asked(json!({"id": r.item}));
    let mix = asked(json!({"id": r.rec}));
    let track = asked(json!({"id": r.rec, "track": 1}));
    let (i, c) = (&r.item, &r.rec);
    assert_eq!(
        timeless(&item),
        format!(
            r#"{{"by":"ann","ended_ms":null,"error":null,"id":"{i}","job":1,"language":"en","model":"small","progress":0.0,"queued_ms":"T","started_ms":null,"state":"queued","text":""}}"#
        )
    );
    assert_eq!(
        timeless(&mix),
        format!(
            r#"{{"by":"ann","ended_ms":null,"error":null,"id":"{c}","job":2,"language":"en","model":"small","progress":0.0,"queued_ms":"T","started_ms":null,"state":"queued","text":"","track":"mix"}}"#
        )
    );
    assert_eq!(track["track"], json!(1));
    let cancelled = ask(&r.s, "transcript_cancel", json!({"job": 3})).unwrap();
    assert_eq!(
        timeless(&cancelled["job"]),
        format!(
            r#"{{"by":"ann","ended_ms":"T","error":"cancelled","id":"{c}","job":3,"language":"en","model":"small","progress":0.0,"queued_ms":"T","started_ms":null,"state":"cancelled","text":"","track":1}}"#
        )
    );
    let mut jobs = std::mem::take(&mut *hand.0.lock_ok());
    assert_eq!(jobs.len(), 2, "two at a time");
    let (second, first) = (jobs.pop().unwrap(), jobs.pop().unwrap());
    (first.progress)(0.25, "so");
    let listed = || ask(&r.s, "transcript_jobs", json!({})).unwrap()["jobs"].clone();
    assert_eq!(
        timeless(&listed()[0]),
        format!(
            r#"{{"by":"ann","ended_ms":null,"error":null,"id":"{i}","job":1,"language":"en","model":"small","progress":0.25,"queued_ms":"T","started_ms":"T","state":"running","text":"so"}}"#
        )
    );
    (first.done)(Ok(Transcript {
        language: "en".into(),
        model: "small".into(),
        made_ms: 1,
        duration_ms: 1000,
        text: "so it is".into(),
        segments: Vec::new(),
    }));
    (second.done)(Err("the worker ended".into()));
    // (Those ended: the last to end first.)
    let ended = listed();
    assert_eq!(
        timeless(&ended[0]),
        format!(
            r#"{{"by":"ann","ended_ms":"T","error":"the worker ended","id":"{c}","job":2,"language":"en","model":"small","progress":0.0,"queued_ms":"T","started_ms":null,"state":"failed","text":"","track":"mix"}}"#
        )
    );
    assert_eq!(
        timeless(&ended[1]),
        format!(
            r#"{{"by":"ann","ended_ms":"T","error":null,"id":"{i}","job":1,"language":"en","model":"small","progress":1.0,"queued_ms":"T","started_ms":"T","state":"done","text":"so it is"}}"#
        )
    );
    assert_eq!(ended[2]["job"], 3);
    // On the feed.
    let (ch, _, _) = r.s.changes(0, Duration::ZERO);
    let told: Vec<String> = ch
        .iter()
        .filter(|c| c.kind == "transcript")
        .filter_map(|c| c.detail.as_ref().map(Value::to_string))
        .collect();
    let event = |job: u64, state: &str, progress: &str, error: &str, track: &str| {
        format!(
            r#"{{"by":"ann","error":{error},"job":{job},"language":"en","model":"small","progress":{progress},"state":"{state}"{track}}}"#
        )
    };
    let (mix, one) = (r#","track":"mix""#, r#","track":1"#);
    assert_eq!(
        told,
        [
            event(1, "queued", "0.0", "null", ""),
            event(2, "queued", "0.0", "null", mix),
            event(3, "queued", "0.0", "null", one),
            event(3, "cancelled", "0.0", r#""cancelled""#, one),
            event(1, "running", "0.25", "null", ""),
            event(1, "done", "1.0", "null", ""),
            event(2, "failed", "0.0", r#""the worker ended""#, mix),
        ]
    );
}
