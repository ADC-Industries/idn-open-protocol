//! The recordings' timeline: each talk's waveform and loudness (made once it ended, or
//! when asked), protecting a recording, who listened to what, the markers (SOS alerts,
//! messages, notes) and a time range exported as one WAV or Ogg Opus file.

use crate::handsets::{handset, provision};
use crate::voice::{Client, login, make_channel};
use idn_common::sync::LockOk as _;
use idn_voice::store::Transmission;
use idn_voice::{Host, User, Voice, VoiceConfig};
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// The site's users, and what Voice audited.
#[derive(Default)]
struct Site {
    audit: Mutex<Vec<(String, String, Value)>>,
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
}

/// A Voice with `cfg` changed as `tweak` says (plain HTTP allowed for handsets).
async fn server_with(tweak: impl FnOnce(&mut VoiceConfig)) -> (SocketAddr, Voice, Arc<Site>) {
    let dir = idn_common::testing::TempDir::new("voice-test-timeline");
    let mut cfg = VoiceConfig::new(dir.to_path_buf());
    cfg.cert_sha256 = None;
    cfg.urls = vec![];
    tweak(&mut cfg);
    let site = Arc::new(Site::default());
    let v = Voice::start(cfg, Arc::new(SiteHost(site.clone()))).unwrap();
    let mut s = v.hub.settings();
    s.plain_handsets = true;
    v.hub.put_settings(s).unwrap();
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

async fn server() -> (SocketAddr, Voice, Arc<Site>) {
    server_with(|_| {}).await
}

/// A request with the page's header and `cookie`: (status, headers in lower case, body).
async fn request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    cookie: &str,
    body: &Value,
) -> (u16, Vec<(String, String)>, Vec<u8>) {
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
    let mut body = out[at + 4..].to_vec();
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    let headers: Vec<(String, String)> = head
        .lines()
        .skip(1)
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_owned()))
        .collect();
    if headers
        .iter()
        .any(|(k, v)| k == "transfer-encoding" && v.contains("chunked"))
    {
        let (mut joined, mut rest) = (Vec::new(), body.as_slice());
        loop {
            let eol = rest.windows(2).position(|w| w == b"\r\n").unwrap();
            let n = usize::from_str_radix(std::str::from_utf8(&rest[..eol]).unwrap().trim(), 16)
                .unwrap();
            rest = &rest[eol + 2..];
            if n == 0 {
                break;
            }
            joined.extend_from_slice(&rest[..n]);
            rest = &rest[n + 2..];
        }
        body = joined;
    }
    (status, headers, body)
}

/// A JSON request: (status, body).
async fn call(
    addr: SocketAddr,
    method: &str,
    path: &str,
    cookie: &str,
    body: Value,
) -> (u16, Value) {
    let (st, _, b) = request(addr, method, path, cookie, &body).await;
    (st, serde_json::from_slice(&b).unwrap_or(Value::Null))
}

#[cfg_attr(not(feature = "opus"), allow(dead_code))]
fn header<'a>(h: &'a [(String, String)], name: &str) -> &'a str {
    h.iter()
        .find(|(k, _)| k == name)
        .map_or("", |(_, v)| v.as_str())
}

/// The recordings listed for `query`.
async fn listed(addr: SocketAddr, admin: &str, query: &str) -> Vec<Value> {
    let (st, v) = call(
        addr,
        "GET",
        &format!("/voice/api/recordings{query}"),
        admin,
        json!({}),
    )
    .await;
    assert_eq!(st, 200, "{query}: {v}");
    v.as_array().cloned().unwrap_or_default()
}

/// Waits (10 s at most) until `done` holds.
async fn until(what: &str, mut done: impl AsyncFnMut() -> bool) {
    let end = std::time::Instant::now() + Duration::from_secs(10);
    while !done().await {
        assert!(std::time::Instant::now() < end, "{what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// What Voice audited for `action`, waited for a while (its host writes on a thread of
/// its own).
async fn audited(site: &Site, action: &str) -> Option<(String, Value)> {
    for _ in 0..60 {
        let found = site
            .audit
            .lock_ok()
            .iter()
            .find(|(_, a, _)| a == action)
            .map(|(w, _, d)| (w.clone(), d.clone()));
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

/// Opus packets of `secs` of a 440 Hz tone peaking at `level` (0: silence), 20 ms each,
/// as a handset codes its microphone.
#[cfg(feature = "opus")]
fn tone(secs: f32, level: f32) -> Vec<Vec<u8>> {
    let mut enc =
        idn_voice_audio::Encoder::new(idn_voice_audio::EncoderConfig::handset(48_000, 0)).unwrap();
    let n = (secs * 50.0).round() as usize;
    (0..n)
        .map(|k| {
            let f: Vec<f32> = (0..960)
                .map(|i| {
                    let t = (k * 960 + i) as f32 / 48_000.0;
                    level * (std::f32::consts::TAU * 440.0 * t).sin()
                })
                .collect();
            enc.encode(&f).unwrap().to_vec()
        })
        .collect()
}

/// A recording as the hub makes one: its file (a packet each 20 ms), then its entry
/// handed to the store's writer (its waveform and loudness made after); its id.
fn record(v: &Voice, channel: Option<u64>, from: &str, start_ms: i64, packets: &[Vec<u8>]) -> u64 {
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
        channel: channel.map(|c| c as u32),
        from: from.into(),
        start_ms,
        end_ms: start_ms + packets.len() as i64 * 20,
        frames: packets.len() as u32,
        ..Default::default()
    };
    v.hub.store.put_transmission_when_recorded(move || Some(t));
    v.hub.store.flush().unwrap();
    id
}

/// Fake packets (CELT, 20 ms, 3 bytes): for what needs no sound.
fn fake(n: usize) -> Vec<Vec<u8>> {
    (0..n).map(|i| vec![0xF8, i as u8, 1]).collect()
}

#[cfg(feature = "opus")]
#[tokio::test(flavor = "multi_thread")]
async fn each_talk_gets_its_waveform_and_loudness() {
    let (addr, v, _) = server().await;
    let ann = login(addr, "ann").await;
    let crew = make_channel(
        addr,
        &ann,
        json!({"name": "Crew", "kind": "walkie", "access": "open"}),
    )
    .await;
    let at = now_ms() - 60_000;
    let loud = record(&v, Some(crew), "ann", at, &tone(1.0, 0.1));
    let quiet = record(&v, Some(crew), "ann", at + 2000, &tone(1.0, 0.0));
    until("both analysed", async || {
        let l = listed(addr, &ann, "?peaks=1").await;
        l.len() == 2 && l.iter().all(|t| t["analysed"] == true)
    })
    .await;
    let l = listed(addr, &ann, "?peaks=1").await;
    assert_eq!(l[0]["id"], loud);
    assert_eq!(l[0]["peaks"]["per_s"], 50);
    // A second of sound: 50 pairs of (lowest, highest), the tone's peak near 0.1 × 127.
    let pairs = idn_common::text::unbase64(l[0]["peaks"]["pairs"].as_str().unwrap()).unwrap();
    assert_eq!(pairs.len(), 100);
    let high = pairs.chunks(2).map(|p| p[1] as i8).max().unwrap();
    let low = pairs.chunks(2).map(|p| p[0] as i8).min().unwrap();
    assert!((8..=20).contains(&high), "{high}");
    assert!((-20..=-8).contains(&low), "{low}");
    let lufs = l[0]["loudness_db"].as_f64().unwrap();
    assert!((-27.0..=-14.0).contains(&lufs), "{lufs}");
    // Silence: a flat waveform and no loudness.
    assert_eq!(l[1]["id"], quiet);
    assert!(l[1]["loudness_db"].is_null());
    let flat = idn_common::text::unbase64(l[1]["peaks"]["pairs"].as_str().unwrap()).unwrap();
    assert!(flat.iter().all(|b| (*b as i8).abs() <= 1));
    // Without `peaks=1`: no waveform, the loudness all the same (null for silence).
    let plain = listed(addr, &ann, "").await;
    assert!(plain[0].get("peaks").is_none());
    assert!(plain[0]["loudness_db"].is_number());
    assert!(plain[1].get("loudness_db").is_some_and(Value::is_null));
}

#[cfg(feature = "opus")]
#[tokio::test(flavor = "multi_thread")]
async fn an_old_recording_is_analysed_when_asked() {
    let (addr, v, _) = server().await;
    let ann = login(addr, "ann").await;
    let bob = login(addr, "bob").await;
    // Written as an entry was before waveforms were made: never analysed by itself.
    let id = v.hub.store.next_transmission().unwrap();
    let packets = tone(0.5, 0.2);
    let mut file = Vec::new();
    for (i, p) in packets.iter().enumerate() {
        file.extend_from_slice(&(i as u32 * 20).to_le_bytes());
        file.extend_from_slice(&(p.len() as u16).to_le_bytes());
        file.extend_from_slice(p);
    }
    let path = idn_voice::record::path(&v.hub.dir, id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, file).unwrap();
    let start = now_ms() - 10_000;
    v.hub
        .store
        .put_transmission(&Transmission {
            id,
            channel: Some(1),
            from: "ann".into(),
            start_ms: start,
            end_ms: start + 500,
            frames: packets.len() as u32,
            ..Default::default()
        })
        .unwrap();
    let before = listed(addr, &ann, "?peaks=1").await;
    assert!(before[0].get("peaks").is_none() && before[0]["loudness_db"].is_null());
    assert!(before[0].get("analysed").is_none());
    let url = format!("/voice/api/recordings/{id}/analyse");
    let (st, _) = call(addr, "POST", &url, &bob, json!({})).await;
    assert_eq!(st, 403);
    let (st, t) = call(addr, "POST", &url, &ann, json!({})).await;
    assert_eq!(st, 200, "{t}");
    assert_eq!(t["analysed"], true);
    assert_eq!(t["peaks"]["per_s"], 50);
    let pairs = idn_common::text::unbase64(t["peaks"]["pairs"].as_str().unwrap()).unwrap();
    assert_eq!(pairs.len(), 50);
    assert!(t["loudness_db"].is_number());
    // Kept: listed with it now.
    let after = listed(addr, &ann, "?peaks=1").await;
    assert_eq!(after[0]["peaks"], t["peaks"]);
    // None such: 404.
    let (st, _) = call(
        addr,
        "POST",
        "/voice/api/recordings/9999/analyse",
        &ann,
        json!({}),
    )
    .await;
    assert_eq!(st, 404);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_protected_recording_outlasts_removal_and_retention() {
    let (addr, v, site) = server().await;
    let ann = login(addr, "ann").await;
    let bob = login(addr, "bob").await;
    let at = now_ms() - 60_000;
    let kept = record(&v, Some(1), "ann", at, &fake(5));
    let other = record(&v, Some(1), "ann", at + 1000, &fake(5));
    let url = format!("/voice/api/recordings/{kept}/protect");
    let (st, _) = call(addr, "POST", &url, &bob, json!({})).await;
    assert_eq!(st, 403);
    let (st, t) = call(addr, "POST", &url, &ann, json!({})).await;
    assert_eq!(st, 200, "{t}");
    assert_eq!(t["protected"], true);
    assert_eq!(t["protected_by"], "ann");
    assert!(t["protected_ms"].as_i64().unwrap() > 0);
    assert_eq!(
        audited(&site, "voice.recording.protect").await.unwrap().1["id"],
        kept
    );
    let (st, _) = call(
        addr,
        "POST",
        "/voice/api/recordings/9999/protect",
        &ann,
        json!({}),
    )
    .await;
    assert_eq!(st, 404);
    // Not removed while protected.
    let (st, e) = call(
        addr,
        "DELETE",
        &format!("/voice/api/recordings/{kept}"),
        &ann,
        json!({}),
    )
    .await;
    assert_eq!(st, 409, "{e}");
    let only: Vec<Value> = listed(addr, &ann, "?protected=1")
        .await
        .iter()
        .map(|t| t["id"].clone())
        .collect();
    assert_eq!(only, [json!(kept)]);
    // The retention passes it by.
    let gone: Vec<u64> = v
        .hub
        .store
        .prune(i64::MAX)
        .unwrap()
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    assert_eq!(gone, [other]);
    let left = listed(addr, &ann, "").await;
    assert_eq!(left.len(), 1);
    assert_eq!(left[0]["id"], kept);
    // Unprotected: removed as any.
    let (st, t) = call(addr, "DELETE", &url, &ann, json!({})).await;
    assert_eq!(st, 200);
    assert!(t.get("protected").is_none() && t.get("protected_by").is_none());
    assert!(audited(&site, "voice.recording.unprotect").await.is_some());
    let (st, _) = call(
        addr,
        "DELETE",
        &format!("/voice/api/recordings/{kept}"),
        &ann,
        json!({}),
    )
    .await;
    assert_eq!(st, 200);
    assert!(listed(addr, &ann, "").await.is_empty());
    // Not there any more: said, not taken as removed.
    let gone = format!("/voice/api/recordings/{kept}");
    let (st, e) = call(addr, "DELETE", &gone, &ann, json!({})).await;
    assert_eq!((st, &e["code"]), (404, &json!("not_found")), "{e}");
}

#[tokio::test(flavor = "multi_thread")]
async fn who_listened_is_read_a_page_at_a_time_and_pruned() {
    let (addr, v, _) = server().await;
    let ann = login(addr, "ann").await;
    let bob = login(addr, "bob").await;
    let id = record(&v, Some(1), "ann", now_ms() - 5000, &fake(5));
    let url = format!("/voice/api/recordings/{id}/listened");
    let (st, first) = call(addr, "POST", &url, &ann, json!({"user": "Sam", "ms": 1200})).await;
    assert_eq!(st, 200, "{first}");
    assert_eq!(
        (first["user"].clone(), first["ms"].clone()),
        (json!("Sam"), json!(1200))
    );
    // (The media library's shape: the id as text, the time in seconds.)
    assert_eq!(first["id"], id.to_string());
    assert_eq!(
        (first["machine"].clone(), first["how"].clone()),
        (json!(""), json!("play"))
    );
    let at = first["at"].as_i64().unwrap();
    assert!((now_ms() / 1000 - at).abs() < 60, "{at}");
    let (st, second) = call(addr, "POST", &url, &ann, json!({"user": "Kim"})).await;
    assert_eq!(st, 200);
    assert!(second["seq"].as_u64() > first["seq"].as_u64());
    assert!(second.get("ms").is_none());
    // Refused: no such recording, no name, not an administrator.
    let (st, _) = call(
        addr,
        "POST",
        "/voice/api/recordings/9999/listened",
        &ann,
        json!({"user": "Sam"}),
    )
    .await;
    assert_eq!(st, 404);
    let (st, _) = call(addr, "POST", &url, &ann, json!({"user": " "})).await;
    assert_eq!(st, 400);
    let (st, _) = call(addr, "POST", &url, &bob, json!({"user": "Sam"})).await;
    assert_eq!(st, 403);
    // Read back oldest first, filtered, paged.
    let page = async |q: &str| -> Value {
        let (st, l) = call(
            addr,
            "GET",
            &format!("/voice/api/recordings/listened{q}"),
            &ann,
            json!({}),
        )
        .await;
        assert_eq!(st, 200, "{q}: {l}");
        assert_eq!(l["on"], true, "{q}: {l}");
        l
    };
    let get = async |q: &str| -> Vec<String> {
        page(q).await["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x["user"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(get("").await, ["Sam", "Kim"]);
    assert_eq!(get("?user=Kim").await, ["Kim"]);
    assert_eq!(get("?user=%20Kim%20").await, ["Kim"]);
    let one = page(format!("?id={id}&limit=1").as_str()).await;
    assert_eq!(one["entries"], json!([first]));
    assert_eq!(one["next"], first["seq"]);
    let two = page(format!("?id={id}&limit=1&after={}", one["next"]).as_str()).await;
    assert_eq!(two["entries"], json!([second]));
    assert!(two["next"].is_null());
    assert!(get("?id=9999").await.is_empty());
    let hour = |n: i64| now_ms() / 1000 + n * 3600;
    assert_eq!(
        get(format!("?from={}&to={}", hour(-1), hour(1)).as_str()).await,
        ["Sam", "Kim"]
    );
    assert!(get(format!("?from={}", hour(1)).as_str()).await.is_empty());
    assert!(get(format!("?to={}", hour(-1)).as_str()).await.is_empty());
    // The recording removed: what was listened to stays.
    let (st, _) = call(
        addr,
        "DELETE",
        &format!("/voice/api/recordings/{id}"),
        &ann,
        json!({}),
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(get("").await.len(), 2);
    // Past its keeping: gone.
    assert_eq!(v.hub.store.prune_listened(i64::MAX).unwrap(), 2);
    assert!(get("").await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn markers_hold_sos_alerts_messages_and_notes() {
    let (addr, _v, site) = server().await;
    let ann = login(addr, "ann").await;
    let bob = login(addr, "bob").await;
    let from = now_ms() - 1000;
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
    let mut a = Client::connect(addr, &ann, "").await;
    a.send(json!({"t": "join", "channel": crew})).await;
    a.wait("joined").await;
    a.send(json!({"t": "message", "channel": crew, "text": "gate open"}))
        .await;
    a.wait("message").await;
    // Two handsets' SOS: the first acknowledged.
    let (t3, cred3) = provision(addr, &ann, "Truck 3").await;
    let (_, cred4) = provision(addr, &ann, "Truck 4").await;
    let mut h3 = handset(addr, &cred3, "").await;
    let mut h4 = handset(addr, &cred4, "").await;
    h3.send(json!({"t": "sos", "text": "stuck"})).await;
    let alert = h3.wait("sos_sent").await["id"].as_u64().unwrap();
    h4.send(json!({"t": "sos"})).await;
    h4.wait("sos_sent").await;
    a.send(json!({"t": "sos_ack", "id": alert})).await;
    h3.wait("sos_ack").await;
    // Notes: one about Crew for five seconds, one for the whole site of the program's kind.
    let now = now_ms();
    let (st, n1) = call(
        addr,
        "POST",
        "/voice/api/markers",
        &ann,
        json!({"at_ms": now, "end_ms": now + 5000, "text": "shift change", "channel": crew}),
    )
    .await;
    assert_eq!(st, 200, "{n1}");
    assert_eq!(
        (n1["kind"].clone(), n1["channel"].clone()),
        (json!("note"), json!(crew))
    );
    let (st, n2) = call(
        addr,
        "POST",
        "/voice/api/markers",
        &ann,
        json!({"at_ms": now + 1, "text": "site-wide", "kind": "cue"}),
    )
    .await;
    assert_eq!(st, 200, "{n2}");
    assert!(audited(&site, "voice.marker.add").await.is_some());
    for bad in [
        json!({"at_ms": now, "text": ""}),
        json!({"at_ms": now, "end_ms": now - 1, "text": "x"}),
        json!({"at_ms": now, "text": "x", "kind": "sos"}),
        json!({"at_ms": now, "text": "x", "channel": "Nowhere"}),
    ] {
        let (st, _) = call(addr, "POST", "/voice/api/markers", &ann, bad.clone()).await;
        assert_eq!(st, 400, "{bad}");
    }

    let markers = async |q: &str| -> Vec<Value> {
        let (st, l) = call(
            addr,
            "GET",
            &format!("/voice/api/markers?since_ms={from}{q}"),
            &ann,
            json!({}),
        )
        .await;
        assert_eq!(st, 200, "{q}: {l}");
        l.as_array().unwrap().clone()
    };
    let all = markers("").await;
    let kinds: Vec<&str> = all.iter().map(|m| m["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds.len(), 5, "{all:?}");
    assert!(
        all.windows(2)
            .all(|w| w[0]["at_ms"].as_i64() <= w[1]["at_ms"].as_i64())
    );
    let sos: Vec<&Value> = all.iter().filter(|m| m["kind"] == "sos").collect();
    assert_eq!(sos.len(), 2);
    let acked = sos.iter().find(|m| m["handset"] == "Truck 3").unwrap();
    assert_eq!(acked["handset_id"], t3.as_str());
    assert_eq!(acked["text"], "stuck");
    assert_eq!(acked["by"], "ann");
    assert!(acked["end_ms"].as_i64().unwrap() >= acked["at_ms"].as_i64().unwrap());
    let open = sos.iter().find(|m| m["handset"] == "Truck 4").unwrap();
    assert!(open["end_ms"].is_null());
    let msg = all.iter().find(|m| m["kind"] == "message").unwrap();
    assert_eq!(
        (msg["text"].clone(), msg["from"].clone()),
        (json!("gate open"), json!("ann"))
    );
    assert_eq!(msg["channel"], crew);
    // By handset (its name or id): its SOS only.
    let one = markers("&handset=Truck%203").await;
    assert_eq!(one.len(), 1);
    assert_eq!(one[0]["id"], acked["id"]);
    assert_eq!(markers(format!("&handset={t3}").as_str()).await.len(), 1);
    // By kind.
    assert_eq!(markers("&kind=message").await.len(), 1);
    assert_eq!(markers("&kind=sos,note").await.len(), 3);
    assert_eq!(markers("&kind=cue").await.len(), 1);
    // By channel: its own, and those of no channel.
    let in_yard = markers(format!("&channel={yard}").as_str()).await;
    let ids: Vec<&str> = in_yard.iter().map(|m| m["id"].as_str().unwrap()).collect();
    assert_eq!(in_yard.len(), 3, "{ids:?}");
    assert!(
        in_yard
            .iter()
            .all(|m| m["kind"] == "sos" || m["kind"] == "cue")
    );
    assert_eq!(markers("&channel=Crew").await.len(), 5);
    // A range that ends before them: none.
    assert!(
        markers(format!("&until_ms={from}").as_str())
            .await
            .is_empty()
    );
    // Only notes are taken off; administrators only.
    let (st, _) = call(addr, "GET", "/voice/api/markers", &bob, json!({})).await;
    assert_eq!(st, 403);
    let sos_id = acked["id"].as_str().unwrap();
    let (st, _) = call(
        addr,
        "DELETE",
        &format!("/voice/api/markers/{sos_id}"),
        &ann,
        json!({}),
    )
    .await;
    assert_eq!(st, 400);
    let note = n1["id"].as_str().unwrap();
    let (st, _) = call(
        addr,
        "DELETE",
        &format!("/voice/api/markers/{note}"),
        &ann,
        json!({}),
    )
    .await;
    assert_eq!(st, 200);
    let (st, _) = call(
        addr,
        "DELETE",
        &format!("/voice/api/markers/{note}"),
        &ann,
        json!({}),
    )
    .await;
    assert_eq!(st, 404);
    assert!(audited(&site, "voice.marker.remove").await.is_some());
    assert_eq!(markers("").await.len(), 4);
}

/// A WAV's `data` length (bytes) and its cue points (sample, label), read from its chunks.
#[cfg(feature = "opus")]
fn wav_parts(b: &[u8]) -> (usize, Vec<(u32, String)>) {
    assert_eq!(&b[..4], b"RIFF");
    assert_eq!(&b[8..12], b"WAVE");
    assert_eq!(
        u32::from_le_bytes(b[4..8].try_into().unwrap()) as usize,
        b.len() - 8,
        "the RIFF size takes in every chunk"
    );
    let (mut at, mut data, mut cues, mut labels) = (12, 0, Vec::new(), Vec::new());
    while at + 8 <= b.len() {
        let id = &b[at..at + 4];
        let len = u32::from_le_bytes(b[at + 4..at + 8].try_into().unwrap()) as usize;
        let body = &b[at + 8..at + 8 + len];
        match id {
            b"data" => data = len,
            b"cue " => {
                let n = u32::from_le_bytes(body[..4].try_into().unwrap()) as usize;
                for k in 0..n {
                    let p = &body[4 + 24 * k..4 + 24 * (k + 1)];
                    cues.push((
                        u32::from_le_bytes(p[..4].try_into().unwrap()),
                        u32::from_le_bytes(p[20..24].try_into().unwrap()),
                    ));
                }
            }
            b"LIST" => {
                let mut i = 4;
                while i + 8 <= body.len() {
                    let l = u32::from_le_bytes(body[i + 4..i + 8].try_into().unwrap()) as usize;
                    if &body[i..i + 4] == b"labl" {
                        let cue = u32::from_le_bytes(body[i + 8..i + 12].try_into().unwrap());
                        let text = &body[i + 12..i + 8 + l];
                        let text = text.split(|c| *c == 0).next().unwrap();
                        labels.push((cue, String::from_utf8_lossy(text).into_owned()));
                    }
                    i += 8 + l + (l & 1);
                }
            }
            _ => {}
        }
        at += 8 + len + (len & 1);
    }
    let out = cues
        .iter()
        .map(|(id, sample)| {
            let label = labels
                .iter()
                .find(|(c, _)| c == id)
                .map_or(String::new(), |(_, t)| t.clone());
            (*sample, label)
        })
        .collect();
    (data, out)
}

/// The pages of an Ogg stream: (flags, granule, body).
#[cfg(feature = "opus")]
fn ogg_pages(mut b: &[u8]) -> Vec<(u8, u64, Vec<u8>)> {
    let mut out = Vec::new();
    while !b.is_empty() {
        assert_eq!(&b[..4], b"OggS");
        let n = b[26] as usize;
        let len: usize = b[27..27 + n].iter().map(|&v| v as usize).sum();
        out.push((
            b[5],
            u64::from_le_bytes(b[6..14].try_into().unwrap()),
            b[27 + n..27 + n + len].to_vec(),
        ));
        b = &b[27 + n + len..];
    }
    out
}

#[cfg(feature = "opus")]
#[tokio::test(flavor = "multi_thread")]
async fn a_range_is_exported_with_a_chapter_for_each_talk() {
    let (addr, v, site) = server().await;
    let ann = login(addr, "ann").await;
    let bob = login(addr, "bob").await;
    let crew = make_channel(
        addr,
        &ann,
        json!({"name": "Crew", "kind": "walkie", "access": "open"}),
    )
    .await;
    let at = now_ms() - 60_000;
    // Two seconds of talk, a second apart.
    record(&v, Some(crew), "ann", at, &tone(1.0, 0.1));
    record(&v, Some(crew), "bob", at + 2000, &tone(1.0, 0.3));
    let ask = |mode: &str, format: &str| json!({"since_ms": at - 1000, "until_ms": at + 10_000, "mode": mode, "format": format});
    let export = "/voice/api/recordings/export";

    // Packed: the gap shortened to 250 ms: 1 s, 250 ms, 1 s.
    let (st, h, body) = request(addr, "POST", export, &ann, &ask("packed", "wav")).await;
    assert_eq!(st, 200, "{}", String::from_utf8_lossy(&body));
    assert_eq!(header(&h, "content-type"), "audio/wav");
    let name = header(&h, "content-disposition");
    assert!(
        name.starts_with("attachment; filename=\"voice-") && name.ends_with(".wav\""),
        "{name}"
    );
    assert_eq!(header(&h, "x-voice-export-clips"), "2");
    let (data, cues) = wav_parts(&body);
    // (Less the last talk's first decoded samples, which a player drops too.)
    let skip = 2 * 312;
    assert_eq!(data, 2 * 108_000 - skip);
    assert_eq!(
        cues,
        [
            (0, "ann · Crew".to_owned()),
            (60_000, "bob · Crew".to_owned())
        ]
    );
    let (who, d) = audited(&site, "voice.recording.export").await.unwrap();
    assert_eq!((who.as_str(), d["mode"].as_str()), ("ann", Some("packed")));
    // Real: the gap kept.
    let (st, _, body) = request(addr, "POST", export, &ann, &ask("real", "wav")).await;
    assert_eq!(st, 200);
    let (data, cues) = wav_parts(&body);
    assert_eq!(data, 2 * 144_000 - skip);
    assert_eq!(cues[1].0, 96_000);
    // No file is left behind.
    until("the export's file removed", async || {
        !std::fs::read_dir(&v.hub.dir)
            .unwrap()
            .filter_map(Result::ok)
            .any(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
    })
    .await;

    // Ogg Opus: read back by Voice's own reader, its chapters in OpusTags.
    let (st, h, body) = request(addr, "POST", export, &ann, &ask("packed", "opus")).await;
    assert_eq!(st, 200);
    assert_eq!(header(&h, "content-type"), "audio/ogg; codecs=opus");
    let packets = idn_voice::ogg::packets(&body).unwrap();
    // 108 000 samples and the decoder's pre-skip, in 20 ms packets.
    assert_eq!(packets.len(), (108_000usize + 312).div_ceil(960));
    let pages = ogg_pages(&body);
    let tags = idn_voice::ogg::tag_comments(&pages[1].2).unwrap();
    assert_eq!(
        tags,
        [
            "CHAPTER001=00:00:00.000",
            "CHAPTER001NAME=ann · Crew",
            "CHAPTER002=00:00:01.250",
            "CHAPTER002NAME=bob · Crew",
        ]
    );
    assert_eq!(pages.last().unwrap().0 & 0x04, 0x04, "the stream ends");

    // One talker's only.
    let mut only_bob = ask("real", "wav");
    only_bob["from_id"] = json!("bob");
    let (st, h, body) = request(addr, "POST", export, &ann, &only_bob).await;
    assert_eq!(st, 200);
    assert_eq!(header(&h, "x-voice-export-clips"), "1");
    assert_eq!(wav_parts(&body).0, 2 * 48_000 - skip);

    // Refused: not an administrator, an ask that doesn't hold, nothing in the range.
    let (st, _) = call(addr, "POST", export, &bob, ask("real", "wav")).await;
    assert_eq!(st, 403);
    for bad in [ask("sideways", "wav"), ask("real", "mp3")] {
        let (st, _) = call(addr, "POST", export, &ann, bad).await;
        assert_eq!(st, 400);
    }
    let (st, _) = call(
        addr,
        "POST",
        export,
        &ann,
        json!({"since_ms": at, "until_ms": at, "format": "wav"}),
    )
    .await;
    assert_eq!(st, 400);
    let (st, _) = call(
        addr,
        "POST",
        export,
        &ann,
        json!({"since_ms": at + 5000, "until_ms": at + 6000}),
    )
    .await;
    assert_eq!(st, 404);
}

#[cfg(feature = "opus")]
#[tokio::test(flavor = "multi_thread")]
async fn recordings_named_by_their_ids_are_exported() {
    let (addr, v, site) = server_with(|c| {
        c.export_max_range = Duration::from_secs(3600);
        c.export_max_sound = Duration::from_secs(4);
        c.export_max_ids = 4;
    })
    .await;
    let ann = login(addr, "ann").await;
    let bob = login(addr, "bob").await;
    let at = now_ms() - 8 * 3_600_000;
    // One talk recorded in two channels, and one hours later (past the range limit).
    let a = record(&v, Some(1), "ann", at, &tone(1.0, 0.1));
    let copy = record(&v, Some(2), "ann", at, &tone(1.0, 0.1));
    let late = record(&v, Some(1), "bob", at + 7_200_000, &tone(1.0, 0.1));
    let other = record(&v, Some(1), "bob", at + 60_000, &tone(1.0, 0.1));
    let export = "/voice/api/recordings/export";
    let ask = |ids: &[u64], mode: &str| json!({"ids": ids, "mode": mode});

    // In the order they happened, one named twice once, the one not named left out.
    let body = ask(&[late, a, late], "packed");
    let (st, h, body) = request(addr, "POST", export, &ann, &body).await;
    assert_eq!(st, 200, "{}", String::from_utf8_lossy(&body));
    assert_eq!(header(&h, "x-voice-export-clips"), "2");
    assert_eq!(header(&h, "x-voice-export-missing"), "0");
    let (_, cues) = wav_parts(&body);
    assert_eq!(cues.len(), 2);
    assert!(cues[0].1.starts_with("ann"), "{cues:?}");
    assert_eq!(cues[1].0, 60_000);
    // Named from the first start to the last end.
    let name = idn_voice::export::file_name(at, at + 7_201_000, idn_voice::export::Format::Wav);
    assert_eq!(
        header(&h, "content-disposition"),
        format!("attachment; filename=\"{name}\"")
    );
    let (_, d) = audited(&site, "voice.recording.export").await.unwrap();
    assert_eq!(d["ids"], json!([late, a]));
    assert_eq!(d["ids_more"], 0);
    // Both recordings of one talk, when both are named.
    let (st, h, _) = request(addr, "POST", export, &ann, &ask(&[a, copy], "real")).await;
    assert_eq!(st, 200);
    assert_eq!(header(&h, "x-voice-export-clips"), "2");

    // Real mode counts the time between them: too long.
    let (st, e) = call(addr, "POST", export, &ann, ask(&[a, late], "real")).await;
    assert_eq!(st, 413, "{e}");
    assert!(e.to_string().contains("fewer recordings"), "{e}");
    // An unknown one: refused, and named.
    let (st, e) = call(addr, "POST", export, &ann, ask(&[a, 9999], "packed")).await;
    assert_eq!(st, 404, "{e}");
    assert!(e.to_string().contains("9999"), "{e}");
    // Not both ids and a range, no filters with ids, not too many, administrators only.
    for bad in [
        json!({"ids": [a], "since_ms": at, "until_ms": at + 1000}),
        json!({"ids": [a], "channel": 1}),
        json!({"ids": []}),
        json!({"ids": [a, copy, late, other, 9999]}),
        json!({}),
    ] {
        let (st, e) = call(addr, "POST", export, &ann, bad.clone()).await;
        assert_eq!(st, 400, "{bad}: {e}");
    }
    let (st, _) = call(addr, "POST", export, &bob, ask(&[a], "real")).await;
    assert_eq!(st, 403);
}

#[cfg(feature = "opus")]
#[tokio::test(flavor = "multi_thread")]
async fn exports_are_held_to_their_limits() {
    let (addr, v, _) = server_with(|c| {
        c.export_max_range = Duration::from_secs(3600);
        c.export_max_sound = Duration::from_secs(3);
    })
    .await;
    let ann = login(addr, "ann").await;
    let at = now_ms() - 60_000;
    record(&v, Some(1), "ann", at, &tone(1.0, 0.1));
    record(&v, Some(1), "ann", at + 4000, &tone(1.0, 0.1));
    let export = "/voice/api/recordings/export";
    // A range over the longest: 413.
    let (st, e) = call(
        addr,
        "POST",
        export,
        &ann,
        json!({"since_ms": at - 7_200_000, "until_ms": at + 10_000}),
    )
    .await;
    assert_eq!(st, 413, "{e}");
    // Five seconds of sound in real mode, three at most: 413; packed (2.25 s) fits.
    let ask = |mode: &str| json!({"since_ms": at - 1000, "until_ms": at + 10_000, "mode": mode});
    let (st, e) = call(addr, "POST", export, &ann, ask("real")).await;
    assert_eq!(st, 413, "{e}");
    assert!(e.to_string().contains("(3 s)"), "{e}");
    let (st, _, _) = request(addr, "POST", export, &ann, &ask("packed")).await;
    assert_eq!(st, 200);
    // One at a time: while one is being made (its slot held), 429, `busy`.
    let slot = v.hub.export_slot().unwrap();
    let (st, e) = call(addr, "POST", export, &ann, ask("packed")).await;
    assert_eq!((st, &e["code"]), (429, &json!("busy")), "{e}");
    drop(slot);
    let (st, _, _) = request(addr, "POST", export, &ann, &ask("packed")).await;
    assert_eq!(st, 200);
}

/// What a member missed comes without what is the administrators' (waveforms, where the
/// sound lies in the bucket, who protected it); their list has it still.
#[tokio::test(flavor = "multi_thread")]
async fn missed_talks_come_without_the_administrators_fields() {
    let (addr, v, _) = server().await;
    let ann = login(addr, "ann").await;
    let bob = login(addr, "bob").await;
    let crew = make_channel(
        addr,
        &ann,
        json!({"name": "Crew", "kind": "walkie", "access": "open"}),
    )
    .await;
    let id = v.hub.store.next_transmission().unwrap();
    v.hub
        .store
        .put_transmission(&Transmission {
            id,
            channel: Some(crew as u32),
            from: "ann".into(),
            start_ms: now_ms() - 5000,
            end_ms: now_ms() - 4000,
            frames: 50,
            peaks: Some(idn_voice::analyse::peaks(50, &[0; 100])),
            loudness_db: Some(-23.0),
            object: Some("voice/site/ann.opus".into()),
            object_bytes: Some(3000),
            protected: true,
            protected_by: Some("ann".into()),
            ..Default::default()
        })
        .unwrap();
    let mut b = Client::connect(addr, &bob, "").await;
    b.send(json!({"t": "join", "channel": crew})).await;
    b.wait("joined").await;
    b.send(json!({"t": "missed", "since_ms": 0})).await;
    let missed = b.wait("missed").await;
    let t = &missed["transmissions"][0];
    assert_eq!(t["id"], id);
    assert_eq!((&t["from"], &t["frames"]), (&json!("ann"), &json!(50)));
    for f in ["peaks", "object", "object_bytes", "protected_by"] {
        assert!(t.get(f).is_none(), "{f}: {t}");
    }
    let l = listed(addr, &ann, "?peaks=1").await;
    assert_eq!(l[0]["object"], "voice/site/ann.opus");
    assert_eq!(l[0]["protected_by"], "ann");
    assert_eq!(l[0]["peaks"]["per_s"], 50);
}

/// An export whose client goes away while it is made stops there: its file goes, and the
/// next export needn't wait for it.
#[cfg(feature = "opus")]
#[tokio::test(flavor = "multi_thread")]
async fn an_export_stops_when_its_client_is_gone() {
    let (addr, v, _) = server_with(|c| {
        c.export_max_range = Duration::from_secs(100 * 3600);
        c.export_max_sound = Duration::from_secs(100 * 3600);
    })
    .await;
    let ann = login(addr, "ann").await;
    // Two short talks 90 hours apart, the time between them kept: minutes of work.
    let at = now_ms() - 95 * 3_600_000;
    record(&v, None, "ann", at, &tone(0.2, 0.1));
    record(&v, None, "ann", at + 90 * 3_600_000, &tone(0.2, 0.1));
    let export = "/voice/api/recordings/export";
    let body = json!({"since_ms": at - 1, "until_ms": at + 91 * 3_600_000, "format": "opus"});
    let body = body.to_string();
    let making = || {
        std::fs::read_dir(&v.hub.dir)
            .unwrap()
            .filter_map(Result::ok)
            .any(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
    };
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    let req = format!(
        "POST {export} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nX-IDN-Voice: 1\r\nCookie: {ann}\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).await.unwrap();
    until("the export under way", async || making()).await;
    assert!(v.hub.export_slot().is_none(), "one at a time");
    drop(s);
    until("the export stopped", async || {
        !making() && v.hub.export_slot().is_some()
    })
    .await;
    // The next one is made.
    let next = json!({"since_ms": at - 1, "until_ms": at + 1000});
    let (st, _, _) = request(addr, "POST", export, &ann, &next).await;
    assert_eq!(st, 200);
}

/// Who fetched a recording's sound, and as what, in the order audited.
fn sounds(site: &Site) -> Vec<(String, Value)> {
    let all = site.audit.lock_ok();
    all.iter()
        .filter(|(_, a, _)| a == "voice.recording.sound")
        .map(|(w, _, d)| (w.clone(), d.clone()))
        .collect()
}

/// Hearing a recording is audited, replayed in a session or fetched over HTTP, and so is
/// its removal; what was refused or not there isn't.
#[tokio::test(flavor = "multi_thread")]
async fn hearing_and_removing_a_recording_is_audited() {
    let (addr, v, site) = server().await;
    let ann = login(addr, "ann").await;
    let bob = login(addr, "bob").await;
    let body = json!({"name": "Crew", "kind": "walkie", "access": "open"});
    let crew = make_channel(addr, &ann, body).await;
    let id = record(&v, Some(crew), "bob", now_ms() - 60_000, &fake(3));

    let mut a = Client::connect(addr, &ann, "").await;
    a.send(json!({"t": "join", "channel": crew})).await;
    a.wait("joined").await;
    a.send(json!({"t": "replay", "id": id})).await;
    a.wait("replay_end").await;
    let (who, d) = audited(&site, "voice.replay").await.expect("no replay");
    assert_eq!((who.as_str(), &d["id"]), ("ann", &json!(id)));

    let sound = async |cookie: &str, id: u64, query: &str| {
        let path = format!("/voice/api/recordings/{id}/sound{query}");
        request(addr, "GET", &path, cookie, &json!({})).await.0
    };
    assert_eq!(sound(&bob, id, "").await, 403);
    assert_eq!(sound(&ann, 9999, "").await, 404);
    assert_eq!(sound(&ann, id, "").await, 200);
    assert_eq!(sound(&ann, id, "?format=raw").await, 200);
    until("both audited", async || sounds(&site).len() >= 2).await;
    let heard = |format: &str| ("ann".to_owned(), json!({"id": id, "format": format}));
    assert_eq!(sounds(&site), [heard("ogg"), heard("raw")]);

    let path = format!("/voice/api/recordings/{id}");
    assert_eq!(call(addr, "DELETE", &path, &ann, json!({})).await.0, 200);
    let (who, d) = audited(&site, "voice.recording.remove")
        .await
        .expect("no removal");
    assert_eq!((who, d), ("ann".to_owned(), json!({"id": id})));
}

/// A recording's sound from the bucket is audited as one from disk.
#[tokio::test(flavor = "multi_thread")]
async fn hearing_a_recording_in_the_bucket_is_audited() {
    let (addr, v, site) = server_with(|cfg| {
        cfg.recordings = idn_voice::Recordings::Bucket(idn_voice::ClipsConfig {
            store: idn_voice::MemoryClips::new(),
            place: None,
            settings: idn_voice::ClipSettings::default(),
        });
    })
    .await;
    let ann = login(addr, "ann").await;
    let body = json!({"name": "Crew", "kind": "walkie", "access": "open"});
    let crew = make_channel(addr, &ann, body).await;
    let mut a = Client::connect(addr, &ann, "").await;
    a.send(json!({"t": "join", "channel": crew})).await;
    a.wait("joined").await;
    a.send(json!({"t": "talk", "on": true, "channel": crew}))
        .await;
    while a.wait("talking").await["on"] != true {}
    for p in fake(3) {
        a.talk_frame(&p).await;
    }
    // (The packets taken before the talk ends.)
    tokio::time::sleep(Duration::from_millis(100)).await;
    a.send(json!({"t": "talk", "on": false})).await;
    until("sent to the bucket", async || {
        let l = listed(addr, &ann, "").await;
        l.first().is_some_and(|t| t.get("object").is_some())
    })
    .await;
    let id = listed(addr, &ann, "").await[0]["id"].as_u64().unwrap();
    until("its file removed", async || {
        !idn_voice::record::path(&v.hub.dir, id).exists()
    })
    .await;
    let path = format!("/voice/api/recordings/{id}/sound");
    let (st, _, _) = request(addr, "GET", &path, &ann, &json!({})).await;
    assert_eq!(st, 200);
    until("audited", async || !sounds(&site).is_empty()).await;
    let heard = json!({"id": id, "format": "ogg"});
    assert_eq!(sounds(&site), [("ann".to_owned(), heard)]);
}
