//! Recordings over HTTP: the list's filters and paging, a recording's sound as an Ogg Opus
//! file and as its packets, for administrators only.

use crate::voice::{Client, http, login, make_channel};
use idn_voice::{Host, User, Voice, VoiceConfig};
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

struct RecHost;

impl Host for RecHost {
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
    fn audit(&self, _: &str, _: &str, _: Value) {}
}

async fn server() -> (SocketAddr, Voice) {
    let dir = idn_common::testing::TempDir::new("voice-test-rec");
    let v = Voice::start(VoiceConfig::new(dir.to_path_buf()), Arc::new(RecHost)).unwrap();
    let app = axum::Router::new().nest("/voice", v.router());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        let _dir = dir;
        axum::serve(l, app.into_make_service_with_connect_info::<SocketAddr>())
            .await
            .unwrap();
    });
    (addr, v)
}

/// A GET's status, headers (lower-case names) and body bytes (chunks joined).
async fn get_bytes(
    addr: SocketAddr,
    path: &str,
    cookie: &str,
) -> (u16, Vec<(String, String)>, Vec<u8>) {
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {addr}\r\nCookie: {cookie}\r\nConnection: close\r\n\r\n"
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
    let chunked = headers
        .iter()
        .any(|(k, v)| k == "transfer-encoding" && v.contains("chunked"));
    if chunked {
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

fn header<'a>(h: &'a [(String, String)], name: &str) -> &'a str {
    h.iter()
        .find(|(k, _)| k == name)
        .map_or("", |(_, v)| v.as_str())
}

/// The pages of an Ogg stream: (flags, granule, lacing values, body).
fn ogg_pages(mut b: &[u8]) -> Vec<(u8, u64, Vec<u8>, Vec<u8>)> {
    let mut out = Vec::new();
    while !b.is_empty() {
        assert_eq!(&b[..4], b"OggS");
        let n = b[26] as usize;
        let table = b[27..27 + n].to_vec();
        let len: usize = table.iter().map(|&v| v as usize).sum();
        out.push((
            b[5],
            u64::from_le_bytes(b[6..14].try_into().unwrap()),
            table,
            b[27 + n..27 + n + len].to_vec(),
        ));
        b = &b[27 + n + len..];
    }
    out
}

/// One talk of `packets` by `c` in `channel`.
async fn talk(c: &mut Client, channel: u64, packets: &[&[u8]]) {
    c.send(json!({"t": "talk", "on": true, "channel": channel}))
        .await;
    while c.wait("talking").await["on"] != true {}
    for p in packets {
        c.talk_frame(p).await;
    }
    // (The packets taken before the talk ends.)
    tokio::time::sleep(Duration::from_millis(100)).await;
    c.send(json!({"t": "talk", "on": false})).await;
    while c.wait("talking").await["on"] != false {}
}

/// The recordings listed for `query`.
async fn listed(addr: SocketAddr, admin: &str, query: &str) -> Vec<Value> {
    let (st, _, v) = http(
        addr,
        "GET",
        &format!("/voice/api/recordings{query}"),
        admin,
        &json!({}),
    )
    .await;
    assert_eq!(st, 200, "{query}: {v}");
    v.as_array().cloned().unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread")]
async fn recordings_are_listed_filtered_and_played() {
    let (addr, v) = server().await;
    let ann = login(addr, "ann").await;
    let bob = login(addr, "bob").await;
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
    let mut b = Client::connect(addr, &bob, "").await;
    for c in [&mut a, &mut b] {
        for ch in [crew, yard] {
            c.send(json!({"t": "join", "channel": ch})).await;
            c.wait("joined").await;
        }
    }
    // Bob in Crew: three 20 ms packets (CELT, mono); then 10 ms ones of 255 and 600 bytes.
    let small: [&[u8]; 3] = [&[0xF8, 1, 1], &[0xF8, 2, 2], &[0xF8, 3, 3]];
    talk(&mut b, crew, &small).await;
    let (mut p255, mut p600) = (vec![0x55u8; 255], vec![0x66u8; 600]);
    p255[0] = 30 << 3;
    p600[0] = 30 << 3;
    talk(&mut b, crew, &[p255.as_slice(), p600.as_slice()]).await;
    // Ann in Yard.
    let one: [&[u8]; 1] = [&[0xF8, 9, 9]];
    talk(&mut a, yard, &one).await;

    // Everything, oldest first (as before any filter).
    let all = listed(addr, &ann, "").await;
    let ids: Vec<u64> = all.iter().map(|t| t["id"].as_u64().unwrap()).collect();
    assert_eq!(ids.len(), 3);
    assert!(ids.windows(2).all(|w| w[0] < w[1]));
    let first = &all[0];
    assert_eq!(
        (first["from"].as_str(), first["frames"].as_u64()),
        (Some("bob"), Some(3))
    );
    assert_eq!(first["bytes"], 3 * (6 + 3));
    assert!(first["duration_ms"].as_i64().unwrap() >= 0);
    // By channel (id or name), by who talked, by time, at most a number, newest first,
    // paging back.
    let only =
        |l: Vec<Value>| -> Vec<u64> { l.iter().map(|t| t["id"].as_u64().unwrap()).collect() };
    assert_eq!(
        only(listed(addr, &ann, &format!("?channel={crew}")).await),
        ids[..2]
    );
    assert_eq!(only(listed(addr, &ann, "?channel=yard").await), ids[2..]);
    assert_eq!(only(listed(addr, &ann, "?from_id=ann").await), ids[2..]);
    assert_eq!(
        only(listed(addr, &ann, "?from_id=bob&limit=1").await),
        ids[1..2]
    );
    assert_eq!(
        only(listed(addr, &ann, "?order=desc").await),
        ids.iter().rev().copied().collect::<Vec<_>>()
    );
    assert_eq!(
        only(listed(addr, &ann, &format!("?before_id={}&limit=1", ids[2])).await),
        ids[1..2]
    );
    let start = all[2]["start_ms"].as_i64().unwrap();
    assert_eq!(
        only(listed(addr, &ann, &format!("?since_ms={start}&channel={yard}")).await),
        ids[2..]
    );
    assert!(
        listed(addr, &ann, &format!("?until_ms={}", all[0]["start_ms"]))
            .await
            .is_empty()
    );
    assert!(listed(addr, &ann, "?handset=Truck%2012").await.is_empty());
    let (st, _, _) = http(
        addr,
        "GET",
        "/voice/api/recordings?channel=Nowhere",
        &ann,
        &json!({}),
    )
    .await;
    assert_eq!(st, 400);
    let (st, _, _) = http(
        addr,
        "GET",
        "/voice/api/recordings?order=up",
        &ann,
        &json!({}),
    )
    .await;
    assert_eq!(st, 400);

    // The first as an Ogg Opus file: its header pages, then the three packets on one page
    // ending the stream, 3 × 960 samples.
    let path = |id: u64, q: &str| format!("/voice/api/recordings/{id}/sound{q}");
    let (st, h, body) = get_bytes(addr, &path(ids[0], ""), &ann).await;
    assert_eq!(st, 200);
    assert_eq!(header(&h, "content-type"), "audio/ogg; codecs=opus");
    assert_eq!(
        header(&h, "content-disposition"),
        format!("inline; filename=\"voice-{}.opus\"", ids[0])
    );
    let pages = ogg_pages(&body);
    assert_eq!(pages.len(), 3);
    assert_eq!((pages[0].0, pages[0].1), (2, 0));
    assert_eq!(&pages[0].3[..8], b"OpusHead");
    assert_eq!(pages[0].3[9], 1, "mono");
    assert_eq!(&pages[1].3[..8], b"OpusTags");
    assert_eq!((pages[2].0, pages[2].1), (4, 3 * 960));
    assert_eq!(pages[2].3, [0xF8, 1, 1, 0xF8, 2, 2, 0xF8, 3, 3]);
    // The second: 10 ms packets of 255 and 600 bytes, laced.
    let (_, _, body) = get_bytes(addr, &path(ids[1], ""), &ann).await;
    let pages = ogg_pages(&body);
    assert_eq!(pages[2].1, 2 * 480);
    assert_eq!(pages[2].2, [255, 0, 255, 255, 90]);
    // Raw: each packet's length (u16 LE) and its bytes.
    let (st, h, body) = get_bytes(addr, &path(ids[0], "?format=raw"), &ann).await;
    assert_eq!(st, 200);
    assert_eq!(header(&h, "content-type"), "application/octet-stream");
    assert_eq!(body, [3, 0, 0xF8, 1, 1, 3, 0, 0xF8, 2, 2, 3, 0, 0xF8, 3, 3]);

    // Administrators only; an unknown recording, or one whose file is gone: 404.
    let (st, _, _) = get_bytes(addr, &path(ids[0], ""), &bob).await;
    assert_eq!(st, 403);
    let (st, _, _) = get_bytes(addr, &path(ids[0], ""), "").await;
    assert_eq!(st, 401);
    let (st, _, _) = get_bytes(addr, &path(9999, ""), &ann).await;
    assert_eq!(st, 404);
    let (st, _, _) = get_bytes(addr, &path(ids[0], "?format=wav"), &ann).await;
    assert_eq!(st, 400);
    idn_voice::record::remove(&v.hub.dir, ids[2]);
    let (st, _, _) = get_bytes(addr, &path(ids[2], ""), &ann).await;
    assert_eq!(st, 404);
    // (Listed still, without its size.)
    let last = listed(addr, &ann, "?from_id=ann").await;
    assert!(last[0].get("bytes").is_none());
}

/// A Voice whose recordings go to `bucket`, keys under `voice/site1/`, tried again quickly.
async fn server_with_bucket(bucket: Arc<idn_voice::MemoryClips>) -> (SocketAddr, Voice) {
    let dir = idn_common::testing::TempDir::new("voice-test-rec-bucket");
    let mut cfg = VoiceConfig::new(dir.to_path_buf());
    cfg.recordings = idn_voice::Recordings::Bucket(idn_voice::ClipsConfig {
        store: bucket,
        place: None,
        settings: idn_voice::ClipSettings {
            prefix: "voice".into(),
            site: "site1".into(),
            retry_first: Duration::from_millis(20),
            retry_max: Duration::from_millis(100),
            ..Default::default()
        },
    });
    let v = Voice::start(cfg, Arc::new(RecHost)).unwrap();
    let app = axum::Router::new().nest("/voice", v.router());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        let _dir = dir;
        axum::serve(l, app.into_make_service_with_connect_info::<SocketAddr>())
            .await
            .unwrap();
    });
    (addr, v)
}

/// Waits (5 s at most) until `done` holds.
async fn until(what: &str, mut done: impl AsyncFnMut() -> bool) {
    let end = std::time::Instant::now() + Duration::from_secs(5);
    while !done().await {
        assert!(std::time::Instant::now() < end, "{what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// With a bucket: a recording goes there once its talk ended and its file goes; it is
/// listed with its key and size, played from the bucket (as Ogg and as packets), waits on
/// disk while the bucket is down, and its object goes with it.
#[tokio::test(flavor = "multi_thread")]
async fn recordings_go_to_the_bucket_and_are_played_from_it() {
    let bucket = idn_voice::MemoryClips::new();
    let (addr, v) = server_with_bucket(bucket.clone()).await;
    let ann = login(addr, "ann").await;
    let bob = login(addr, "bob").await;
    let crew = make_channel(
        addr,
        &ann,
        json!({"name": "Crew One", "kind": "walkie", "access": "open"}),
    )
    .await;
    let mut b = Client::connect(addr, &bob, "").await;
    b.send(json!({"t": "join", "channel": crew})).await;
    b.wait("joined").await;
    let small: [&[u8]; 3] = [&[0xF8, 1, 1], &[0xF8, 2, 2], &[0xF8, 3, 3]];
    talk(&mut b, crew, &small).await;

    // Sent, its key in the entry, its file gone.
    until("sent to the bucket", async || {
        listed(addr, &ann, "").await[0].get("object").is_some()
    })
    .await;
    let t = listed(addr, &ann, "").await.remove(0);
    let id = t["id"].as_u64().unwrap();
    let key = t["object"].as_str().unwrap().to_owned();
    assert!(key.starts_with("voice/site1/"), "{key}");
    assert!(key.contains("/crew-one/"), "{key}");
    assert!(key.ends_with(&format!("-bob-{id}.opus")), "{key}");
    assert_eq!(bucket.keys(), std::slice::from_ref(&key));
    let (object, ctype) = bucket.object(&key).unwrap();
    assert_eq!(ctype, "audio/ogg; codecs=opus");
    assert_eq!(t["bytes"], object.len());
    until("its file removed", async || {
        !idn_voice::record::path(&v.hub.dir, id).exists()
    })
    .await;

    // Played from the bucket: the object itself, and its packets.
    let path = |q: &str| format!("/voice/api/recordings/{id}/sound{q}");
    let (st, h, body) = get_bytes(addr, &path(""), &ann).await;
    assert_eq!(st, 200);
    assert_eq!(header(&h, "content-type"), "audio/ogg; codecs=opus");
    assert_eq!(body, object);
    let (st, _, body) = get_bytes(addr, &path("?format=raw"), &ann).await;
    assert_eq!(st, 200);
    assert_eq!(body, [3, 0, 0xF8, 1, 1, 3, 0, 0xF8, 2, 2, 3, 0, 0xF8, 3, 3]);
    // An object emptied in the bucket: 502, not a sound of no bytes; put back, it plays.
    use idn_voice::ClipStore as _;
    bucket.put(&key, Vec::new(), &ctype).await.unwrap();
    for q in ["", "?format=raw"] {
        let (st, _, _) = get_bytes(addr, &path(q), &ann).await;
        assert_eq!(st, 502, "{q}");
    }
    bucket.put(&key, object.clone(), &ctype).await.unwrap();
    let (st, _, _) = get_bytes(addr, &path(""), &ann).await;
    assert_eq!(st, 200);
    // The bucket unreachable: 502, not "gone".
    bucket.set_down(true);
    let (st, _, _) = get_bytes(addr, &path(""), &ann).await;
    assert_eq!(st, 502);

    // While the bucket is down a recording waits on disk, is played from there, and the
    // status says so; once it is back, it is sent.
    talk(&mut b, crew, &small[..1]).await;
    until("waiting", async || {
        let (_, _, s) = http(addr, "GET", "/voice/api/status", &ann, &json!({})).await;
        s["recordings"]["waiting"] == 1 && s["recordings"]["last_error"].is_string()
    })
    .await;
    let waiting = listed(addr, &ann, "?order=desc&limit=1").await.remove(0);
    let second = waiting["id"].as_u64().unwrap();
    assert!(waiting.get("object").is_none());
    assert!(idn_voice::record::path(&v.hub.dir, second).exists());
    let (st, _, _) = get_bytes(addr, &format!("/voice/api/recordings/{second}/sound"), &ann).await;
    assert_eq!(st, 200, "from its file");
    bucket.set_down(false);
    until("sent once the bucket is back", async || {
        bucket.keys().len() == 2
    })
    .await;
    // (Counted just after the bucket has it.)
    until("both counted", async || {
        let (_, _, s) = http(addr, "GET", "/voice/api/status", &ann, &json!({})).await;
        s["recordings"]["store"] == "s3" && s["recordings"]["uploaded"] == 2
    })
    .await;

    // Removed: its entry at once, its object too.
    let (st, _, _) = http(
        addr,
        "DELETE",
        &format!("/voice/api/recordings/{id}"),
        &ann,
        &json!({}),
    )
    .await;
    assert_eq!(st, 200);
    until("its object removed", async || !bucket.keys().contains(&key)).await;
    let (st, _, _) = get_bytes(addr, &path(""), &ann).await;
    assert_eq!(st, 404);
}
