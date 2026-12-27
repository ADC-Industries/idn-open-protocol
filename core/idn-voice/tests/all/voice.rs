//! IDN Voice end to end over its WebSocket (the fallback path): channels made by an
//! administrator, talking and forwarding, half duplex (busy, priority, the time limit),
//! a password channel, calls and instant talk, messages, recordings, missed and replay.

use futures_util::{SinkExt, StreamExt};
use idn_voice::{Host, User, Voice, VoiceConfig};
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

struct TestHost;

fn users() -> Vec<User> {
    vec![
        User {
            name: "ann".into(),
            roles: vec!["admin".into()],
            admin: true,
        },
        User {
            name: "bob".into(),
            roles: vec!["operator".into()],
            admin: false,
        },
        User {
            name: "dan".into(),
            roles: vec!["driver".into()],
            admin: false,
        },
    ]
}

impl Host for TestHost {
    fn session_user(&self, _: &axum::http::HeaderMap) -> Option<User> {
        None
    }
    fn login(
        &self,
        name: &str,
        password: &str,
        _: std::net::IpAddr,
    ) -> Result<User, idn_voice::LoginRefused> {
        users()
            .into_iter()
            .find(|u| u.name == name && password == format!("pw-{name}"))
            .ok_or(idn_voice::LoginRefused::Wrong)
    }
    fn users(&self) -> Vec<User> {
        users()
    }
    fn audit(&self, _: &str, _: &str, _: Value) {}
}

/// The test host with a password stamp that a test changes (a password set again).
#[derive(Default)]
struct StampHost {
    stamp: std::sync::atomic::AtomicU64,
}

impl Host for StampHost {
    fn session_user(&self, h: &axum::http::HeaderMap) -> Option<User> {
        TestHost.session_user(h)
    }
    fn login(
        &self,
        name: &str,
        password: &str,
        from: std::net::IpAddr,
    ) -> Result<User, idn_voice::LoginRefused> {
        TestHost.login(name, password, from)
    }
    fn users(&self) -> Vec<User> {
        users()
    }
    fn audit(&self, _: &str, _: &str, _: Value) {}
    fn password_stamp(&self, _: &str) -> Option<u64> {
        Some(self.stamp.load(std::sync::atomic::Ordering::Relaxed))
    }
}

/// A host whose password checks panic until it is mended.
#[derive(Default)]
struct BrokenHost {
    mended: std::sync::atomic::AtomicBool,
}

impl Host for BrokenHost {
    fn session_user(&self, _: &axum::http::HeaderMap) -> Option<User> {
        None
    }
    fn login(
        &self,
        name: &str,
        password: &str,
        from: std::net::IpAddr,
    ) -> Result<User, idn_voice::LoginRefused> {
        if !self.mended.load(std::sync::atomic::Ordering::Relaxed) {
            panic!("the check failed");
        }
        TestHost.login(name, password, from)
    }
    fn users(&self) -> Vec<User> {
        users()
    }
    fn audit(&self, _: &str, _: &str, _: Value) {}
}

/// A sign-in whose check fails to run is answered as one with no turn, never as a wrong
/// password, and isn't counted: more of them than the limit are all the same.
#[tokio::test(flavor = "multi_thread")]
async fn a_sign_in_that_cannot_be_checked_is_not_a_wrong_password() {
    let host = Arc::new(BrokenHost::default());
    let (addr, _v) = server_with(host.clone()).await;
    for _ in 0..7 {
        let body = json!({"user": "bob", "password": "pw-bob"});
        let (st, _, r) = http(addr, "POST", "/voice/api/login", "", &body).await;
        assert_eq!(st, 503, "{r}");
        assert_eq!(r["code"], "busy");
    }
    // None stayed counted.
    host.mended
        .store(true, std::sync::atomic::Ordering::Relaxed);
    login(addr, "bob").await;
}

/// A host whose password checks take a while.
struct SlowHost;

impl Host for SlowHost {
    fn session_user(&self, _: &axum::http::HeaderMap) -> Option<User> {
        None
    }
    fn login(
        &self,
        name: &str,
        password: &str,
        from: std::net::IpAddr,
    ) -> Result<User, idn_voice::LoginRefused> {
        std::thread::sleep(Duration::from_millis(50));
        TestHost.login(name, password, from)
    }
    fn users(&self) -> Vec<User> {
        users()
    }
    fn audit(&self, _: &str, _: &str, _: Value) {}
}

/// More right sign-ins at once from one address than its limit all get in.
#[tokio::test(flavor = "multi_thread")]
async fn right_sign_ins_at_once_all_get_in() {
    let (addr, _v) = server_with(Arc::new(SlowHost)).await;
    let all: Vec<_> = (0..12)
        .map(|_| tokio::spawn(async move { login(addr, "bob").await }))
        .collect();
    for one in all {
        one.await.unwrap();
    }
}

async fn server() -> (SocketAddr, Voice) {
    server_with(Arc::new(TestHost)).await
}

async fn server_with(host: Arc<dyn Host>) -> (SocketAddr, Voice) {
    let dir = idn_common::testing::TempDir::new("voice-test");
    let cfg = VoiceConfig::new(dir.to_path_buf());
    let v = Voice::start(cfg, host).unwrap();
    let app = axum::Router::new().nest("/voice", v.router());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        // (The folder kept while the server runs: removed when the test's runtime ends.)
        let _dir = dir;
        axum::serve(l, app.into_make_service_with_connect_info::<SocketAddr>())
            .await
            .unwrap();
    });
    (addr, v)
}

/// A plain HTTP/1.1 request: (status, Set-Cookie value, body).
pub(crate) async fn http(
    addr: SocketAddr,
    method: &str,
    path: &str,
    cookie: &str,
    body: &Value,
) -> (u16, String, Value) {
    let b = body.to_string();
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nX-IDN-Voice: 1\r\nCookie: {cookie}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}",
        b.len()
    );
    s.write_all(req.as_bytes()).await.unwrap();
    let mut out = Vec::new();
    s.read_to_end(&mut out).await.unwrap();
    let text = String::from_utf8_lossy(&out).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head
        .split(' ')
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let cookie = head
        .lines()
        .find_map(|l| {
            l.strip_prefix("set-cookie: ")
                .or_else(|| l.strip_prefix("Set-Cookie: "))
        })
        .map(|c| c.split(';').next().unwrap_or("").to_owned())
        .unwrap_or_default();
    (
        status,
        cookie,
        serde_json::from_str(body.trim()).unwrap_or(Value::Null),
    )
}

pub(crate) async fn login(addr: SocketAddr, name: &str) -> String {
    let (st, cookie, _) = http(
        addr,
        "POST",
        "/voice/api/login",
        "",
        &json!({"user": name, "password": format!("pw-{name}")}),
    )
    .await;
    assert_eq!(st, 200, "login {name}");
    cookie
}

pub(crate) type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

pub(crate) struct Client {
    pub(crate) ws: Ws,
    pub(crate) sid: u64,
    /// Messages read while waiting for another.
    pub(crate) held: Vec<Value>,
    pub(crate) frames: Vec<Vec<u8>>,
    /// Its `hello`.
    pub(crate) hello: Value,
}

impl Client {
    pub(crate) async fn connect(addr: SocketAddr, cookie: &str, query: &str) -> Client {
        let mut req = format!("ws://{addr}/voice/ws{query}")
            .into_client_request()
            .unwrap();
        if !cookie.is_empty() {
            req.headers_mut().insert("Cookie", cookie.parse().unwrap());
        }
        Client::open(req).await
    }

    /// From a request made ready (a handset's Bearer credential, §V.13).
    pub(crate) async fn open(
        req: tokio_tungstenite::tungstenite::handshake::client::Request,
    ) -> Client {
        let (ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
        let mut c = Client {
            ws,
            sid: 0,
            held: vec![],
            frames: vec![],
            hello: Value::Null,
        };
        let h = c.wait("hello").await;
        c.sid = h["sid"].as_u64().unwrap();
        c.hello = h;
        c
    }

    pub(crate) async fn send(&mut self, v: Value) {
        self.ws
            .send(Message::Text(v.to_string().into()))
            .await
            .unwrap();
    }

    pub(crate) async fn talk_frame(&mut self, data: &[u8]) {
        let mut b = vec![1u8];
        b.extend_from_slice(data);
        self.ws.send(Message::Binary(b.into())).await.unwrap();
    }

    pub(crate) async fn next(&mut self, secs: u64) -> Option<Value> {
        loop {
            match tokio::time::timeout(Duration::from_secs(secs), self.ws.next()).await {
                Ok(Some(Ok(Message::Text(t)))) => return serde_json::from_str(&t).ok(),
                Ok(Some(Ok(Message::Binary(b)))) => self.frames.push(b.to_vec()),
                Ok(Some(Ok(_))) => {}
                _ => return None,
            }
        }
    }

    /// The next message of type `t` (others kept).
    pub(crate) async fn wait(&mut self, t: &str) -> Value {
        if let Some(i) = self.held.iter().position(|m| m["t"] == t) {
            return self.held.remove(i);
        }
        loop {
            let m = self.next(5).await.unwrap_or_else(|| panic!("no {t}"));
            if m["t"] == t {
                return m;
            }
            self.held.push(m);
        }
    }

    /// Waits until `n` binary frames have come.
    pub(crate) async fn frames(&mut self, n: usize) {
        let end = tokio::time::Instant::now() + Duration::from_secs(5);
        while self.frames.len() < n && tokio::time::Instant::now() < end {
            if let Some(m) = self.next(1).await {
                self.held.push(m);
            }
        }
        assert!(
            self.frames.len() >= n,
            "{} of {n} frames",
            self.frames.len()
        );
    }
}

pub(crate) async fn make_channel(addr: SocketAddr, admin: &str, body: Value) -> u64 {
    let (st, _, v) = http(addr, "POST", "/voice/api/channels", admin, &body).await;
    assert_eq!(st, 200, "{v}");
    v["id"].as_u64().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn channels_talk_calls_messages_and_recordings() {
    let (addr, _v) = server().await;
    let ann = login(addr, "ann").await;
    let bob = login(addr, "bob").await;
    let dan = login(addr, "dan").await;
    // Only administrators make channels.
    let (st, _, _) = http(
        addr,
        "POST",
        "/voice/api/channels",
        &bob,
        &json!({"name": "X", "kind": "walkie", "access": "open"}),
    )
    .await;
    assert_eq!(st, 403);
    let crew = make_channel(
        addr,
        &ann,
        json!({"name": "Crew", "kind": "walkie", "access": "open"}),
    )
    .await;
    let gate = make_channel(addr, &ann, json!({"name": "Gate", "kind": "walkie", "half_duplex": true, "limit_s": 2, "access": "open"})).await;
    let locked = make_channel(
        addr,
        &ann,
        json!({"name": "Locked", "kind": "walkie", "access": "password", "password": "abc"}),
    )
    .await;
    let band = make_channel(
        addr,
        &ann,
        json!({"name": "Band", "kind": "iem", "source": "PC (Aux 1)", "access": "guest"}),
    )
    .await;
    // An IEM source may name its channels (`|ch=N`: N and N+1, N from 1 to 63).
    let matrix = make_channel(
        addr,
        &ann,
        json!({"name": "Matrix", "kind": "iem", "source": "DESK (Matrix)|ch=37",
               "access": "guest"}),
    )
    .await;
    for bad in ["DESK (Matrix)|ch=64", "DESK (Matrix)|ch=0", "|ch=3"] {
        let (st, _, _) = http(
            addr,
            "POST",
            "/voice/api/channels",
            &ann,
            &json!({"id": matrix, "name": "Matrix", "kind": "iem", "source": bad,
                    "access": "guest"}),
        )
        .await;
        assert_eq!(st, 400, "{bad}");
    }
    let (st, _, _) = http(
        addr,
        "DELETE",
        &format!("/voice/api/channels/{matrix}"),
        &ann,
        &json!({}),
    )
    .await;
    assert_eq!(st, 200);

    let mut a = Client::connect(addr, &ann, "").await;
    let mut b = Client::connect(addr, &bob, "").await;
    let mut d = Client::connect(addr, &dan, "").await;

    // Talking in a full-duplex channel reaches the other members, unchanged.
    for c in [&mut b, &mut d] {
        c.send(json!({"t": "join", "channel": crew})).await;
        c.wait("joined").await;
    }
    b.send(json!({"t": "talk", "on": true, "channel": crew}))
        .await;
    while b.wait("talking").await["on"] != true {}
    for i in 0..3u8 {
        b.talk_frame(&[0xF8, i, i]).await;
    }
    d.frames(3).await;
    let f = &d.frames[0];
    assert_eq!(f[0], 1);
    assert_eq!(
        u32::from_le_bytes(f[1..5].try_into().unwrap()) as u64,
        b.sid
    );
    assert_eq!(u32::from_le_bytes(f[5..9].try_into().unwrap()) as u64, crew);
    assert_eq!(&f[13..], &[0xF8, 0, 0]);
    b.send(json!({"t": "talk", "on": false})).await;
    // Ann isn't in Crew: nothing reached her.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let _ = a.next(1).await;
    assert!(a.frames.is_empty());

    // Half duplex: busy for another, taken by priority (ann is an administrator).
    for c in [&mut a, &mut b, &mut d] {
        c.send(json!({"t": "join", "channel": gate})).await;
        c.wait("joined").await;
    }
    b.send(json!({"t": "talk", "on": true, "channel": gate}))
        .await;
    while b.wait("talking").await["on"] != true {}
    d.send(json!({"t": "talk", "on": true, "channel": gate}))
        .await;
    assert_eq!(d.wait("busy").await["by"], "bob");
    a.send(json!({"t": "talk", "on": true, "channel": gate}))
        .await;
    assert_eq!(b.wait("taken").await["by"], "ann");
    while a.wait("talking").await["on"] != true {}
    a.send(json!({"t": "talk", "on": false})).await;
    while a.wait("talking").await["on"] != false {}
    // The time limit (2 s).
    d.send(json!({"t": "talk", "on": true, "channel": gate}))
        .await;
    loop {
        let m = d.wait("talking").await;
        if m["on"] == false {
            assert_eq!(m["why"], "time limit");
            break;
        }
    }

    // A password channel.
    let mut g = Client::connect(addr, "", "?guest=Visitor").await;
    g.send(json!({"t": "join", "channel": locked, "password": "nope"}))
        .await;
    assert_eq!(g.wait("error").await["error"], "wrong password");
    g.send(json!({"t": "join", "channel": locked, "password": "abc"}))
        .await;
    g.wait("joined").await;
    // Guests may enter a guest IEM channel, listen-only.
    g.send(json!({"t": "join", "channel": band})).await;
    assert_eq!(g.wait("joined").await["may_talk"], false);
    // ... but not an Open one.
    g.send(json!({"t": "join", "channel": crew})).await;
    g.wait("error").await;

    // Calls: ring, answer, talk into the call.
    b.send(json!({"t": "call", "user": "dan"})).await;
    let ring = d.wait("ring").await;
    assert_eq!(ring["from"], "bob");
    d.send(json!({"t": "answer", "call": ring["call"], "accept": true}))
        .await;
    loop {
        if b.wait("call").await["state"] == "answered" {
            break;
        }
    }
    let before = d.frames.len();
    b.send(json!({"t": "talk", "on": true, "call": ring["call"]}))
        .await;
    while b.wait("talking").await["on"] != true {}
    b.talk_frame(&[1, 2, 3]).await;
    d.frames(before + 1).await;
    assert_eq!(
        u32::from_le_bytes(d.frames[before][5..9].try_into().unwrap()),
        0
    );
    b.send(json!({"t": "talk", "on": false})).await;
    b.send(json!({"t": "hangup", "call": ring["call"]})).await;
    // Instant talk refused when the other takes calls only.
    d.send(json!({"t": "settings", "settings": {"instant_from": "never"}}))
        .await;
    d.wait("settings").await;
    b.send(json!({"t": "talk", "on": true, "user": "dan"}))
        .await;
    assert!(
        b.wait("error").await["error"]
            .as_str()
            .unwrap()
            .contains("calls only")
    );

    // Messages and their history.
    b.send(json!({"t": "message", "channel": crew, "text": "truck 7 at the gate"}))
        .await;
    assert_eq!(
        d.wait("message").await["message"]["text"],
        "truck 7 at the gate"
    );
    d.send(json!({"t": "history", "channel": crew})).await;
    assert_eq!(
        d.wait("history").await["messages"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // Recordings: bob's Crew talk was recorded; dan was missing nothing of his own.
    d.send(json!({"t": "missed", "since_ms": 0})).await;
    let missed = d.wait("missed").await;
    let list = missed["transmissions"].as_array().unwrap();
    let crew_talk = list
        .iter()
        .find(|t| t["channel"] == crew && t["from"] == "bob")
        .expect("bob's talk in Crew recorded");
    assert_eq!(crew_talk["frames"], 3);
    let before = d.frames.len();
    d.send(json!({"t": "replay", "id": crew_talk["id"]})).await;
    d.wait("replay_end").await;
    d.frames(before + 3).await;
    assert_eq!(d.frames[before][0], 2);
    assert_eq!(&d.frames[before][13..], &[0xF8, 0, 0]);
    // A guest can't hear a recording of a channel it isn't in.
    g.send(json!({"t": "replay", "id": crew_talk["id"]})).await;
    g.wait("error").await;
}

/// Another site's page can't change anything (no X-IDN-Voice header) nor open a signed-in
/// socket (its Origin isn't this server).
#[tokio::test(flavor = "multi_thread")]
async fn other_sites_pages_are_refused() {
    let (addr, _v) = server().await;
    let ann = login(addr, "ann").await;
    // No header: refused.
    let b = json!({"name": "X", "kind": "walkie", "access": "open"}).to_string();
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    let req = format!(
        "POST /voice/api/channels HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nCookie: {ann}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}",
        b.len()
    );
    s.write_all(req.as_bytes()).await.unwrap();
    let mut out = Vec::new();
    s.read_to_end(&mut out).await.unwrap();
    assert!(String::from_utf8_lossy(&out).starts_with("HTTP/1.1 403"));
    // A signed-in socket from another origin: refused.
    let mut req = format!("ws://{addr}/voice/ws")
        .into_client_request()
        .unwrap();
    req.headers_mut().insert("Cookie", ann.parse().unwrap());
    req.headers_mut()
        .insert("Origin", "https://evil.example".parse().unwrap());
    assert!(tokio_tungstenite::connect_async(req).await.is_err());
    // From its own origin: fine.
    let mut req = format!("ws://{addr}/voice/ws")
        .into_client_request()
        .unwrap();
    req.headers_mut().insert("Cookie", ann.parse().unwrap());
    req.headers_mut()
        .insert("Origin", format!("http://{addr}").parse().unwrap());
    assert!(tokio_tungstenite::connect_async(req).await.is_ok());
}

/// A guest's socket and a change from a page of another origin are refused; from the
/// server's own page, one of a listed origin and a program (no `Origin`) they are taken.
#[tokio::test(flavor = "multi_thread")]
async fn guests_come_from_this_servers_pages_or_listed_ones() {
    let (addr, v) = server().await;
    let guest = async |origin: Option<&str>| {
        let mut req = format!("ws://{addr}/voice/ws?guest=Visitor")
            .into_client_request()
            .unwrap();
        if let Some(o) = origin {
            req.headers_mut().insert("Origin", o.parse().unwrap());
        }
        tokio_tungstenite::connect_async(req).await.is_ok()
    };
    let own = format!("http://{addr}");
    assert!(guest(None).await);
    assert!(guest(Some(&own)).await);
    let app = "https://app.example.com";
    for other in [app, "null"] {
        assert!(!guest(Some(other)).await, "{other}");
    }
    v.set_origins(&[format!("{app}/")]).unwrap();
    assert!(guest(Some(app)).await);
    assert!(!guest(Some("https://evil.example")).await);
    assert!(v.set_origins(&["*".into()]).is_err());
    assert!(guest(Some(app)).await, "the list as it was");
    // A change, though it has the page's header.
    let ann = login(addr, "ann").await;
    let change = async |origin: &str| {
        let b = json!({"channel": "Nowhere", "text": "x"}).to_string();
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "POST /voice/api/messages HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nX-IDN-Voice: 1\r\nOrigin: {origin}\r\nCookie: {ann}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}",
            b.len()
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut out = Vec::new();
        s.read_to_end(&mut out).await.unwrap();
        String::from_utf8_lossy(&out).contains("a page of another site")
    };
    assert!(change("https://evil.example").await);
    assert!(!change(app).await && !change(&own).await);
}

/// A program's call (an operations system, a cue) posts into a channel: the channel by
/// name whatever the case, and `from` as the program says.
#[tokio::test(flavor = "multi_thread")]
async fn an_api_call_posts_a_message() {
    let (addr, _v) = server().await;
    let ann = login(addr, "ann").await;
    let crew = make_channel(
        addr,
        &ann,
        json!({"name": "Crew", "kind": "walkie", "access": "open"}),
    )
    .await;
    let mut a = Client::connect(addr, &ann, "").await;
    a.send(json!({"t": "join", "channel": crew})).await;
    a.wait("joined").await;
    let (st, r) = crate::handsets::call(
        addr,
        "POST",
        "/voice/api/messages",
        &[("Cookie", &ann)],
        &json!({"channel": "crew", "text": "Doors open", "from": "cue"}),
    )
    .await;
    assert_eq!(st, 200, "{r}");
    let m = a.wait("message").await;
    assert_eq!(m["message"]["text"], "Doors open");
    assert_eq!(m["message"]["from"], "cue");
    // No such channel: refused, nothing posted.
    let (st, _) = crate::handsets::call(
        addr,
        "POST",
        "/voice/api/messages",
        &[("Cookie", &ann)],
        &json!({"channel": "Nowhere", "text": "x"}),
    )
    .await;
    assert_eq!(st, 400);
}

/// Review 2026-11-07: a password set on an open channel takes out who didn't give it, and
/// a channel's floor held by an all-call is let go when the dispatcher leaves it. An
/// empty posted message is refused.
#[tokio::test(flavor = "multi_thread")]
async fn access_changes_and_floors_held_by_an_all_call() {
    let (addr, v) = server().await;
    let ann = login(addr, "ann").await;
    let bob = login(addr, "bob").await;
    let crew = make_channel(
        addr,
        &ann,
        json!({"name": "Crew", "kind": "walkie", "access": "open"}),
    )
    .await;
    let gate = make_channel(addr, &ann, json!({"name": "Gate", "kind": "walkie", "half_duplex": true, "limit_s": 0, "access": "open"})).await;
    let mut a = Client::connect(addr, &ann, "").await;
    let mut b = Client::connect(addr, &bob, "").await;
    for ch in [crew, gate] {
        for c in [&mut a, &mut b] {
            c.send(json!({"t": "join", "channel": ch})).await;
            c.wait("joined").await;
        }
    }
    // A password set on Crew: bob (no password given) is taken out; ann (administrator)
    // stays.
    let (st, _, _) = http(addr, "POST", "/voice/api/channels", &ann, &json!({"id": crew, "name": "Crew", "kind": "walkie", "access": "password", "password": "new"})).await;
    assert_eq!(st, 200);
    let left = b.wait("left").await;
    assert_eq!(left["channel"].as_u64(), Some(crew));
    assert_eq!(left["why"], "access changed");
    // Ann's all-call holds Gate's floor; she leaves Gate while still talking: bob may
    // talk there at once.
    a.send(json!({"t": "talk", "on": true, "all": true})).await;
    while a.wait("talking").await["on"] != true {}
    b.send(json!({"t": "talk", "on": true, "channel": gate}))
        .await;
    assert_eq!(b.wait("busy").await["by"], "ann");
    a.send(json!({"t": "leave", "channel": gate})).await;
    a.wait("left").await;
    b.send(json!({"t": "talk", "on": true, "channel": gate}))
        .await;
    while b.wait("talking").await["on"] != true {}
    // Posts are messages: 1 to 2,000 characters.
    assert!(v.hub.post(crew as u32, "cue", "  ").is_err());
}

/// The switches over the API: a channel posted again without them keeps them (its other
/// fields change), as do the site's settings and a person's; a client is told what is on
/// for it, and a refusal has its code and the command's `ref`.
#[tokio::test(flavor = "multi_thread")]
async fn a_channel_posted_again_keeps_its_switches() {
    let (addr, _v) = server().await;
    let ann = login(addr, "ann").await;
    let bob = login(addr, "bob").await;
    let post = |body: Value| {
        let ann = ann.clone();
        async move { http(addr, "POST", "/voice/api/channels", &ann, &body).await }
    };
    let whole = json!({"name": "Hall", "kind": "walkie", "access": "open"});
    let hall = make_channel(addr, &ann, whole.clone()).await;
    let read = || {
        let ann = ann.clone();
        async move {
            let (st, _, v) = http(addr, "GET", "/voice/api/channels", &ann, &Value::Null).await;
            assert_eq!(st, 200, "{v}");
            let list = v.as_array().unwrap();
            list.iter().find(|c| c["id"] == hall).unwrap().clone()
        }
    };
    let c = read().await;
    assert_eq!((&c["voice"], &c["messaging"]), (&json!(true), &json!(true)));
    let with = |more: Value| {
        let mut b = whole.clone();
        b["id"] = json!(hall);
        for (k, v) in more.as_object().unwrap() {
            b[k] = v.clone();
        }
        b
    };
    assert_eq!(post(with(json!({"messaging": false}))).await.0, 200);
    assert_eq!(post(with(json!({"description": "again"}))).await.0, 200);
    let c = read().await;
    assert_eq!(c["description"], "again");
    assert_eq!(
        (&c["voice"], &c["messaging"]),
        (&json!(true), &json!(false))
    );
    assert_eq!(post(with(json!({"voice": false}))).await.0, 200);
    assert_eq!(post(with(json!({"messaging": true}))).await.0, 200);
    let c = read().await;
    assert_eq!(
        (&c["voice"], &c["messaging"]),
        (&json!(false), &json!(true))
    );

    // Joined for its texts; a talk refused, with what the client numbered it.
    let mut b = Client::connect(addr, &bob, "").await;
    assert_eq!(
        b.hello["features"],
        json!({"voice": true, "messaging": true, "data": true})
    );
    b.send(json!({"t": "join", "channel": hall, "ref": 1}))
        .await;
    b.wait("joined").await;
    b.send(json!({"t": "talk", "on": true, "channel": hall, "ref": 2}))
        .await;
    assert_eq!(
        b.wait("error").await,
        json!({"t": "error", "what": "talk", "ref": 2, "code": "turned_off",
               "error": "voice is switched off for this channel"})
    );
    // One person's, then the site's.
    let switches = "/voice/api/switches/bob";
    let (st, _, v) = http(addr, "PUT", switches, &ann, &json!({"messaging": false})).await;
    assert_eq!((st, &v["messaging"]), (200, &json!(false)), "{v}");
    assert_eq!(b.wait("features").await["messaging"], false);
    b.send(json!({"t": "history", "channel": hall, "ref": "h"}))
        .await;
    let e = b.wait("error").await;
    assert_eq!((&e["ref"], &e["code"]), (&json!("h"), &json!("turned_off")));
    let (st, _, _) = http(addr, "PUT", switches, &bob, &json!({"messaging": null})).await;
    assert_eq!(st, 403, "administrators only");
    let (st, _, v) = http(addr, "PUT", switches, &ann, &json!({})).await;
    assert_eq!(
        (st, v),
        (
            200,
            json!({"key": "bob", "voice": null, "messaging": false})
        )
    );
    let nobody = "/voice/api/switches/nobody";
    let (st, _, v) = http(addr, "PUT", nobody, &ann, &json!({})).await;
    assert_eq!((st, &v["code"]), (404, &json!("not_found")));
    let settings = "/voice/api/settings";
    let (st, _, v) = http(
        addr,
        "POST",
        settings,
        &ann,
        &json!({"messaging_on": false}),
    )
    .await;
    assert_eq!((st, &v["messaging_on"]), (200, &json!(false)), "{v}");
    let text = json!({"channel": hall, "text": "hi"});
    let (st, _, v) = http(addr, "POST", "/voice/api/messages", &ann, &text).await;
    assert_eq!((st, &v["code"]), (403, &json!("turned_off")), "{v}");
    assert_eq!(v["error"], "messaging is switched off for this site");
    // (Not a setting, so not taken as one.)
    let start = json!({"start_options": {"voice": true}});
    let (st, _, _) = http(addr, "POST", settings, &ann, &start).await;
    assert_eq!(st, 400);
}

/// A message of type `t` within `secs` seconds (others skipped), however quiet the link is
/// meanwhile.
async fn within(c: &mut Client, t: &str, secs: u64) -> Value {
    let end = tokio::time::Instant::now() + Duration::from_secs(secs);
    loop {
        let left = end.saturating_duration_since(tokio::time::Instant::now());
        let m = c.next(left.as_secs().max(1)).await;
        match m {
            Some(m) if m["t"] == t => return m,
            Some(_) if tokio::time::Instant::now() < end => {}
            _ => panic!("no {t}"),
        }
    }
}

/// A password changed in the Site Manager ends Voice's own login and the user's live
/// sessions (they outlasted it; wide run 2026-12-03).
#[tokio::test(flavor = "multi_thread")]
async fn a_password_change_ends_logins_and_sessions() {
    let host = Arc::new(StampHost::default());
    let (addr, _v) = server_with(host.clone()).await;
    let bob = login(addr, "bob").await;
    let (_, _, me) = http(addr, "GET", "/voice/api/me", &bob, &json!({})).await;
    assert_eq!(me["name"], "bob");
    let mut b = Client::connect(addr, &bob, "").await;
    host.stamp.store(1, std::sync::atomic::Ordering::Relaxed);
    let (_, _, me) = http(addr, "GET", "/voice/api/me", &bob, &json!({})).await;
    assert_eq!(me["name"], Value::Null);
    // (Sessions are followed every 5 s.)
    let bye = within(&mut b, "bye", 12).await;
    assert_eq!(bye["why"], "your password was changed");
}

/// A login over HTTPS (here a proxy saying so) sets its cookie `Secure`, so the browser
/// never sends it over plain HTTP to the same host; over plain HTTP it is set as before.
#[tokio::test(flavor = "multi_thread")]
async fn a_login_over_https_sets_a_secure_cookie() {
    let (addr, _v) = server().await;
    for (https, extra) in [(false, ""), (true, "X-Forwarded-Proto: https\r\n")] {
        let b = json!({"user": "ann", "password": "pw-ann"}).to_string();
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "POST /voice/api/login HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nX-IDN-Voice: 1\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{b}",
            b.len()
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut out = Vec::new();
        s.read_to_end(&mut out).await.unwrap();
        let text = String::from_utf8_lossy(&out).into_owned();
        let set = text
            .lines()
            .find(|l| l.to_ascii_lowercase().starts_with("set-cookie:"))
            .unwrap_or_else(|| panic!("no cookie: {text}"));
        assert_eq!(set.contains("; Secure"), https, "{set}");
        assert!(set.contains("; HttpOnly"), "{set}");
    }
}

/// Guests are held to the site's limits per address and in all; refused, the socket
/// gets a `bye` saying why.
#[tokio::test(flavor = "multi_thread")]
async fn guests_are_limited() {
    let (addr, _v) = server().await;
    let ann = login(addr, "ann").await;
    let (st, _, _) = http(
        addr,
        "POST",
        "/voice/api/settings",
        &ann,
        &json!({"guests_per_address": 2}),
    )
    .await;
    assert_eq!(st, 200);
    let _g1 = Client::connect(addr, "", "?guest=one").await;
    let _g2 = Client::connect(addr, "", "?guest=two").await;
    let req = format!("ws://{addr}/voice/ws?guest=three")
        .into_client_request()
        .unwrap();
    let (ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    let mut g3 = Client {
        ws,
        sid: 0,
        held: vec![],
        frames: vec![],
        hello: Value::Null,
    };
    let bye = within(&mut g3, "bye", 5).await;
    assert!(
        bye["why"].as_str().unwrap().contains("too many guests"),
        "{bye}"
    );
    let (st, _, _) = http(
        addr,
        "POST",
        "/voice/api/settings",
        &ann,
        &json!({"guests_per_address": 0}),
    )
    .await;
    assert_eq!(st, 400);
}

/// A session makes 30 calls a minute at most: each rings the callee and is audited.
#[tokio::test(flavor = "multi_thread")]
async fn calls_are_limited() {
    let (addr, _v) = server().await;
    let bob = login(addr, "bob").await;
    let dan = login(addr, "dan").await;
    let mut b = Client::connect(addr, &bob, "").await;
    let _d = Client::connect(addr, &dan, "").await;
    for _ in 0..30 {
        b.send(json!({"t": "call", "user": "dan"})).await;
        assert_eq!(b.wait("call").await["state"], "ringing");
    }
    b.send(json!({"t": "call", "user": "dan"})).await;
    let e = b.wait("error").await;
    assert!(
        e["error"].as_str().unwrap().contains("too many calls"),
        "{e}"
    );
}

/// Sound on a session's stream is held to a rate, as its datagrams are: a flood is
/// dropped and counted before the hub's lock, and listeners get no more than the rate and
/// what may come at once.
#[tokio::test(flavor = "multi_thread")]
async fn stream_sound_is_limited() {
    let (addr, v) = server().await;
    let ann = login(addr, "ann").await;
    let bob = login(addr, "bob").await;
    let dan = login(addr, "dan").await;
    let crew = make_channel(
        addr,
        &ann,
        json!({"name": "Crew", "kind": "walkie", "access": "open"}),
    )
    .await;
    let mut b = Client::connect(addr, &bob, "").await;
    let mut d = Client::connect(addr, &dan, "").await;
    for c in [&mut b, &mut d] {
        c.send(json!({"t": "join", "channel": crew})).await;
        c.wait("joined").await;
    }
    b.send(json!({"t": "talk", "on": true, "channel": crew}))
        .await;
    while b.wait("talking").await["on"] != true {}
    let (rate, burst) = (
        idn_voice::hub::MAX_STREAM_SOUND_PER_S as usize,
        idn_voice::hub::MAX_STREAM_SOUND_BURST as usize,
    );
    let sent = burst + 3 * rate;
    let start = std::time::Instant::now();
    for i in 0..sent {
        b.talk_frame(&[0xF8, i as u8]).await;
    }
    let seconds = start.elapsed().as_secs() as usize + 1;
    // Everything sent is read (a ping's answer comes after the last frame).
    b.send(json!({"t": "ping"})).await;
    b.wait("pong").await;
    let dropped = v.hub.status()["stream_sound_dropped"].as_u64().unwrap() as usize;
    let taken = sent - dropped;
    assert!(dropped > 0, "nothing dropped of {sent}");
    assert!(
        taken <= burst + seconds * rate,
        "{taken} taken in {seconds} s"
    );
    d.frames(taken).await;
}

/// A direct message goes only to someone the site knows: a site user, a handset's key.
/// Any other name (once kept under a key of its own, however long) is refused.
#[tokio::test(flavor = "multi_thread")]
async fn messages_go_only_to_people_the_site_knows() {
    let (addr, _v) = server().await;
    let bob = login(addr, "bob").await;
    let mut b = Client::connect(addr, &bob, "").await;
    for to in [
        "zed".to_owned(),
        "x".repeat(5000),
        "handset:none".to_owned(),
    ] {
        b.send(json!({"t": "message", "user": to, "text": "hello"}))
            .await;
        let e = b.wait("error").await;
        assert_eq!(e["what"], "message", "{e}");
        assert_eq!(e["error"], "no such person", "{e}");
    }
}

/// A dispatcher's all-call holds a half-duplex channel's floor; when an administrator
/// takes their talk right there away, the floor goes with it (it was kept; wide run
/// 2026-12-03).
#[tokio::test(flavor = "multi_thread")]
async fn an_all_call_lets_a_floor_go_with_the_talk_right() {
    let (addr, _v) = server().await;
    let ann = login(addr, "ann").await;
    let bob = login(addr, "bob").await;
    let dan = login(addr, "dan").await;
    let (st, _, _) = http(
        addr,
        "POST",
        "/voice/api/settings",
        &ann,
        &json!({"dispatch": [{"role": "operator"}]}),
    )
    .await;
    assert_eq!(st, 200);
    let gate = |op_talk: bool| {
        json!({"name": "Gate", "kind": "walkie", "half_duplex": true, "limit_s": 0,
            "access": "auth", "allow": [{"role": "operator", "talk": op_talk},
            {"role": "driver", "talk": true}]})
    };
    let id = make_channel(addr, &ann, gate(true)).await;
    let mut b = Client::connect(addr, &bob, "").await;
    let mut d = Client::connect(addr, &dan, "").await;
    for c in [&mut b, &mut d] {
        c.send(json!({"t": "join", "channel": id})).await;
        c.wait("joined").await;
    }
    b.send(json!({"t": "talk", "on": true, "all": true})).await;
    while b.wait("talking").await["on"] != true {}
    d.send(json!({"t": "talk", "on": true, "channel": id}))
        .await;
    assert_eq!(d.wait("busy").await["by"], "bob");
    let mut changed = gate(false);
    changed["id"] = json!(id);
    let (st, _, _) = http(addr, "POST", "/voice/api/channels", &ann, &changed).await;
    assert_eq!(st, 200);
    d.send(json!({"t": "talk", "on": true, "channel": id}))
        .await;
    while d.wait("talking").await["on"] != true {}
}

/// Whether a `talkers` message lists `who`.
fn names(t: &Value, who: &str) -> bool {
    t["talkers"]
        .as_array()
        .is_some_and(|l| l.iter().any(|x| x["name"] == who))
}

/// An all-caller who leaves a channel while talking is no longer its talker: its members
/// are told at once (they kept showing the all-caller talking).
#[tokio::test(flavor = "multi_thread")]
async fn an_all_caller_leaving_a_channel_is_no_longer_its_talker() {
    let (addr, _v) = server().await;
    let ann = login(addr, "ann").await;
    let bob = login(addr, "bob").await;
    let mut ids = Vec::new();
    for name in ["Crew", "Gate"] {
        let body = json!({"name": name, "kind": "walkie", "access": "open"});
        ids.push(make_channel(addr, &ann, body).await);
    }
    let (crew, gate) = (ids[0], ids[1]);
    let mut a = Client::connect(addr, &ann, "").await;
    let mut b = Client::connect(addr, &bob, "").await;
    for ch in [crew, gate] {
        a.send(json!({"t": "join", "channel": ch})).await;
        a.wait("joined").await;
    }
    b.send(json!({"t": "join", "channel": gate})).await;
    b.wait("joined").await;
    a.send(json!({"t": "talk", "on": true, "all": true})).await;
    while a.wait("talking").await["on"] != true {}
    loop {
        let t = b.wait("talkers").await;
        if t["channel"].as_u64() == Some(gate) && names(&t, "ann") {
            // A site user's lasting key: their name.
            let ann = t["talkers"]
                .as_array()
                .unwrap()
                .iter()
                .find(|x| x["name"] == "ann");
            assert_eq!(ann.unwrap()["key"], "ann", "{t}");
            break;
        }
    }
    a.send(json!({"t": "leave", "channel": gate})).await;
    a.wait("left").await;
    loop {
        let t = b.wait("talkers").await;
        if t["channel"].as_u64() == Some(gate) && !names(&t, "ann") {
            break;
        }
    }
}

/// An all-caller who leaves a recorded channel while talking: that channel's recording
/// ends there, the others go on (it kept getting the talk's frames).
#[tokio::test(flavor = "multi_thread")]
async fn an_all_callers_recording_of_a_channel_left_ends_there() {
    let (addr, v) = server().await;
    let ann = login(addr, "ann").await;
    let mut ids = Vec::new();
    for name in ["Crew", "Gate"] {
        let body = json!({"name": name, "kind": "walkie", "access": "open", "record": true});
        ids.push(make_channel(addr, &ann, body).await);
    }
    let (crew, gate) = (ids[0], ids[1]);
    let mut a = Client::connect(addr, &ann, "").await;
    for ch in [crew, gate] {
        a.send(json!({"t": "join", "channel": ch})).await;
        a.wait("joined").await;
    }
    a.send(json!({"t": "talk", "on": true, "all": true})).await;
    while a.wait("talking").await["on"] != true {}
    for i in 0..2u8 {
        a.talk_frame(&[0xF8, i]).await;
    }
    a.send(json!({"t": "leave", "channel": gate})).await;
    a.wait("left").await;
    for i in 2..5u8 {
        a.talk_frame(&[0xF8, i]).await;
    }
    a.send(json!({"t": "talk", "on": false})).await;
    while a.wait("talking").await["on"] != false {}
    // (Indexed once their files are written.)
    let frames_in = |ch: u64| -> Option<u32> {
        let list = v.hub.store.transmissions_since(0, 100, |_| true).unwrap();
        list.iter()
            .find(|t| t.from == "ann" && t.channel == Some(ch as u32))
            .map(|t| t.frames)
    };
    let end = tokio::time::Instant::now() + Duration::from_secs(5);
    while (frames_in(crew).is_none() || frames_in(gate).is_none())
        && tokio::time::Instant::now() < end
    {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(frames_in(gate), Some(2), "Gate's recording");
    assert_eq!(frames_in(crew), Some(5), "Crew's recording");
}

/// An all-call doesn't reach a channel the dispatcher joins during it (it has neither
/// that channel's floor nor its recording nor its talker list); the next all-call does
#[tokio::test(flavor = "multi_thread")]
async fn an_all_call_does_not_reach_a_channel_joined_during_it() {
    let (addr, _v) = server().await;
    let ann = login(addr, "ann").await;
    let dan = login(addr, "dan").await;
    let mut ids = Vec::new();
    for name in ["Crew", "Gate"] {
        let body = json!({"name": name, "kind": "walkie", "access": "open"});
        ids.push(make_channel(addr, &ann, body).await);
    }
    let (crew, gate) = (ids[0], ids[1]);
    let mut a = Client::connect(addr, &ann, "").await;
    let mut d = Client::connect(addr, &dan, "").await;
    a.send(json!({"t": "join", "channel": crew})).await;
    a.wait("joined").await;
    d.send(json!({"t": "join", "channel": gate})).await;
    d.wait("joined").await;
    a.send(json!({"t": "talk", "on": true, "all": true})).await;
    while a.wait("talking").await["on"] != true {}
    a.send(json!({"t": "join", "channel": gate})).await;
    a.wait("joined").await;
    loop {
        let t = a.wait("talkers").await;
        if t["channel"].as_u64() == Some(gate) {
            assert!(!names(&t, "ann"), "{t}");
            break;
        }
    }
    for i in 0..5u8 {
        a.talk_frame(&[0xF8, i]).await;
    }
    // (Everything sent was handled: a ping's answer comes after the last frame.)
    a.send(json!({"t": "ping"})).await;
    a.wait("pong").await;
    let end = tokio::time::Instant::now() + Duration::from_millis(500);
    while tokio::time::Instant::now() < end {
        if let Some(m) = d.next(1).await {
            d.held.push(m);
        }
    }
    assert!(
        d.frames.is_empty(),
        "{} frames reached Gate",
        d.frames.len()
    );
    // The next all-call reaches it.
    a.send(json!({"t": "talk", "on": false})).await;
    while a.wait("talking").await["on"] != false {}
    a.send(json!({"t": "talk", "on": true, "all": true})).await;
    while a.wait("talking").await["on"] != true {}
    a.talk_frame(&[0xF8, 9]).await;
    d.frames(1).await;
}

/// Channel names with `/`, `+` or `#` (MQTT topic levels) are refused.
#[tokio::test(flavor = "multi_thread")]
async fn channel_names_fit_a_topic() {
    let (addr, _v) = server().await;
    let ann = login(addr, "ann").await;
    for name in ["a/b", "x+", "#all"] {
        let body = json!({"name": name, "kind": "walkie", "access": "open"});
        let (st, _, v) = http(addr, "POST", "/voice/api/channels", &ann, &body).await;
        assert_eq!(st, 400, "{name}: {v}");
        assert!(v["error"].as_str().unwrap().contains("/, + or #"), "{v}");
    }
}

/// A change of a channel that leaves fields out keeps them; one of another kind starts as
/// a new channel does.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_of_a_channel_keeps_what_it_leaves_out() {
    let (addr, _v) = server().await;
    let ann = login(addr, "ann").await;
    let post = |body: Value| {
        let ann = ann.clone();
        async move {
            let (st, _, c) = http(addr, "POST", "/voice/api/channels", &ann, &body).await;
            assert_eq!(st, 200, "{c}");
            c
        }
    };
    let c = post(
        json!({"name": "Dock", "kind": "walkie", "half_duplex": true, "limit_s": 20,
        "access": "auth", "allow": [{"role": "driver", "talk": true}], "record": false,
        "description": "The dock", "as_source": true, "talk_source": "PA"}),
    )
    .await;
    let same =
        post(json!({"id": c["id"], "name": "Dock 2", "kind": "walkie", "access": "auth"})).await;
    let mut want = c.clone();
    want["name"] = json!("Dock 2");
    assert_eq!(same, want);
    // Given, they change; taken off with null.
    let now = post(
        json!({"id": c["id"], "name": "Dock 2", "kind": "walkie", "access": "auth",
        "allow": null, "record": true, "talk_source": null, "half_duplex": false}),
    )
    .await;
    assert_eq!((&now["allow"], &now["record"]), (&json!([]), &json!(true)));
    assert_eq!(now["half_duplex"], false);
    assert!(now["talk_source"].is_null(), "{now}");
    assert_eq!(
        (&now["limit_s"], &now["as_source"]),
        (&json!(20), &json!(true))
    );
}

/// A talkback channel: members talk but don't hear each other; an administrator who
/// joined does. Made through the API it is an IDN source and not recorded.
#[tokio::test(flavor = "multi_thread")]
async fn talkback_channels_reach_only_listeners() {
    let (addr, _v) = server().await;
    let ann = login(addr, "ann").await;
    let bob = login(addr, "bob").await;
    let dan = login(addr, "dan").await;
    let (st, _, c) = http(
        addr,
        "POST",
        "/voice/api/channels",
        &ann,
        &json!({"name": "Phones", "kind": "walkie", "access": "open", "talkback": true}),
    )
    .await;
    assert_eq!(st, 200, "{c}");
    assert_eq!(
        (&c["talkback"], &c["as_source"], &c["record"]),
        (&json!(true), &json!(true), &json!(false))
    );
    let phones = c["id"].as_u64().unwrap();
    // Not on a half-duplex channel.
    let (st, _, _) = http(
        addr,
        "POST",
        "/voice/api/channels",
        &ann,
        &json!({"name": "Radio", "kind": "walkie", "half_duplex": true, "access": "open", "talkback": true}),
    )
    .await;
    assert_eq!(st, 400);
    let mut a = Client::connect(addr, &ann, "").await;
    let mut b = Client::connect(addr, &bob, "").await;
    let mut d = Client::connect(addr, &dan, "").await;
    for c in [&mut a, &mut b, &mut d] {
        c.send(json!({"t": "join", "channel": phones})).await;
        c.wait("joined").await;
    }
    // Two talk at once (full duplex).
    for c in [&mut b, &mut d] {
        c.send(json!({"t": "talk", "on": true, "channel": phones}))
            .await;
        while c.wait("talking").await["on"] != true {}
    }
    b.talk_frame(&[0xF8, 1]).await;
    d.talk_frame(&[0xF8, 2]).await;
    a.frames(2).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let _ = b.next(1).await;
    let _ = d.next(1).await;
    assert!(b.frames.is_empty() && d.frames.is_empty());
}

/// A talkback channel's program listener (its `voice-out`, §V.10) hears every member
/// talking; recorded, members get neither `missed` entries nor replays of each other's
/// talk, while administrators and the talker do (§V.4).
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn talkback_reaches_its_program_and_keeps_recordings_from_members() {
    use std::os::unix::fs::PermissionsExt as _;
    // A stand-in for idn-codec: writes the program's kind and token, then waits.
    let dir = idn_common::testing::TempDir::new("voice-talkback");
    let said = dir.join("said");
    let exe = dir.join("idn-codec");
    std::fs::write(
        &exe,
        format!(
            "#!/bin/sh\necho \"$1 $IDN_VOICE_FEED_TOKEN\" >> '{}'\nexec sleep 30\n",
            said.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut cfg = VoiceConfig::new(dir.join("voice"));
    cfg.codec = Some(exe);
    cfg.feed_url = Some("ws://127.0.0.1:9/voice/ws".into());
    let v = Voice::start(cfg, Arc::new(TestHost)).unwrap();
    let app = axum::Router::new().nest("/voice", v.router());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(l, app.into_make_service_with_connect_info::<SocketAddr>())
            .await
            .unwrap();
    });
    let ann = login(addr, "ann").await;
    let bob = login(addr, "bob").await;
    let dan = login(addr, "dan").await;
    let phones = make_channel(
        addr,
        &ann,
        json!({"name": "Phones", "kind": "walkie", "access": "open", "talkback": true, "record": true}),
    )
    .await;
    // The channel's voice-out, with the token it was started with.
    let mut token = None;
    for _ in 0..100 {
        token = std::fs::read_to_string(&said).ok().and_then(|t| {
            t.lines()
                .find_map(|l| l.strip_prefix("voice-out ").map(str::to_owned))
        });
        if token.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let token = token.expect("voice-out started");
    let mut out = Client::connect(addr, "", &format!("?feed={token}")).await;
    let mut a = Client::connect(addr, &ann, "").await;
    let mut b = Client::connect(addr, &bob, "").await;
    let mut d = Client::connect(addr, &dan, "").await;
    for c in [&mut a, &mut b, &mut d] {
        c.send(json!({"t": "join", "channel": phones})).await;
        c.wait("joined").await;
    }
    for c in [&mut b, &mut d] {
        c.send(json!({"t": "talk", "on": true, "channel": phones}))
            .await;
        while c.wait("talking").await["on"] != true {}
    }
    b.talk_frame(&[0xF8, 1]).await;
    d.talk_frame(&[0xF8, 2]).await;
    out.frames(2).await;
    let talkers: std::collections::BTreeSet<u64> = out
        .frames
        .iter()
        .map(|f| u32::from_le_bytes(f[1..5].try_into().unwrap()) as u64)
        .collect();
    assert_eq!(talkers, [b.sid, d.sid].into());
    a.frames(2).await;
    for c in [&mut b, &mut d] {
        c.send(json!({"t": "talk", "on": false})).await;
        while c.wait("talking").await["on"] != false {}
    }

    // Both recorded: the administrator's `missed` lists them (once indexed).
    let mut list = Vec::new();
    for _ in 0..50 {
        a.send(json!({"t": "missed", "since_ms": 0})).await;
        list = a.wait("missed").await["transmissions"]
            .as_array()
            .unwrap()
            .clone();
        if list.len() >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let bobs = list
        .iter()
        .find(|t| t["from"] == "bob")
        .expect("bob's talk recorded")["id"]
        .clone();
    assert!(list.iter().any(|t| t["from"] == "dan"));
    // Dan, a member: not in his `missed`, and refused its replay.
    d.send(json!({"t": "missed", "since_ms": 0})).await;
    let m = d.wait("missed").await;
    assert!(
        m["transmissions"].as_array().unwrap().is_empty(),
        "a member's missed: {m}"
    );
    d.send(json!({"t": "replay", "id": bobs})).await;
    assert_eq!(d.wait("error").await["what"], "replay");
    // Bob may hear his own; the administrator any.
    b.send(json!({"t": "replay", "id": bobs})).await;
    b.wait("replay_end").await;
    a.send(json!({"t": "replay", "id": bobs})).await;
    a.wait("replay_end").await;
}

/// A host that knows one site token for Voice, and one key of the site's program, until
/// they are withdrawn.
#[derive(Default)]
struct TokenHost {
    withdrawn: std::sync::atomic::AtomicBool,
}

impl Host for TokenHost {
    fn session_user(&self, h: &axum::http::HeaderMap) -> Option<User> {
        if self.is_program(h) {
            return Some(User {
                name: "api".into(),
                roles: vec!["admin".into()],
                admin: true,
            });
        }
        TestHost.session_user(h)
    }
    fn is_program(&self, h: &axum::http::HeaderMap) -> bool {
        idn_web::bearer(h) == Some("program-key")
            && !self.withdrawn.load(std::sync::atomic::Ordering::Relaxed)
    }
    fn login(
        &self,
        name: &str,
        password: &str,
        from: std::net::IpAddr,
    ) -> Result<User, idn_voice::LoginRefused> {
        TestHost.login(name, password, from)
    }
    fn users(&self) -> Vec<User> {
        users()
    }
    fn audit(&self, _: &str, _: &str, _: Value) {}
    fn site_token(&self, token: &str) -> Option<User> {
        (token == "idn1.bob" && !self.withdrawn.load(std::sync::atomic::Ordering::Relaxed))
            .then(|| users().into_iter().find(|u| u.name == "bob"))
            .flatten()
    }
}

/// A Site Manager site token signs a WebSocket in as its user; withdrawn, the session
/// ends at the next check. Another token is refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_site_token_signs_in_until_withdrawn() {
    let host = Arc::new(TokenHost::default());
    let (addr, v) = server_with(host.clone()).await;
    let token_request = || {
        let mut req = format!("ws://{addr}/voice/ws")
            .into_client_request()
            .unwrap();
        req.headers_mut()
            .insert("Authorization", "Bearer idn1.bob".parse().unwrap());
        req
    };
    // As a handset's credential: not over plain HTTP (the token in the clear) unless the
    // site allows it.
    assert!(
        tokio_tungstenite::connect_async(token_request())
            .await
            .is_err()
    );
    let mut s = v.hub.settings();
    s.plain_handsets = true;
    v.hub.put_settings(s).unwrap();
    let mut b = Client::open(token_request()).await;
    assert_eq!(b.hello["me"]["name"], "bob");
    assert_eq!(b.hello["me"]["user"], true);
    let mut bad = format!("ws://{addr}/voice/ws")
        .into_client_request()
        .unwrap();
    bad.headers_mut()
        .insert("Authorization", "Bearer idn1.other".parse().unwrap());
    assert!(tokio_tungstenite::connect_async(bad).await.is_err());
    host.withdrawn
        .store(true, std::sync::atomic::Ordering::Relaxed);
    // (Sessions are followed every 5 s.)
    let bye = within(&mut b, "bye", 12).await;
    assert_eq!(bye["why"], "your sign-in token expired or was withdrawn");
}

/// The site program's key signs a WebSocket in; withdrawn (or changed), the session ends
/// at the next check. (it kept its administrator's rights until it
/// disconnected.)
#[tokio::test(flavor = "multi_thread")]
async fn a_program_s_key_is_followed_until_withdrawn() {
    let host = Arc::new(TokenHost::default());
    let (addr, _v) = server_with(host.clone()).await;
    let mut req = format!("ws://{addr}/voice/ws")
        .into_client_request()
        .unwrap();
    req.headers_mut()
        .insert("Authorization", "Bearer program-key".parse().unwrap());
    let mut p = Client::open(req).await;
    assert_eq!(p.hello["me"]["name"], "api");
    host.withdrawn
        .store(true, std::sync::atomic::Ordering::Relaxed);
    // (Sessions are followed every 5 s.)
    let bye = within(&mut p, "bye", 12).await;
    assert_eq!(
        bye["why"],
        "the site's key for programs changed or was withdrawn"
    );
}

/// The latency mode: told in `hello` (frame size, the jitter start) and, changed, to
/// the sessions on at once.
#[tokio::test(flavor = "multi_thread")]
async fn the_latency_mode_is_told_to_clients() {
    let (addr, _v) = server().await;
    let ann = login(addr, "ann").await;
    make_channel(
        addr,
        &ann,
        json!({"name": "Crew", "kind": "walkie", "access": "open"}),
    )
    .await;
    let mut a = Client::connect(addr, &ann, "").await;
    assert_eq!(
        (&a.hello["latency"], &a.hello["frame_ms"]),
        (&json!("standard"), &json!(20))
    );
    assert_eq!(a.hello["channels"][0]["jitter_start_ms"], 200);
    let (st, _, s) = http(
        addr,
        "POST",
        "/voice/api/settings",
        &ann,
        &json!({"latency": "low", "low_jitter_start_ms": 30}),
    )
    .await;
    assert_eq!(st, 200, "{s}");
    let m = a.wait("settings").await;
    assert_eq!((&m["latency"], &m["frame_ms"]), (&json!("low"), &json!(10)));
    assert_eq!(m["link"]["jitter_start_ms"], 30);
    let ch = a.wait("channels").await;
    assert_eq!(ch["channels"][0]["jitter_start_ms"], 30);
    let b = Client::connect(addr, &ann, "").await;
    assert_eq!(b.hello["frame_ms"], 10);
    let (st, _, _) = http(
        addr,
        "POST",
        "/voice/api/settings",
        &ann,
        &json!({"latency": "fastest"}),
    )
    .await;
    assert_eq!(st, 400);
}

/// A channel's own jitter maximum below the site's start (or its own start above the
/// site's maximum): clients are told a maximum no lower than the start.
#[tokio::test(flavor = "multi_thread")]
async fn a_channel_s_jitter_maximum_is_never_below_its_start() {
    let (addr, _v) = server().await;
    let ann = login(addr, "ann").await;
    for (name, own) in [
        ("Low max", json!({"jitter_max_ms": 50})),
        ("High start", json!({"jitter_start_ms": 5000})),
    ] {
        let mut body = json!({"name": name, "kind": "walkie", "access": "open"});
        for (k, v) in own.as_object().unwrap() {
            body[k] = v.clone();
        }
        make_channel(addr, &ann, body).await;
    }
    let a = Client::connect(addr, &ann, "").await;
    let list = a.hello["channels"].as_array().unwrap();
    assert_eq!(list.len(), 2);
    for c in list {
        let (start, max) = (&c["jitter_start_ms"], &c["jitter_max_ms"]);
        assert!(start.as_u64().unwrap() <= max.as_u64().unwrap(), "{c}");
    }
}

/// Settings changed by an administrator: the answer's status.
async fn set(addr: SocketAddr, admin: &str, body: Value) -> u16 {
    http(addr, "POST", "/voice/api/settings", admin, &body)
        .await
        .0
}

/// A `dispatch` entry with an unknown field, or naming nobody, is refused and nothing
/// is stored.
#[tokio::test(flavor = "multi_thread")]
async fn a_dispatch_entry_must_name_someone() {
    let (addr, _v) = server().await;
    let ann = login(addr, "ann").await;
    for (entry, said) in [
        (json!({"person": "x"}), "person"),
        (json!({"role": "desk", "tlak": false}), "tlak"),
        (json!({}), "a user or a role"),
        (json!({"talk": true}), "a user or a role"),
        (json!({"user": " "}), "a user or a role"),
    ] {
        let body = json!({"dispatch": [{"role": "operator"}, entry]});
        let (st, _, r) = http(addr, "POST", "/voice/api/settings", &ann, &body).await;
        assert_eq!((st, &r["code"]), (400, &json!("bad_request")), "{r}");
        assert!(r["error"].as_str().unwrap().contains(said), "{r}");
    }
    let (_, _, r) = http(addr, "GET", "/voice/api/settings", &ann, &json!({})).await;
    assert_eq!(r["settings"]["dispatch"], json!([]), "{r}");
}

/// The site's channels end at its `max_channels`, those there already kept and changed.
#[tokio::test(flavor = "multi_thread")]
async fn a_site_has_as_many_channels_as_its_setting_says() {
    let (addr, _v) = server().await;
    let ann = login(addr, "ann").await;
    let channel = |name: &str| json!({"name": name, "kind": "walkie", "access": "open"});
    assert_eq!(set(addr, &ann, json!({"max_channels": 2})).await, 200);
    let a = make_channel(addr, &ann, channel("A")).await;
    make_channel(addr, &ann, channel("B")).await;
    let (st, _, r) = http(addr, "POST", "/voice/api/channels", &ann, &channel("C")).await;
    assert_eq!(st, 400);
    assert!(
        r["error"]
            .as_str()
            .unwrap()
            .starts_with("2 channels at most")
    );
    // Set lower than there are: they stay, and may be changed.
    assert_eq!(set(addr, &ann, json!({"max_channels": 1})).await, 200);
    let mut changed = channel("A2");
    changed["id"] = json!(a);
    let (st, _, r) = http(addr, "POST", "/voice/api/channels", &ann, &changed).await;
    assert_eq!(st, 200, "{r}");
    assert_eq!(set(addr, &ann, json!({"max_channels": 3})).await, 200);
    make_channel(addr, &ann, channel("C")).await;
    for bad in [0, 2001] {
        assert_eq!(set(addr, &ann, json!({"max_channels": bad})).await, 400);
    }
}

/// Dispatchers take a half-duplex floor from each other unless the site's
/// `dispatch_waits_for_dispatch` is on: then the second gets `busy`, and an all-call goes
/// on without that channel. Anyone else's floor is taken either way.
#[tokio::test(flavor = "multi_thread")]
async fn a_dispatcher_waits_for_another_where_the_site_says_so() {
    let (addr, _v) = server().await;
    let ann = login(addr, "ann").await;
    let bob = login(addr, "bob").await;
    let dan = login(addr, "dan").await;
    let operators = json!({"dispatch": [{"role": "operator"}]});
    assert_eq!(set(addr, &ann, operators).await, 200);
    let gate = make_channel(
        addr,
        &ann,
        json!({"name": "Gate", "kind": "walkie", "half_duplex": true, "limit_s": 0, "access": "open"}),
    )
    .await;
    let crew = make_channel(
        addr,
        &ann,
        json!({"name": "Crew", "kind": "walkie", "access": "open"}),
    )
    .await;
    let mut a = Client::connect(addr, &ann, "").await;
    let mut b = Client::connect(addr, &bob, "").await;
    let mut d = Client::connect(addr, &dan, "").await;
    for c in [&mut a, &mut b, &mut d] {
        c.send(json!({"t": "join", "channel": gate})).await;
        c.wait("joined").await;
    }
    let to_gate = json!({"t": "talk", "on": true, "channel": gate});
    let all = json!({"t": "talk", "on": true, "all": true});
    let off = json!({"t": "talk", "on": false});
    // Off (the default): bob takes the floor from ann.
    a.send(to_gate.clone()).await;
    while a.wait("talking").await["on"] != true {}
    b.send(to_gate.clone()).await;
    while b.wait("talking").await["on"] != true {}
    assert_eq!(a.wait("taken").await["by"], "bob");
    b.send(off.clone()).await;
    while b.wait("talking").await["on"] != false {}

    // On: bob waits for ann, in the channel and in an all-call into it alone.
    let waits = json!({"dispatch_waits_for_dispatch": true});
    assert_eq!(set(addr, &ann, waits).await, 200);
    a.send(to_gate.clone()).await;
    while a.wait("talking").await["on"] != true {}
    for talk in [&to_gate, &all] {
        b.send(talk.clone()).await;
        let busy = b.wait("busy").await;
        assert_eq!(busy["by"], "ann");
        assert_eq!(busy["channel"].as_u64(), Some(gate));
    }
    // With another channel to talk in, the all-call goes there and leaves Gate out.
    b.send(json!({"t": "join", "channel": crew})).await;
    b.wait("joined").await;
    b.send(all.clone()).await;
    let on = loop {
        let m = b.wait("talking").await;
        if m["on"] == true {
            break m;
        }
    };
    assert_eq!(on["left_out"], json!([{"channel": gate, "by": "ann"}]));
    // Ann was not cut off, and Gate's sound is hers alone.
    b.talk_frame(&[0xF8, 1]).await;
    a.talk_frame(&[0xF8, 2]).await;
    d.frames(1).await;
    assert!(
        d.frames
            .iter()
            .all(|f| u64::from(u32::from_le_bytes(f[1..5].try_into().unwrap())) == a.sid)
    );
    a.send(json!({"t": "ping"})).await;
    a.wait("pong").await;
    assert!(a.held.iter().all(|m| m["t"] != "taken"));
    for c in [&mut a, &mut b] {
        c.send(off.clone()).await;
        while c.wait("talking").await["on"] != false {}
    }

    // Dan is no dispatcher: his floor is taken still, by an all-call too.
    for talk in [&to_gate, &all] {
        d.send(to_gate.clone()).await;
        while d.wait("talking").await["on"] != true {}
        b.send(talk.clone()).await;
        let on = loop {
            let m = b.wait("talking").await;
            if m["on"] == true {
                break m;
            }
        };
        assert!(on.get("left_out").is_none());
        assert_eq!(d.wait("taken").await["by"], "bob");
        b.send(off.clone()).await;
        while b.wait("talking").await["on"] != false {}
    }
}

/// The test host with bob's account removed when a test says so.
#[derive(Default)]
struct RemovingHost(std::sync::atomic::AtomicBool);

impl Host for RemovingHost {
    fn session_user(&self, _: &axum::http::HeaderMap) -> Option<User> {
        None
    }
    fn login(
        &self,
        name: &str,
        password: &str,
        ip: std::net::IpAddr,
    ) -> Result<User, idn_voice::LoginRefused> {
        TestHost.login(name, password, ip)
    }
    fn users(&self) -> Vec<User> {
        let gone = self.0.load(std::sync::atomic::Ordering::Relaxed);
        users()
            .into_iter()
            .filter(|u| !gone || u.name != "bob")
            .collect()
    }
    fn audit(&self, _: &str, _: &str, _: Value) {}
}

/// `path` opened as a browser does (no header of the page's), with `extra` header lines:
/// its status and the whole `Set-Cookie`.
async fn opened(addr: SocketAddr, path: &str, extra: &str) -> (u16, String) {
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    let req = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\n{extra}Connection: close\r\n\r\n");
    s.write_all(req.as_bytes()).await.unwrap();
    let mut out = Vec::new();
    s.read_to_end(&mut out).await.unwrap();
    let text = String::from_utf8_lossy(&out).into_owned();
    let status = text.split(' ').nth(1).unwrap().parse().unwrap();
    let set = text.lines().find_map(|l| {
        let (k, v) = l.split_once(": ")?;
        k.eq_ignore_ascii_case("set-cookie").then(|| v.to_owned())
    });
    (status, set.unwrap_or_default())
}

/// A console link signs its user in once, whoever opens it; only an administrator makes
/// one; it is no use once the user is removed. Its cookie works inside another site's page
/// only over HTTPS.
#[tokio::test(flavor = "multi_thread")]
async fn a_console_link_signs_in_once() {
    let host = Arc::new(RemovingHost::default());
    let (addr, _v) = server_with(host.clone()).await;
    let ann = login(addr, "ann").await;
    let bob = login(addr, "bob").await;
    let make = async |cookie: &str, user: &str| {
        let body = json!({"user": user});
        http(addr, "POST", "/voice/api/links", cookie, &body).await
    };
    assert_eq!(make(&bob, "bob").await.0, 403);
    assert_eq!(make("", "bob").await.0, 401);
    assert_eq!(make(&ann, "zed").await.0, 400);
    let link = async || {
        let (st, _, l) = make(&ann, "bob").await;
        assert_eq!(st, 200, "{l}");
        assert_eq!(l["expires_s"], 300);
        l["path"].as_str().unwrap().to_owned()
    };
    let path = link().await;
    let (st, set) = opened(addr, &path, "").await;
    assert_eq!(st, 200);
    assert!(set.contains("; SameSite=Strict"), "{set}");
    assert!(!set.contains("; Secure"), "{set}");
    let cookie = set.split(';').next().unwrap();
    let (_, _, me) = http(addr, "GET", "/voice/api/me", cookie, &json!({})).await;
    assert_eq!(me["name"], "bob");
    assert_eq!(me["admin"], false);
    // Used: nobody signs in with it again.
    assert_eq!(opened(addr, &path, "").await, (403, String::new()));

    let (st, set) = opened(addr, &link().await, "X-Forwarded-Proto: https\r\n").await;
    assert_eq!(st, 200);
    assert!(set.contains("; SameSite=None"), "{set}");
    assert!(set.contains("; Secure"), "{set}");

    let path = link().await;
    host.0.store(true, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(opened(addr, &path, "").await, (403, String::new()));
}

/// Everything sent so far by `c` is answered once this returns; what it was told
/// meanwhile is in `held`.
async fn settled(c: &mut Client) {
    c.send(json!({"t": "ping"})).await;
    c.wait("pong").await;
}

/// A guest reaches no one but through a channel: no call, talk or message to a person, no
/// list of the site's people nor who is on, no settings kept.
#[tokio::test(flavor = "multi_thread")]
async fn a_guest_reaches_no_person() {
    let (addr, _v) = server().await;
    let (ann, bob) = (login(addr, "ann").await, login(addr, "bob").await);
    let mut b = Client::connect(addr, &bob, "").await;
    let mut g = Client::connect(addr, "", "?guest=Visitor").await;
    for (ask, why) in [
        (json!({"t": "call", "user": "bob"}), "guests can't call"),
        (
            json!({"t": "talk", "on": true, "user": "bob"}),
            "guests can't talk to a person",
        ),
        (
            json!({"t": "message", "user": "bob", "text": "hello"}),
            "guests can't message a person",
        ),
        (json!({"t": "users"}), "sign in to see the site's people"),
        (
            json!({"t": "settings", "settings": {"instant_from": "never"}}),
            "guests have no settings",
        ),
    ] {
        g.send(ask.clone()).await;
        let e = g.wait("error").await;
        assert_eq!((&e["what"], &e["error"]), (&ask["t"], &json!(why)));
    }
    // Someone comes on: bob is told, the guest isn't.
    let _a = Client::connect(addr, &ann, "").await;
    while !b.wait("presence").await["users"]
        .to_string()
        .contains("ann")
    {}
    settled(&mut g).await;
    settled(&mut b).await;
    let of = |c: &Client, t: &str| c.held.iter().any(|m| m["t"] == t);
    assert!(!of(&g, "presence") && !of(&g, "users"), "{:?}", g.held);
    for t in ["ring", "instant", "message"] {
        assert!(!of(&b, t), "{t}: {:?}", b.held);
    }
}

/// Bob and dan in an open channel that isn't recorded: its number and both.
async fn two_in_a_channel(addr: SocketAddr) -> (u64, Client, Client) {
    let ann = login(addr, "ann").await;
    let body = json!({"name": "Crew", "kind": "walkie", "access": "open", "record": false});
    let crew = make_channel(addr, &ann, body).await;
    let mut b = Client::connect(addr, &login(addr, "bob").await, "").await;
    let mut d = Client::connect(addr, &login(addr, "dan").await, "").await;
    for c in [&mut b, &mut d] {
        c.send(json!({"t": "join", "channel": crew})).await;
        c.wait("joined").await;
    }
    (crew, b, d)
}

/// A session sends 30 messages and starts 120 talks a minute at most; another's aren't
/// held back by it.
#[tokio::test(flavor = "multi_thread")]
async fn messages_and_talk_starts_are_limited() {
    let (addr, _v) = server().await;
    let (crew, mut b, mut d) = two_in_a_channel(addr).await;
    let message = json!({"t": "message", "channel": crew, "text": "hello"});
    let talk = json!({"t": "talk", "on": true, "channel": crew});
    for (what, ask, most) in [("message", message, 30), ("talk", talk, 120)] {
        for _ in 0..most {
            b.send(ask.clone()).await;
        }
        settled(&mut b).await;
        let refused = b.held.iter().find(|m| m["t"] == "error");
        assert_eq!(refused, None, "{what}: within the limit");
        b.send(ask.clone()).await;
        let e = b.wait("error").await;
        assert_eq!((&e["what"], &e["code"]), (&json!(what), &json!("too_many")));
        b.send(json!({"t": "talk", "on": false})).await;
        settled(&mut b).await;
        d.send(ask).await;
        settled(&mut d).await;
        let refused = d.held.iter().find(|m| m["t"] == "error");
        assert_eq!(refused, None, "{what}: another session's");
    }
}

/// A sound packet larger than any may be is dropped; the talk goes on.
#[tokio::test(flavor = "multi_thread")]
async fn a_sound_packet_too_large_reaches_nobody() {
    let (addr, _v) = server().await;
    let (crew, mut b, mut d) = two_in_a_channel(addr).await;
    b.send(json!({"t": "talk", "on": true, "channel": crew}))
        .await;
    while b.wait("talking").await["on"] != true {}
    b.talk_frame(&[0xF8; idn_voice::hub::MAX_PACKET + 1]).await;
    b.talk_frame(&[0xF8, 7, 7]).await;
    settled(&mut b).await;
    d.frames(1).await;
    settled(&mut d).await;
    assert_eq!(d.frames.len(), 1);
    assert!(d.frames[0].ends_with(&[0xF8, 7, 7]));
    assert!(d.frames[0].len() < 100, "{}", d.frames[0].len());
}

/// Signing out ends the login itself, not only the browser's cookie: the cookie kept by
/// somebody opens nothing any more. Another login of the same user goes on.
#[tokio::test(flavor = "multi_thread")]
async fn signing_out_ends_the_login() {
    let (addr, _v) = server().await;
    let (here, there) = (login(addr, "bob").await, login(addr, "bob").await);
    let (st, set, _) = http(addr, "POST", "/voice/api/logout", &here, &json!({})).await;
    assert_eq!(st, 200);
    // (The browser's cookie emptied.)
    assert!(set.ends_with('='), "{set}");
    let (_, _, me) = http(addr, "GET", "/voice/api/me", &here, &json!({})).await;
    assert_eq!(me["name"], Value::Null);
    let (_, _, me) = http(addr, "GET", "/voice/api/me", &there, &json!({})).await;
    assert_eq!(me["name"], "bob");
}
