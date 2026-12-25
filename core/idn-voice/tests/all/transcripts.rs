//! Recordings' transcripts, made on request by the host's transcriber (a fake here that
//! reads the sound through and writes a text the test chose): kept and given at once after,
//! queued one at a time, cancelled, failed with the reason, removed with their recording,
//! asked for a range in one call, and searched.

use crate::voice::login;
#[cfg(feature = "opus")]
use crate::voice::make_channel;
use idn_common::sync::LockOk as _;
use idn_voice::store::Transmission;
use idn_voice::{Host, User, Voice, VoiceConfig};
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[cfg(feature = "opus")]
use idn_voice::transcripts::CANCELLED;
#[cfg(feature = "opus")]
use idn_voice::{
    OpenPcm, TranscribeJob, Transcriber, TranscriberModel, Transcript, TranscriptSegment,
};
#[cfg(feature = "opus")]
use std::collections::HashMap;
#[cfg(feature = "opus")]
use std::sync::Condvar;
#[cfg(feature = "opus")]
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::SeqCst};

/// What Voice audited.
#[derive(Default)]
struct Site {
    audit: Mutex<Vec<(String, String, Value)>>,
    /// The `transcript` events published.
    #[cfg_attr(not(feature = "opus"), allow(dead_code))]
    events: Mutex<Vec<Value>>,
}

struct SiteHost(Arc<Site>);

impl Host for SiteHost {
    fn session_user(&self, _: &axum::http::HeaderMap) -> Option<User> {
        None
    }
    fn login(
        &self,
        name: &str,
        password: &str,
        _: std::net::IpAddr,
    ) -> Result<User, idn_voice::LoginRefused> {
        self.users()
            .into_iter()
            .find(|u| u.name == name && password == format!("pw-{name}"))
            .ok_or(idn_voice::LoginRefused::Wrong)
    }
    fn users(&self) -> Vec<User> {
        vec![
            User::with_role("ann", "admin", true),
            User::with_role("bob", "operator", false),
        ]
    }
    fn audit(&self, who: &str, action: &str, detail: Value) {
        self.0
            .audit
            .lock_ok()
            .push((who.into(), action.into(), detail));
    }
    fn publish(&self, topic: &str, body: &Value, _: bool) {
        if topic == "events" && body["event"] == "transcript" {
            self.0.events.lock_ok().push(body.clone());
        }
    }
}

async fn server() -> (SocketAddr, Voice, Arc<Site>) {
    let dir = idn_common::testing::TempDir::new("voice-test-transcripts");
    let mut cfg = VoiceConfig::new(dir.to_path_buf());
    cfg.cert_sha256 = None;
    cfg.urls = vec![];
    let site = Arc::new(Site::default());
    let v = Voice::start(cfg, Arc::new(SiteHost(site.clone()))).unwrap();
    let app = axum::Router::new().nest("/voice", v.router());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        let _dir = dir;
        axum::serve(l, app.into_make_service_with_connect_info::<SocketAddr>())
            .await
            .unwrap();
    });
    (addr, v, site)
}

/// A JSON request with the page's header and `cookie`: (status, body).
async fn call(
    addr: SocketAddr,
    method: &str,
    path: &str,
    cookie: &str,
    body: Value,
) -> (u16, Value) {
    let (status, out) = call_bytes(addr, method, path, cookie, body).await;
    (status, serde_json::from_slice(&out).unwrap_or(Value::Null))
}

/// [`call`], its answer's body as it came.
async fn call_bytes(
    addr: SocketAddr,
    method: &str,
    path: &str,
    cookie: &str,
    body: Value,
) -> (u16, Vec<u8>) {
    let b = body.to_string();
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nX-IDN-Voice: 1\r\nCookie: {cookie}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}",
        b.len()
    );
    s.write_all(req.as_bytes()).await.unwrap();
    let mut out = Vec::new();
    s.read_to_end(&mut out).await.unwrap();
    let at = out.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&out[..at]).into_owned();
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    // (Small answers, and an export with its length: never chunked here.)
    (status, out[at + 4..].to_vec())
}

/// The recordings listed.
async fn listed(addr: SocketAddr, admin: &str) -> Vec<Value> {
    let (st, v) = call(addr, "GET", "/voice/api/recordings", admin, json!({})).await;
    assert_eq!(st, 200, "{v}");
    v.as_array().cloned().unwrap_or_default()
}

/// Waits (10 s at most) until `done` holds.
#[cfg_attr(not(feature = "opus"), allow(dead_code))]
async fn until(what: &str, mut done: impl AsyncFnMut() -> bool) {
    let end = std::time::Instant::now() + Duration::from_secs(10);
    while !done().await {
        assert!(std::time::Instant::now() < end, "{what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// What Voice audited for `action`, waited for a while.
#[cfg_attr(not(feature = "opus"), allow(dead_code))]
async fn audited(site: &Site, action: &str) -> Option<Value> {
    for _ in 0..60 {
        let found = site
            .audit
            .lock_ok()
            .iter()
            .find(|(_, a, _)| a == action)
            .map(|(_, _, d)| d.clone());
        if found.is_some() {
            return found;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    None
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

/// A recording as the hub makes one: its file (a packet each 20 ms), then its entry; its id.
fn record(v: &Voice, channel: Option<u64>, from: &str, start_ms: i64, packets: &[Vec<u8>]) -> u64 {
    let t = Transmission {
        channel: channel.map(|c| c as u32),
        from: from.into(),
        start_ms,
        ..Default::default()
    };
    record_as(v, t, packets)
}

/// [`record`], its entry as `t` says (its number, frames and end set here).
fn record_as(v: &Voice, t: Transmission, packets: &[Vec<u8>]) -> u64 {
    let id = v.hub.store.next_transmission().unwrap();
    let mut file = Vec::new();
    for (i, p) in packets.iter().enumerate() {
        file.extend_from_slice(&(i as u32 * 20).to_le_bytes());
        file.extend_from_slice(&(p.len() as u16).to_le_bytes());
        file.extend_from_slice(p);
    }
    let path = idn_voice::record::path(&v.hub.dir, id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, file).unwrap();
    let t = Transmission {
        id,
        end_ms: t.start_ms + packets.len() as i64 * 20,
        frames: packets.len() as u32,
        ..t
    };
    v.hub.store.put_transmission_when_recorded(move || Some(t));
    v.hub.store.flush().unwrap();
    id
}

/// Fake packets (CELT, 20 ms, 3 bytes): for what needs no sound.
fn fake(n: usize) -> Vec<Vec<u8>> {
    (0..n).map(|i| vec![0xF8, i as u8, 1]).collect()
}

/// Opus packets of `secs` of a quiet tone, 20 ms each.
#[cfg(feature = "opus")]
fn tone(secs: f32) -> Vec<Vec<u8>> {
    let mut enc =
        idn_voice_audio::Encoder::new(idn_voice_audio::EncoderConfig::handset(48_000, 0)).unwrap();
    let n = (secs * 50.0).round() as usize;
    (0..n)
        .map(|k| {
            let f: Vec<f32> = (0..960)
                .map(|i| {
                    let t = (k * 960 + i) as f32 / 48_000.0;
                    0.1 * (std::f32::consts::TAU * 440.0 * t).sin()
                })
                .collect();
            enc.encode(&f).unwrap().to_vec()
        })
        .collect()
}

/// A transcriber as a host's would be, without a model: each job on a thread of its own,
/// its recording's sound read through, its text the one the test set for it (parts
/// apart by ` | `, a second each; `FAIL` fails as a worker that died would). Jobs wait
/// while `hold` is set.
#[cfg(feature = "opus")]
#[derive(Default)]
struct Fake {
    texts: Mutex<HashMap<u64, String>>,
    /// The recordings, in the order they were run.
    ran: Mutex<Vec<u64>>,
    hold: Mutex<bool>,
    wake: Condvar,
    stops: Mutex<HashMap<u64, Arc<AtomicBool>>>,
    submitted: AtomicU64,
    started: AtomicUsize,
    running: AtomicUsize,
    most_running: AtomicUsize,
}

#[cfg(feature = "opus")]
const MODELS: [(&str, bool); 2] = [("base.en", true), ("small", false)];

#[cfg(feature = "opus")]
impl Fake {
    fn new() -> Arc<Fake> {
        Arc::new(Fake::default())
    }

    fn text(&self, clip: u64, text: &str) {
        self.texts.lock_ok().insert(clip, text.into());
    }

    fn hold(&self, on: bool) {
        *self.hold.lock_ok() = on;
        self.wake.notify_all();
    }

    fn run(
        &self,
        language: &str,
        model: &str,
        label: &str,
        source: OpenPcm,
        progress: &(dyn Fn(f32, &str) + Send + Sync),
        stop: &AtomicBool,
    ) -> Result<Transcript, String> {
        {
            let mut held = self.hold.lock_ok();
            while *held && !stop.load(SeqCst) {
                held = self.wake.wait(held).unwrap();
            }
        }
        if stop.load(SeqCst) {
            return Err(CANCELLED.into());
        }
        let n = self.running.fetch_add(1, SeqCst) + 1;
        self.most_running.fetch_max(n, SeqCst);
        self.started.fetch_add(1, SeqCst);
        let r = self.write_out(language, model, label, source, progress);
        self.running.fetch_sub(1, SeqCst);
        r
    }

    fn write_out(
        &self,
        language: &str,
        model: &str,
        label: &str,
        source: OpenPcm,
        progress: &(dyn Fn(f32, &str) + Send + Sync),
    ) -> Result<Transcript, String> {
        progress(0.0, "");
        let mut pcm = source().map_err(|e| e.to_string())?;
        let rate = pcm.rate() as u64;
        let (mut buf, mut samples) = (vec![0f32; 4800], 0u64);
        loop {
            let k = pcm.fill(&mut buf).map_err(|e| e.to_string())?;
            samples += k as u64;
            if k < buf.len() {
                break;
            }
        }
        progress(0.5, "so far");
        let clip: u64 = label.strip_prefix("voice:").unwrap().parse().unwrap();
        self.ran.lock_ok().push(clip);
        let text = self.texts.lock_ok().get(&clip).cloned().unwrap_or_default();
        if text == "FAIL" {
            return Err("the worker ended (killed by a signal)".into());
        }
        let parts: Vec<&str> = text.split(" | ").filter(|p| !p.is_empty()).collect();
        Ok(Transcript {
            // (What `auto` hears in this fake.)
            language: if language == "auto" { "es" } else { language }.into(),
            model: model.into(),
            made_ms: now_ms(),
            duration_ms: samples * 1000 / rate,
            text: parts.join(" "),
            segments: parts
                .iter()
                .enumerate()
                .map(|(i, p)| TranscriptSegment {
                    start_ms: i as u64 * 1000,
                    end_ms: (i as u64 + 1) * 1000,
                    text: (*p).into(),
                })
                .collect(),
        })
    }
}

#[cfg(feature = "opus")]
struct FakeTranscriber(Arc<Fake>);

#[cfg(feature = "opus")]
impl Transcriber for FakeTranscriber {
    fn models(&self) -> Vec<TranscriberModel> {
        MODELS
            .iter()
            .map(|(n, e)| TranscriberModel {
                name: (*n).into(),
                english_only: *e,
            })
            .collect()
    }

    fn resolve(&self, language: &str, model: Option<&str>) -> Result<(String, String), String> {
        let installed = "installed: base.en, small";
        if !["en", "es", "auto"].contains(&language) {
            return Err(format!("no model here hears {language:?} ({installed})"));
        }
        let model = model.unwrap_or(if language == "en" { "base.en" } else { "small" });
        match MODELS.iter().find(|(n, _)| *n == model) {
            None => Err(format!("model {model:?} is not installed ({installed})")),
            Some((_, true)) if language != "en" => {
                Err(format!("{model} hears English only ({installed})"))
            }
            Some(_) => Ok((language.to_owned(), model.to_owned())),
        }
    }

    fn submit(&self, job: TranscribeJob) -> Result<u64, String> {
        let id = self.0.submitted.fetch_add(1, SeqCst) + 1;
        let stop = Arc::new(AtomicBool::new(false));
        self.0.stops.lock_ok().insert(id, stop.clone());
        let f = self.0.clone();
        std::thread::spawn(move || {
            let TranscribeJob {
                language,
                model,
                label,
                source,
                progress,
                done,
                ..
            } = job;
            let r = f.run(&language, &model, &label, source, &*progress, &stop);
            f.stops.lock_ok().remove(&id);
            done(r);
        });
        Ok(id)
    }

    fn cancel(&self, id: u64) -> bool {
        let was = self
            .0
            .stops
            .lock_ok()
            .get(&id)
            .map(|s| s.swap(true, SeqCst));
        self.0.wake.notify_all();
        was == Some(false)
    }
}

/// A server with the fake transcriber.
#[cfg(feature = "opus")]
async fn with_fake() -> (SocketAddr, Voice, Arc<Site>, Arc<Fake>) {
    let (addr, v, site) = server().await;
    let fake = Fake::new();
    v.set_transcriber(Some(Arc::new(FakeTranscriber(fake.clone()))));
    (addr, v, site, fake)
}

/// Recording `id`'s transcript in `language` once made, and its job ended (kept a moment
/// before the job is marked done).
#[cfg(feature = "opus")]
async fn made(addr: SocketAddr, admin: &str, id: u64, language: &str) -> Value {
    let url = format!("/voice/api/recordings/{id}/transcript?language={language}");
    let mut last = Value::Null;
    until("the transcript made", async || {
        let (st, t) = call(addr, "GET", &url, admin, json!({})).await;
        last = t;
        st == 200
    })
    .await;
    until("its job ended", async || {
        job_states(addr, admin, id)
            .await
            .iter()
            .all(|s| s != "queued" && s != "running")
    })
    .await;
    last["transcript"].clone()
}

/// The state of every job of recording `id`, newest first among those ended.
#[cfg(feature = "opus")]
async fn job_states(addr: SocketAddr, admin: &str, id: u64) -> Vec<String> {
    let (st, j) = call(
        addr,
        "GET",
        "/voice/api/recordings/transcripts/jobs",
        admin,
        json!({}),
    )
    .await;
    assert_eq!(st, 200, "{j}");
    j["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|j| j["clip"] == id)
        .map(|j| j["state"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn without_a_transcriber_none_is_made_but_kept_ones_still_read() {
    let (addr, v, _) = server().await;
    let ann = login(addr, "ann").await;
    let id = record(&v, Some(1), "ann", now_ms() - 5000, &fake(5));
    let url = format!("/voice/api/recordings/{id}/transcript");
    let (st, e) = call(addr, "POST", &url, &ann, json!({})).await;
    assert_eq!(st, 501, "{e}");
    assert!(e["error"].as_str().is_some_and(|e| !e.is_empty()), "{e}");
    let (st, _) = call(
        addr,
        "POST",
        "/voice/api/recordings/transcripts",
        &ann,
        json!({"ids": [id]}),
    )
    .await;
    assert_eq!(st, 501);
    let (st, _) = call(
        addr,
        "GET",
        "/voice/api/recordings/transcripts/jobs",
        &ann,
        json!({}),
    )
    .await;
    assert_eq!(st, 501);
    // Reading, searching and the list need none.
    let (st, e) = call(addr, "GET", &url, &ann, json!({})).await;
    assert_eq!(st, 404, "{e}");
    let (st, hits) = call(
        addr,
        "GET",
        "/voice/api/recordings/search?text=gate",
        &ann,
        json!({}),
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(hits, json!([]));
    assert_eq!(listed(addr, &ann).await[0]["transcripts"], json!([]));
    // Kept by a transcriber before: given and found.
    let t = idn_voice::Transcript {
        language: "en".into(),
        model: "base.en".into(),
        made_ms: now_ms(),
        duration_ms: 100,
        text: "north gate".into(),
        segments: vec![idn_voice::TranscriptSegment {
            start_ms: 0,
            end_ms: 100,
            text: "north gate".into(),
        }],
    };
    assert!(v.hub.store.put_transcript(id, &t).unwrap());
    let (st, got) = call(addr, "GET", &url, &ann, json!({})).await;
    assert_eq!(st, 200, "{got}");
    assert_eq!(got["transcript"]["text"], "north gate");
    let (_, hits) = call(
        addr,
        "GET",
        "/voice/api/recordings/search?text=gate",
        &ann,
        json!({}),
    )
    .await;
    assert_eq!(hits[0]["id"], id);
}

#[cfg(feature = "opus")]
#[tokio::test(flavor = "multi_thread")]
async fn a_transcript_is_made_once_then_given_at_once() {
    let (addr, v, site, fake) = with_fake().await;
    let ann = login(addr, "ann").await;
    let bob = login(addr, "bob").await;
    let id = record(&v, Some(1), "ann", now_ms() - 60_000, &tone(1.0));
    fake.text(id, "Truck at the north gate | Gate is open");
    let url = format!("/voice/api/recordings/{id}/transcript");
    let (st, _) = call(addr, "POST", &url, &bob, json!({})).await;
    assert_eq!(st, 403);
    let (st, j) = call(addr, "POST", &url, &ann, json!({})).await;
    assert_eq!(st, 202, "{j}");
    assert_eq!(j["id"], id);
    assert_eq!(j["job"]["language"], "en");
    assert_eq!(j["job"]["model"], "base.en");
    let a = audited(&site, "voice.recording.transcript").await.unwrap();
    assert_eq!(a["id"], id);
    let t = made(addr, &ann, id, "en").await;
    assert_eq!(t["language"], "en");
    assert_eq!(t["model"], "base.en");
    assert_eq!(t["text"], "Truck at the north gate Gate is open");
    assert_eq!(
        t["segments"],
        json!([
            {"start_ms": 0, "end_ms": 1000, "text": "Truck at the north gate"},
            {"start_ms": 1000, "end_ms": 2000, "text": "Gate is open"},
        ])
    );
    // The whole recording was read: about its second.
    let d = t["duration_ms"].as_u64().unwrap();
    assert!((900..=1100).contains(&d), "{d}");
    assert_eq!(listed(addr, &ann).await[0]["transcripts"], json!(["en"]));
    assert_eq!(job_states(addr, &ann, id).await, ["done"]);
    // Asked again: kept, given at once, not made again.
    let (st, again) = call(addr, "POST", &url, &ann, json!({})).await;
    assert_eq!(st, 200, "{again}");
    assert_eq!(again["transcript"], t);
    assert_eq!(fake.started.load(SeqCst), 1);
    // Unless asked to.
    let (st, _) = call(addr, "POST", &url, &ann, json!({"again": true})).await;
    assert_eq!(st, 202);
    until("made again", async || fake.started.load(SeqCst) == 2).await;
    until("ended again", async || {
        job_states(addr, &ann, id).await == ["done", "done"]
    })
    .await;
    // `auto` with one kept: that one, whatever its language.
    let (st, kept) = call(addr, "POST", &url, &ann, json!({"language": "auto"})).await;
    assert_eq!(st, 200, "{kept}");
    assert_eq!(kept["transcript"]["language"], "en");
    // Made again by ear: kept as the language heard, beside the other.
    let (st, _) = call(
        addr,
        "POST",
        &url,
        &ann,
        json!({"language": "auto", "again": true}),
    )
    .await;
    assert_eq!(st, 202);
    let es = made(addr, &ann, id, "es").await;
    assert_eq!(es["model"], "small");
    assert_eq!(
        listed(addr, &ann).await[0]["transcripts"],
        json!(["en", "es"])
    );
    // Refused: a language or model the host hasn't (saying what it has), a malformed
    // one, an unknown field, no such recording.
    for (body, why) in [
        (json!({"language": "xx"}), "installed"),
        (json!({"model": "large-v3"}), "installed"),
        (
            json!({"language": "es", "model": "base.en"}),
            "English only",
        ),
        (json!({"language": "EN!"}), "language"),
        (json!({"model": "../x"}), "model"),
        (json!({"languages": "en"}), "body"),
    ] {
        let (st, e) = call(addr, "POST", &url, &ann, body.clone()).await;
        assert_eq!(st, 400, "{body}: {e}");
        assert!(e["error"].as_str().unwrap().contains(why), "{body}: {e}");
    }
    let (st, _) = call(
        addr,
        "POST",
        "/voice/api/recordings/9999/transcript",
        &ann,
        json!({}),
    )
    .await;
    assert_eq!(st, 404);
    // None in a language never asked.
    let (st, _) = call(addr, "GET", &format!("{url}?language=fr"), &ann, json!({})).await;
    assert_eq!(st, 404);
    assert!(fake.most_running.load(SeqCst) <= 1);
}

#[cfg(feature = "opus")]
#[tokio::test(flavor = "multi_thread")]
async fn jobs_wait_their_turn_and_are_cancelled() {
    let (addr, v, site, fake) = with_fake().await;
    let ann = login(addr, "ann").await;
    let mut s = v.hub.settings();
    s.transcript_queue = 2;
    v.hub.put_settings(s).unwrap();
    let at = now_ms() - 60_000;
    let a = record(&v, Some(1), "ann", at, &tone(0.2));
    let b = record(&v, Some(1), "ann", at + 1000, &tone(0.2));
    let c = record(&v, Some(1), "ann", at + 2000, &tone(0.2));
    fake.hold(true);
    let ask = |id: u64| format!("/voice/api/recordings/{id}/transcript");
    let (st, ja) = call(addr, "POST", &ask(a), &ann, json!({})).await;
    assert_eq!(st, 202, "{ja}");
    let (st, jb) = call(addr, "POST", &ask(b), &ann, json!({})).await;
    assert_eq!(st, 202, "{jb}");
    // The same asked again: the job under way, not another.
    let (st, again) = call(addr, "POST", &ask(a), &ann, json!({})).await;
    assert_eq!(st, 202);
    assert_eq!(again["job"]["job"], ja["job"]["job"]);
    // The queue is full.
    let (st, e) = call(addr, "POST", &ask(c), &ann, json!({})).await;
    assert_eq!(st, 429, "{e}");
    // One at a time: the second waits in Voice's queue, not handed over yet.
    assert_eq!(fake.submitted.load(SeqCst), 1);
    let (st, list) = call(
        addr,
        "GET",
        "/voice/api/recordings/transcripts/jobs",
        &ann,
        json!({}),
    )
    .await;
    assert_eq!(st, 200, "{list}");
    assert_eq!(list["waiting"], 2);
    assert_eq!(list["queue"], 2);
    assert_eq!(list["jobs_at_once"], 1);
    assert_eq!(list["models"][1]["name"], "small");
    // While under way: its job.
    let (st, g) = call(addr, "GET", &ask(a), &ann, json!({})).await;
    assert_eq!(st, 202, "{g}");
    // The waiting one cancelled at once; again: it has ended.
    let job_b = jb["job"]["job"].as_u64().unwrap();
    let cancel = format!("/voice/api/recordings/transcripts/jobs/{job_b}");
    let (st, j) = call(addr, "DELETE", &cancel, &ann, json!({})).await;
    assert_eq!(st, 200, "{j}");
    assert_eq!(j["job"]["state"], "cancelled");
    assert!(
        audited(&site, "voice.recording.transcript.cancel")
            .await
            .is_some()
    );
    let (st, _) = call(addr, "DELETE", &cancel, &ann, json!({})).await;
    assert_eq!(st, 409);
    let (st, _) = call(
        addr,
        "DELETE",
        "/voice/api/recordings/transcripts/jobs/9999",
        &ann,
        json!({}),
    )
    .await;
    assert_eq!(st, 404);
    // The one with the transcriber, by removing its transcript: stopped there.
    let (st, r) = call(addr, "DELETE", &ask(a), &ann, json!({})).await;
    assert_eq!(st, 200, "{r}");
    assert_eq!(r["cancelled"], 1);
    assert_eq!(r["removed"], json!([]));
    until("a cancelled", async || {
        job_states(addr, &ann, a).await == ["cancelled"]
    })
    .await;
    assert_eq!(fake.started.load(SeqCst), 0);
    // Room again: the next is taken and made.
    fake.hold(false);
    let (st, _) = call(addr, "POST", &ask(c), &ann, json!({})).await;
    assert_eq!(st, 202);
    made(addr, &ann, c, "en").await;
    assert!(fake.most_running.load(SeqCst) <= 1);
}

#[cfg(feature = "opus")]
#[tokio::test(flavor = "multi_thread")]
async fn a_recording_asked_by_itself_goes_before_a_call_for_many() {
    let (addr, v, _, fake) = with_fake().await;
    let ann = login(addr, "ann").await;
    let mut s = v.hub.settings();
    s.transcript_queue = 5;
    v.hub.put_settings(s).unwrap();
    let at = now_ms() - 60_000;
    let ids: Vec<u64> = (0..6)
        .map(|i| record(&v, Some(1), "ann", at + i * 1000, &tone(0.2)))
        .collect();
    fake.hold(true);
    // The call for many leaves one of the queue's five places.
    let bulk = "/voice/api/recordings/transcripts";
    let (st, r) = call(addr, "POST", bulk, &ann, json!({"ids": ids[..5]})).await;
    assert_eq!(st, 200, "{r}");
    assert_eq!(r["queued"].as_array().unwrap().len(), 4);
    assert_eq!(r["full"], true);
    let ask = |id: u64| format!("/voice/api/recordings/{id}/transcript");
    let (st, one) = call(addr, "POST", &ask(ids[5]), &ann, json!({})).await;
    assert_eq!(st, 202, "{one}");
    // One of the call's own, asked by itself: the same job, moved up, the queue full or not.
    let (st, up) = call(addr, "POST", &ask(ids[3]), &ann, json!({})).await;
    assert_eq!(st, 202, "{up}");
    assert_eq!(up["job"]["job"], r["queued"][3]["job"]);
    let (st, e) = call(addr, "POST", &ask(ids[4]), &ann, json!({})).await;
    assert_eq!(st, 429, "{e}");
    // Listed in the order they run: the one with the transcriber stays first.
    let order = [ids[0], ids[5], ids[3], ids[1], ids[2]];
    let (st, l) = call(addr, "GET", &format!("{bulk}/jobs"), &ann, json!({})).await;
    assert_eq!(st, 200, "{l}");
    let listed: Vec<u64> = l["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|j| j["clip"].as_u64().unwrap())
        .collect();
    assert_eq!(listed, order);
    fake.hold(false);
    until("all run", async || fake.ran.lock_ok().len() == 5).await;
    assert_eq!(*fake.ran.lock_ok(), order);
}

#[cfg(feature = "opus")]
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_job_says_why_and_the_next_one_runs() {
    let (addr, v, _, fake) = with_fake().await;
    let ann = login(addr, "ann").await;
    let at = now_ms() - 60_000;
    let a = record(&v, Some(1), "ann", at, &tone(0.2));
    let b = record(&v, Some(1), "ann", at + 1000, &tone(0.2));
    fake.text(a, "FAIL");
    fake.text(b, "all clear");
    for id in [a, b] {
        let (st, _) = call(
            addr,
            "POST",
            &format!("/voice/api/recordings/{id}/transcript"),
            &ann,
            json!({}),
        )
        .await;
        assert_eq!(st, 202);
    }
    assert_eq!(made(addr, &ann, b, "en").await["text"], "all clear");
    assert_eq!(job_states(addr, &ann, a).await, ["failed"]);
    let (st, e) = call(
        addr,
        "GET",
        &format!("/voice/api/recordings/{a}/transcript"),
        &ann,
        json!({}),
    )
    .await;
    assert_eq!(st, 404);
    assert!(e["error"].as_str().unwrap().contains("worker ended"), "{e}");
    // A recording whose sound is gone fails with the reason too.
    let c = record(&v, Some(1), "ann", at + 2000, &tone(0.2));
    std::fs::remove_file(idn_voice::record::path(&v.hub.dir, c)).unwrap();
    let (st, _) = call(
        addr,
        "POST",
        &format!("/voice/api/recordings/{c}/transcript"),
        &ann,
        json!({}),
    )
    .await;
    assert_eq!(st, 202);
    until("c failed", async || {
        job_states(addr, &ann, c).await == ["failed"]
    })
    .await;
}

/// A transcriber that keeps the jobs it is handed for the test to run by hand.
#[cfg(feature = "opus")]
#[derive(Default)]
struct ByHand(Mutex<Vec<TranscribeJob>>);

#[cfg(feature = "opus")]
impl Transcriber for ByHand {
    fn models(&self) -> Vec<TranscriberModel> {
        vec![TranscriberModel {
            name: "base.en".into(),
            english_only: true,
        }]
    }

    fn resolve(&self, language: &str, _: Option<&str>) -> Result<(String, String), String> {
        Ok((language.to_owned(), "base.en".to_owned()))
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
#[cfg(feature = "opus")]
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

/// A job as the API and the `transcript` events give it, in each of its states, to the
/// letter: programs read them.
#[cfg(feature = "opus")]
#[tokio::test(flavor = "multi_thread")]
async fn a_jobs_json_in_each_state() {
    let (addr, v, site) = server().await;
    let hand = Arc::new(ByHand::default());
    v.set_transcriber(Some(hand.clone()));
    let mut s = v.hub.settings();
    s.transcript_jobs = 2;
    v.hub.put_settings(s).unwrap();
    let ann = login(addr, "ann").await;
    let at = now_ms() - 60_000;
    let mut clips = Vec::new();
    for i in 0..3 {
        let id = record(&v, Some(1), "ann", at + i * 1000, &fake(5));
        let url = format!("/voice/api/recordings/{id}/transcript");
        let (st, j) = call(addr, "POST", &url, &ann, json!({})).await;
        assert_eq!(st, 202, "{j}");
        assert_eq!(
            timeless(&j["job"]),
            format!(
                r#"{{"by":"ann","clip":{id},"ended_ms":null,"error":null,"job":{},"language":"en","model":"base.en","progress":0.0,"queued_ms":"T","started_ms":null,"state":"queued","text":""}}"#,
                i + 1
            )
        );
        clips.push(id);
    }
    let [a, b, c] = clips[..] else {
        panic!("three recordings")
    };
    let list = "/voice/api/recordings/transcripts/jobs";
    let (st, j) = call(addr, "DELETE", &format!("{list}/3"), &ann, json!({})).await;
    assert_eq!(st, 200, "{j}");
    assert_eq!(
        timeless(&j["job"]),
        format!(
            r#"{{"by":"ann","clip":{c},"ended_ms":"T","error":"cancelled","job":3,"language":"en","model":"base.en","progress":0.0,"queued_ms":"T","started_ms":null,"state":"cancelled","text":""}}"#
        )
    );
    let mut jobs = std::mem::take(&mut *hand.0.lock_ok());
    assert_eq!(jobs.len(), 2, "two at a time");
    let (second, first) = (jobs.pop().unwrap(), jobs.pop().unwrap());
    tokio::task::block_in_place(|| (first.progress)(0.25, "so"));
    let (_, l) = call(addr, "GET", list, &ann, json!({})).await;
    assert_eq!(
        timeless(&l["jobs"][0]),
        format!(
            r#"{{"by":"ann","clip":{a},"ended_ms":null,"error":null,"job":1,"language":"en","model":"base.en","progress":0.25,"queued_ms":"T","started_ms":"T","state":"running","text":"so"}}"#
        )
    );
    assert_eq!(
        l["models"].to_string(),
        r#"[{"english_only":true,"name":"base.en"}]"#
    );
    tokio::task::block_in_place(|| {
        (first.done)(Ok(Transcript {
            language: "en".into(),
            model: "base.en".into(),
            made_ms: 1,
            duration_ms: 100,
            text: "so it is".into(),
            segments: Vec::new(),
        }));
        (second.done)(Err("the worker ended".into()));
    });
    // (Those ended: the newest first.)
    let (_, l) = call(addr, "GET", list, &ann, json!({})).await;
    assert_eq!(l["jobs"][0]["job"], 3);
    assert_eq!(
        timeless(&l["jobs"][1]),
        format!(
            r#"{{"by":"ann","clip":{b},"ended_ms":"T","error":"the worker ended","job":2,"language":"en","model":"base.en","progress":0.0,"queued_ms":"T","started_ms":null,"state":"failed","text":""}}"#
        )
    );
    assert_eq!(
        timeless(&l["jobs"][2]),
        format!(
            r#"{{"by":"ann","clip":{a},"ended_ms":"T","error":null,"job":1,"language":"en","model":"base.en","progress":1.0,"queued_ms":"T","started_ms":"T","state":"done","text":"so it is"}}"#
        )
    );
    // The events, in their order.
    until("the events published", async || {
        site.events.lock_ok().len() >= 7
    })
    .await;
    let told: Vec<String> = site.events.lock_ok().iter().map(timeless).collect();
    let event = |job: u64, id: u64, state: &str, progress: &str, error: &str| {
        format!(
            r#"{{"by":"ann","error":{error},"event":"transcript","id":{id},"job":{job},"language":"en","model":"base.en","progress":{progress},"state":"{state}","time_ms":"T"}}"#
        )
    };
    assert_eq!(
        told,
        [
            event(1, a, "queued", "0.0", "null"),
            event(2, b, "queued", "0.0", "null"),
            event(3, c, "queued", "0.0", "null"),
            event(3, c, "cancelled", "0.0", r#""cancelled""#),
            event(1, a, "running", "0.25", "null"),
            event(1, a, "done", "1.0", "null"),
            event(2, b, "failed", "0.0", r#""the worker ended""#),
        ]
    );
}

#[cfg(feature = "opus")]
#[tokio::test(flavor = "multi_thread")]
async fn transcripts_go_with_their_recording_and_stay_while_protected() {
    let (addr, v, site, fake) = with_fake().await;
    let ann = login(addr, "ann").await;
    let at = now_ms() - 60_000;
    let a = record(&v, Some(1), "ann", at, &tone(0.2));
    let b = record(&v, Some(1), "ann", at + 1000, &tone(0.2));
    let c = record(&v, Some(1), "ann", at + 2000, &tone(0.2));
    for id in [a, b, c] {
        fake.text(id, "radio check");
        let (st, _) = call(
            addr,
            "POST",
            &format!("/voice/api/recordings/{id}/transcript"),
            &ann,
            json!({}),
        )
        .await;
        assert_eq!(st, 202);
        made(addr, &ann, id, "en").await;
    }
    // Removed with it.
    let (st, _) = call(
        addr,
        "DELETE",
        &format!("/voice/api/recordings/{a}"),
        &ann,
        json!({}),
    )
    .await;
    assert_eq!(st, 200);
    assert!(v.hub.store.transcript(a, "en").unwrap().is_none());
    // Kept past the retention while protected; the other goes.
    let (st, _) = call(
        addr,
        "POST",
        &format!("/voice/api/recordings/{b}/protect"),
        &ann,
        json!({}),
    )
    .await;
    assert_eq!(st, 200);
    v.hub.store.prune(i64::MAX).unwrap();
    assert!(v.hub.store.transcript(b, "en").unwrap().is_some());
    assert!(v.hub.store.transcript(c, "en").unwrap().is_none());
    // Removed by itself: the recording keeps its sound, its list says none.
    let (st, r) = call(
        addr,
        "DELETE",
        &format!("/voice/api/recordings/{b}/transcript"),
        &ann,
        json!({}),
    )
    .await;
    assert_eq!(st, 200, "{r}");
    assert_eq!(r["removed"], json!(["en"]));
    assert!(
        audited(&site, "voice.recording.transcript.remove")
            .await
            .is_some()
    );
    let l = listed(addr, &ann).await;
    assert_eq!(l.len(), 1);
    assert_eq!(l[0]["transcripts"], json!([]));
    let (st, _) = call(
        addr,
        "DELETE",
        &format!("/voice/api/recordings/{a}/transcript"),
        &ann,
        json!({}),
    )
    .await;
    assert_eq!(st, 404);
}

#[cfg(feature = "opus")]
#[tokio::test(flavor = "multi_thread")]
async fn a_range_is_transcribed_in_one_call_within_its_limits() {
    let (addr, v, site, fake) = with_fake().await;
    let ann = login(addr, "ann").await;
    let crew = make_channel(
        addr,
        &ann,
        json!({"name": "Crew", "kind": "walkie", "access": "open"}),
    )
    .await;
    let desk = make_channel(
        addr,
        &ann,
        json!({"name": "Desk", "kind": "walkie", "access": "open"}),
    )
    .await;
    let mut s = v.hub.settings();
    s.transcript_bulk_max = 2;
    v.hub.put_settings(s).unwrap();
    let at = now_ms() - 60_000;
    let ids: Vec<u64> = (0..3)
        .map(|i| record(&v, Some(crew), "ann", at + i * 1000, &tone(0.2)))
        .collect();
    let other = record(&v, Some(desk), "ann", at + 500, &tone(0.2));
    for id in ids.iter().chain([&other]) {
        fake.text(*id, "copy that");
    }
    let bulk = "/voice/api/recordings/transcripts";
    for (body, why) in [
        (json!({"ids": [1, 2, 3]}), "ids"),
        (json!({"ids": []}), "ids"),
        (json!({}), "since_ms"),
        (json!({"ids": [ids[0]], "since_ms": 0}), "not both"),
        (json!({"since_ms": 0, "limit": 0}), "limit"),
        (json!({"since_ms": 0, "channel": "Nowhere"}), "channel"),
    ] {
        let (st, e) = call(addr, "POST", bulk, &ann, body.clone()).await;
        assert_eq!(st, 400, "{body}: {e}");
        assert!(e["error"].as_str().unwrap().contains(why), "{body}: {e}");
    }
    // The newest two in Crew, the oldest of them first; one more left.
    let range = json!({"since_ms": at - 1, "channel": "Crew"});
    let (st, r) = call(addr, "POST", bulk, &ann, range.clone()).await;
    assert_eq!(st, 200, "{r}");
    let queued: Vec<Value> = r["queued"]
        .as_array()
        .unwrap()
        .iter()
        .map(|j| j["clip"].clone())
        .collect();
    assert_eq!(queued, [json!(ids[1]), json!(ids[2])]);
    assert_eq!(r["more"], true);
    assert_eq!(r["full"], false);
    assert_eq!(
        audited(&site, "voice.recording.transcripts").await.unwrap()["queued"],
        2
    );
    // Asked again: those under way or kept are passed by, the one left is taken.
    let (st, r) = call(addr, "POST", bulk, &ann, range.clone()).await;
    assert_eq!(st, 200, "{r}");
    let queued: Vec<Value> = r["queued"]
        .as_array()
        .unwrap()
        .iter()
        .map(|j| j["clip"].clone())
        .collect();
    assert_eq!(queued, [json!(ids[0])]);
    assert_eq!(r["more"], false);
    for id in &ids {
        made(addr, &ann, *id, "en").await;
    }
    let (_, r) = call(addr, "POST", bulk, &ann, range).await;
    assert_eq!(r["queued"], json!([]));
    // The other channel's was never asked.
    assert!(v.hub.store.transcript(other, "en").unwrap().is_none());
    // By ids: each said for.
    let (st, r) = call(addr, "POST", bulk, &ann, json!({"ids": [ids[0], 9999]})).await;
    assert_eq!(st, 200, "{r}");
    assert_eq!(r["kept"], json!([ids[0]]));
    assert_eq!(r["missing"], json!([9999]));
    assert_eq!(r["queued"], json!([]));
}

#[cfg(feature = "opus")]
#[tokio::test(flavor = "multi_thread")]
async fn the_text_is_searched_with_the_lists_filters() {
    let (addr, v, _, fake) = with_fake().await;
    let ann = login(addr, "ann").await;
    let crew = make_channel(
        addr,
        &ann,
        json!({"name": "Crew", "kind": "walkie", "access": "open"}),
    )
    .await;
    let yard = make_channel(
        addr,
        &ann,
        json!({"name": "Yard", "kind": "walkie", "access": "open"}),
    )
    .await;
    let at = now_ms() - 60_000;
    let a = record(&v, Some(crew), "ann", at, &tone(0.2));
    let b = record(&v, Some(crew), "bob", at + 1000, &tone(0.2));
    let c = record(&v, Some(yard), "ann", at + 2000, &tone(0.2));
    fake.text(a, "Truck at the north gate | Gate is open");
    fake.text(b, "Tailgate party tonight");
    fake.text(c, "Meet at the NORTH | gate now");
    for id in [a, b, c] {
        let (st, _) = call(
            addr,
            "POST",
            &format!("/voice/api/recordings/{id}/transcript"),
            &ann,
            json!({}),
        )
        .await;
        assert_eq!(st, 202);
        made(addr, &ann, id, "en").await;
    }
    let search = async |q: &str| -> (u16, Value) {
        call(
            addr,
            "GET",
            &format!("/voice/api/recordings/search?{q}"),
            &ann,
            json!({}),
        )
        .await
    };
    let ids = |v: &Value| -> Vec<u64> {
        v.as_array()
            .unwrap()
            .iter()
            .map(|h| h["id"].as_u64().unwrap())
            .collect()
    };
    // Anywhere, any case: oldest first.
    let (st, all) = search("text=GATE").await;
    assert_eq!(st, 200, "{all}");
    assert_eq!(ids(&all), [a, b, c]);
    assert_eq!(all[0]["segments"].as_array().unwrap().len(), 2);
    assert_eq!(all[0]["recording"]["id"], a);
    assert_eq!(all[0]["language"], "en");
    // Times in the recording and on the clock.
    let seg = &all[2]["segments"][0];
    assert_eq!(seg["text"], "gate now");
    assert_eq!(seg["start_ms"], 1000);
    assert_eq!(seg["at_ms"], at + 2000 + 1000);
    // As a whole word only.
    let (_, whole) = search("text=gate&whole_word=1").await;
    assert_eq!(ids(&whole), [a, c]);
    // A phrase across two parts: both given.
    let (_, phrase) = search("text=north%20gate&whole_word=1").await;
    assert_eq!(ids(&phrase), [a, c]);
    assert_eq!(phrase[0]["segments"].as_array().unwrap().len(), 1);
    assert_eq!(phrase[1]["segments"].as_array().unwrap().len(), 2);
    // The list's filters, the language, paging.
    let (_, crew_only) = search(&format!("text=gate&channel={crew}")).await;
    assert_eq!(ids(&crew_only), [a, b]);
    let (_, bobs) = search("text=gate&from_id=bob").await;
    assert_eq!(ids(&bobs), [b]);
    let (_, later) = search(&format!("text=gate&since_ms={}", at + 500)).await;
    assert_eq!(ids(&later), [b, c]);
    let (_, newest) = search("text=gate&limit=1").await;
    assert_eq!(ids(&newest), [c]);
    let (_, back) = search(&format!("text=gate&before_id={c}")).await;
    assert_eq!(ids(&back), [b, a]);
    let (_, none) = search("text=gate&language=es").await;
    assert_eq!(none, json!([]));
    // Refused: no text, too long, a bad yes.
    let long = format!("text={}", "x".repeat(201));
    for q in [
        "text=",
        "text=%20%20",
        long.as_str(),
        "text=a&whole_word=maybe",
    ] {
        let (st, _) = search(q).await;
        assert_eq!(st, 400, "{q}");
    }
    let (st, _) = search("").await;
    assert_eq!(st, 400);
}

/// The chapter names of an Ogg Opus export, from its `OpusTags` (the second page's packet).
#[cfg(feature = "opus")]
fn chapters(file: &[u8]) -> Vec<String> {
    let page = |b: &[u8]| -> (usize, usize) {
        let table = &b[27..27 + usize::from(b[26])];
        let body: usize = table.iter().map(|v| usize::from(*v)).sum();
        (27 + table.len(), body)
    };
    let (head, body) = page(file);
    let rest = &file[head + body..];
    let (head, body) = page(rest);
    idn_voice::ogg::tag_comments(&rest[head..head + body])
        .unwrap()
        .iter()
        .filter_map(|c| c.split_once("NAME=").map(|(_, name)| name.to_owned()))
        .collect()
}

/// The list, the search, the call for many and the export take the same recordings for the
/// same filters.
#[cfg(feature = "opus")]
#[tokio::test(flavor = "multi_thread")]
async fn the_same_filters_take_the_same_recordings_everywhere() {
    let (addr, v, _, fake) = with_fake().await;
    let ann = login(addr, "ann").await;
    let mut channels = Vec::new();
    for name in ["Crew", "Yard"] {
        let c = json!({"name": name, "kind": "walkie", "access": "open"});
        channels.push(make_channel(addr, &ann, c).await);
    }
    let (crew, yard) = (channels[0], channels[1]);
    let truck = json!({"id": "H12", "name": "Truck 12", "created_ms": 1});
    v.hub
        .store
        .put_handset(&serde_json::from_value(truck).unwrap())
        .unwrap();
    let at = now_ms() - 60_000;
    let some = |s: &str| Some(s.to_owned());
    let base = |channel: u64, from: &str| Transmission {
        channel: Some(channel as u32),
        from: from.into(),
        ..Default::default()
    };
    // Each with a name of its own, which its chapter begins with.
    let talks = [
        ("ann", base(crew, "ann")),
        (
            "Dan",
            Transmission {
                from_id: some("driver:D1"),
                handset: some("Truck 12"),
                handset_id: some("H12"),
                ..base(crew, "Dan")
            },
        ),
        // (The handset with no driver on it: its key.)
        (
            "Truck",
            Transmission {
                from_id: some("handset:H12"),
                ..base(yard, "Truck")
            },
        ),
        // (Its name alone, as another case wrote it.)
        (
            "Lee",
            Transmission {
                handset: some("truck 12"),
                ..base(yard, "Lee")
            },
        ),
        (
            "Danny",
            Transmission {
                from_id: some("driver:D1"),
                conversation: some("driver:D1"),
                conversation_name: some("Danny"),
                ..base(crew, "Danny")
            },
        ),
        (
            "bob",
            Transmission {
                conversation: some("driver:D1"),
                conversation_name: some("Danny"),
                ..base(crew, "bob")
            },
        ),
    ];
    let mut names = HashMap::new();
    for (i, (name, t)) in talks.into_iter().enumerate() {
        let start_ms = at + i as i64 * 1000;
        let id = record_as(&v, Transmission { start_ms, ..t }, &fake_sound());
        fake.text(id, "copy that");
        let t = Transcript {
            language: "en".into(),
            model: "base.en".into(),
            made_ms: 1,
            duration_ms: 100,
            text: "copy that".into(),
            segments: vec![TranscriptSegment {
                start_ms: 0,
                end_ms: 100,
                text: "copy that".into(),
            }],
        };
        assert!(v.hub.store.put_transcript(id, &t).unwrap());
        names.insert(id, name);
    }
    let named = |v: &Value| -> Vec<&str> {
        let ids = v.as_array().unwrap().iter();
        ids.map(|x| names[&x["id"].as_u64().or(x["clip"].as_u64()).unwrap()])
            .collect()
    };
    let crew_id = crew.to_string();
    let all = ["ann", "Dan", "Truck", "Lee", "Danny", "bob"];
    let table: [(Value, &[&str]); 13] = [
        (json!({}), &all),
        (json!({"channel": " ", "from_id": "", "handset": " "}), &all),
        (json!({"channel": crew_id}), &["ann", "Dan", "Danny", "bob"]),
        (json!({"channel": "yard"}), &["Truck", "Lee"]),
        (json!({"from_id": "ann"}), &["ann"]),
        (json!({"from_id": "driver:D1"}), &["Dan", "Danny"]),
        (json!({"handset": "H12"}), &["Dan", "Truck", "Lee"]),
        (json!({"handset": "TRUCK 12"}), &["Dan", "Truck", "Lee"]),
        (json!({"conversation": "driver:D1"}), &["Danny", "bob"]),
        (
            json!({"conversation": "driver:D1", "from_id": "bob"}),
            &["bob"],
        ),
        (
            json!({"channel": "Yard", "handset": "H12"}),
            &["Truck", "Lee"],
        ),
        (json!({"channel": "Crew", "handset": "H12"}), &["Dan"]),
        (json!({"handset": "H99"}), &[]),
    ];
    // (The first and the last left out by the time in half of the rounds.)
    let whole = (at - 1, at + 10_000);
    let inner = (at + 1000, at + 5000);
    for (filters, want) in &table {
        for (since, till) in [whole, inner] {
            let want: Vec<&str> = want
                .iter()
                .copied()
                .filter(|n| (since, till) == whole || !["ann", "bob"].contains(n))
                .collect();
            let mut asked = filters.clone();
            asked["since_ms"] = json!(since);
            asked["until_ms"] = json!(till);
            let query: Vec<String> = asked
                .as_object()
                .unwrap()
                .iter()
                .map(|(k, v)| match v.as_str() {
                    Some(s) => format!("{k}={}", s.replace(' ', "%20")),
                    None => format!("{k}={v}"),
                })
                .collect();
            let query = query.join("&");

            let list = format!("/voice/api/recordings?{query}");
            let (st, l) = call(addr, "GET", &list, &ann, json!({})).await;
            assert_eq!(st, 200, "{asked}: {l}");
            assert_eq!(named(&l), want, "listed: {asked}");

            let search = format!("/voice/api/recordings/search?text=copy&{query}");
            let (st, l) = call(addr, "GET", &search, &ann, json!({})).await;
            assert_eq!(st, 200, "{asked}: {l}");
            assert_eq!(named(&l), want, "searched: {asked}");

            let mut body = asked.clone();
            body["again"] = json!(true);
            let bulk = "/voice/api/recordings/transcripts";
            let (st, r) = call(addr, "POST", bulk, &ann, body).await;
            assert_eq!(st, 200, "{asked}: {r}");
            assert_eq!(named(&r["queued"]), want, "transcribed: {asked}");
            // (Those under way are passed by: none left for the next round.)
            until("the jobs ended", async || {
                let (_, j) = call(addr, "GET", &format!("{bulk}/jobs"), &ann, json!({})).await;
                j["waiting"] == 0
            })
            .await;

            let mut body = asked.clone();
            body["format"] = json!("opus");
            body["mode"] = json!("packed");
            let mut answer = (0, Vec::new());
            // (The one before may still be putting its file away.)
            until("the export's turn", async || {
                let export = "/voice/api/recordings/export";
                answer = call_bytes(addr, "POST", export, &ann, body.clone()).await;
                answer.0 != 429
            })
            .await;
            let (st, file) = answer;
            if want.is_empty() {
                assert_eq!(st, 404, "exported: {asked}");
                continue;
            }
            assert_eq!(st, 200, "{asked}: {}", String::from_utf8_lossy(&file));
            let chapters = chapters(&file);
            let from: Vec<&str> = chapters
                .iter()
                .map(|c| c.split(" · ").next().unwrap())
                .collect();
            assert_eq!(from, want, "exported: {asked}");
        }
    }
}

/// What each of the four takes for a filter's value, and what it refuses.
#[cfg(feature = "opus")]
#[tokio::test(flavor = "multi_thread")]
async fn filters_are_read_as_strictly_as_each_call_does() {
    let (addr, v, _, _fake) = with_fake().await;
    let ann = login(addr, "ann").await;
    let at = now_ms() - 60_000;
    record(&v, Some(1), "ann", at, &fake_sound());
    let recordings = "/voice/api/recordings";
    for (q, status) in [
        (
            "?since_ms=0&until_ms=9999999999999&limit=5&before_id=9",
            200,
        ),
        ("?since_ms=x", 400),
        ("?until_ms=", 400),
        ("?limit=-1", 400),
        ("?channel=1&channel=2", 400),
        ("?channel=Nowhere", 400),
        // (What it doesn't know it passes by.)
        ("?other=1", 200),
    ] {
        for path in ["", "/search"] {
            let text = if path.is_empty() { "" } else { "&text=copy" };
            let url = format!("{recordings}{path}{q}{text}");
            let (st, e) = call(addr, "GET", &url, &ann, json!({})).await;
            assert_eq!(st, status, "{url}: {e}");
        }
    }
    let (since, till) = (at - 1, at + 1000);
    // The call for many: a channel in words, no field it doesn't know.
    let bulk = format!("{recordings}/transcripts");
    for (more, why) in [
        (json!({"channel": 1}), "the body"),
        (json!({"from_id": 7}), "the body"),
        (json!({"since_ms": "1"}), "the body"),
        (json!({"protected": "1"}), "unknown field `protected`"),
        (json!({"other": null}), "unknown field `other`"),
    ] {
        let mut body = json!({"since_ms": since, "until_ms": till});
        for (k, x) in more.as_object().unwrap() {
            body[k.as_str()] = x.clone();
        }
        let (st, e) = call(addr, "POST", &bulk, &ann, body.clone()).await;
        assert_eq!(st, 400, "{body}: {e}");
        assert!(e["error"].as_str().unwrap().contains(why), "{body}: {e}");
    }
    let body = json!({"since_ms": since, "until_ms": till, "channel": null, "limit": null});
    let (st, r) = call(addr, "POST", &bulk, &ann, body).await;
    assert_eq!(st, 200, "{r}");
    assert_eq!(r["queued"].as_array().unwrap().len(), 1);
    // The export: a channel's number as a number too, fields it doesn't know passed by.
    let export = format!("{recordings}/export");
    for (more, status) in [
        (json!({"channel": 1, "other": 1}), 200),
        (json!({"channel": "1"}), 200),
        (json!({"channel": null}), 200),
        (json!({"channel": 2}), 404),
        (json!({"channel": true}), 400),
        (json!({"channel": "Nowhere"}), 400),
        (json!({"from_id": 7}), 422),
        (json!({"since_ms": "1"}), 422),
    ] {
        let mut body = json!({"since_ms": since, "until_ms": till, "format": "opus"});
        for (k, x) in more.as_object().unwrap() {
            body[k.as_str()] = x.clone();
        }
        let mut answer = (0, Vec::new());
        until("the export's turn", async || {
            answer = call_bytes(addr, "POST", &export, &ann, body.clone()).await;
            answer.0 != 429
        })
        .await;
        assert_eq!(answer.0, status, "{body}");
    }
}

/// Sound for a talk whose words don't matter: 100 ms.
#[cfg(feature = "opus")]
fn fake_sound() -> Vec<Vec<u8>> {
    tone(0.1)
}

/// With the most one call may queue (1000) and more recordings than that in the range,
/// `more` says others are left.
#[cfg(feature = "opus")]
#[tokio::test(flavor = "multi_thread")]
async fn more_is_told_at_the_largest_bulk_too() {
    let (addr, v, _, _fake) = with_fake().await;
    let ann = login(addr, "ann").await;
    let mut s = v.hub.settings();
    s.transcript_bulk_max = 1000;
    // (Nearly none queued: only the count matters here.)
    s.transcript_queue = 1;
    v.hub.put_settings(s).unwrap();
    let at = now_ms() - 60_000;
    for i in 0..1001 {
        let id = v.hub.store.next_transmission().unwrap();
        let t = Transmission {
            id,
            from: "ann".into(),
            start_ms: at + i,
            end_ms: at + i + 20,
            frames: 1,
            ..Default::default()
        };
        v.hub.store.put_transmission(&t).unwrap();
    }
    v.hub.store.flush().unwrap();
    let bulk = "/voice/api/recordings/transcripts";
    let (st, r) = call(addr, "POST", bulk, &ann, json!({"since_ms": at})).await;
    assert_eq!(st, 200, "{r}");
    assert_eq!(r["more"], true);
    // From the second on they are 1000: none left out.
    let (_, r) = call(addr, "POST", bulk, &ann, json!({"since_ms": at + 1})).await;
    assert_eq!(r["more"], false);
}

#[test]
fn transcript_settings_are_held_to_their_ranges() {
    let ok = idn_voice::model::Settings::default();
    assert_eq!(ok.transcript_language, "en");
    assert_eq!(ok.transcript_model, "");
    assert_eq!(
        (
            ok.transcript_queue,
            ok.transcript_jobs,
            ok.transcript_bulk_max
        ),
        (200, 1, 100)
    );
    assert!(ok.check().is_ok());
    let bad = [
        idn_voice::model::Settings {
            transcript_queue: 0,
            ..ok.clone()
        },
        idn_voice::model::Settings {
            transcript_queue: 10_001,
            ..ok.clone()
        },
        idn_voice::model::Settings {
            transcript_jobs: 0,
            ..ok.clone()
        },
        idn_voice::model::Settings {
            transcript_jobs: 9,
            ..ok.clone()
        },
        idn_voice::model::Settings {
            transcript_bulk_max: 1001,
            ..ok.clone()
        },
        idn_voice::model::Settings {
            transcript_language: "English".into(),
            ..ok.clone()
        },
        idn_voice::model::Settings {
            transcript_model: "a/b".into(),
            ..ok.clone()
        },
    ];
    for s in bad {
        assert!(s.check().is_err());
    }
    let fine = idn_voice::model::Settings {
        transcript_language: "auto".into(),
        transcript_model: "large-v3-turbo".into(),
        ..ok
    };
    assert!(fine.check().is_ok());
}
