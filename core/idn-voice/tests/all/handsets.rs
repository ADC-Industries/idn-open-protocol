//! Handsets and drivers (idn-voice.md §V.13) end to end: enrolment with a code (once,
//! within its time, wrong ones throttled), a credential given at once to the site's
//! program, signing in with it (never an administrator), revoking it, the site's program
//! putting a driver on a live handset (an Auth channel granted) and taking them off,
//! SOS to dispatch and its acknowledgement, a dropped link resumed with its token and the
//! sound that came meanwhile, a talk that goes quiet ending.

use crate::voice::{Client, login, make_channel};
use idn_common::sync::LockOk as _;
use idn_voice::{Host, User, Voice, VoiceConfig};
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

/// What Voice told its Site Manager: audit entries and MQTT publications.
#[derive(Default)]
pub(crate) struct Told {
    audit: Mutex<Vec<(String, String, Value)>>,
    published: Mutex<Vec<(String, Value)>>,
    /// Whether a loopback peer is a trusted proxy (the Site Manager's tunnel).
    trust_proxy: std::sync::atomic::AtomicBool,
}

struct RecHost(Arc<Told>);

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
            name: "cy".into(),
            roles: vec!["operator".into()],
            admin: false,
        },
    ]
}

/// The site program's Bearer token here (as the Site Manager's API key): user `api`, who is no
/// site account.
pub(crate) const API_KEY: &str = "test-api-key";

impl Host for RecHost {
    fn session_user(&self, h: &axum::http::HeaderMap) -> Option<User> {
        self.is_program(h).then(|| User {
            name: "api".into(),
            roles: vec!["admin".into()],
            admin: true,
        })
    }
    fn is_program(&self, h: &axum::http::HeaderMap) -> bool {
        idn_web::bearer(h) == Some(API_KEY)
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
    fn audit(&self, who: &str, action: &str, detail: Value) {
        self.0
            .audit
            .lock_ok()
            .push((who.into(), action.into(), detail));
    }
    fn trusted_proxy(&self, peer: std::net::IpAddr) -> bool {
        peer.is_loopback()
            && self
                .0
                .trust_proxy
                .load(std::sync::atomic::Ordering::Relaxed)
    }
    fn publish(&self, topic: &str, body: &Value, _: bool) {
        self.0
            .published
            .lock_ok()
            .push((topic.into(), body.clone()));
    }
}

pub(crate) async fn server() -> (SocketAddr, Voice, Arc<Told>) {
    let dir = idn_common::testing::TempDir::new("voice-handsets");
    let mut cfg = VoiceConfig::new(dir.to_path_buf());
    cfg.cert_sha256 = None;
    cfg.urls = vec![];
    let told = Arc::new(Told::default());
    let v = Voice::start(cfg, Arc::new(RecHost(told.clone()))).unwrap();
    // (These tests speak plain HTTP on loopback; handsets_need_https checks the default.)
    let mut s = v.hub.settings();
    s.plain_handsets = true;
    v.hub.put_settings(s).unwrap();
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
    (addr, v, told)
}

/// An HTTP/1.1 request with these headers (and X-IDN-Voice): (status, body).
pub(crate) async fn call(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &Value,
) -> (u16, Value) {
    call_text(addr, method, path, headers, &body.to_string()).await
}

/// [`call`] with the body's text as it is given.
async fn call_text(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    b: &str,
) -> (u16, Value) {
    let extra: String = headers
        .iter()
        .map(|(k, v)| format!("{k}: {v}\r\n"))
        .collect();
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nX-IDN-Voice: 1\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{b}",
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
    (
        status,
        serde_json::from_str(body.trim()).unwrap_or(Value::Null),
    )
}

fn request(
    addr: SocketAddr,
    credential: &str,
    query: &str,
) -> tokio_tungstenite::tungstenite::handshake::client::Request {
    let mut req = format!("ws://{addr}/voice/ws{query}")
        .into_client_request()
        .unwrap();
    req.headers_mut().insert(
        "Authorization",
        format!("Bearer {credential}").parse().unwrap(),
    );
    req
}

/// A handset's connection with its credential.
pub(crate) async fn handset(addr: SocketAddr, credential: &str, query: &str) -> Client {
    Client::open(request(addr, credential, query)).await
}

/// A handset made with its credential at once (the site's program provisioning it).
pub(crate) async fn provision(addr: SocketAddr, admin: &str, name: &str) -> (String, String) {
    let (st, r) = call(
        addr,
        "POST",
        "/voice/api/handsets",
        &[("Cookie", admin)],
        &json!({"name": name, "issue": "credential"}),
    )
    .await;
    assert_eq!(st, 200, "{r}");
    (
        r["handset"]["id"].as_str().unwrap().to_owned(),
        r["credential"].as_str().unwrap().to_owned(),
    )
}

/// Waits for what Voice publishes on `topic` with `event`.
pub(crate) async fn published(told: &Told, topic: &str, event: &str) -> Value {
    for _ in 0..60 {
        if let Some((_, v)) = told
            .published
            .lock_ok()
            .iter()
            .find(|(t, v)| t == topic && v["event"] == event)
        {
            return v.clone();
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("nothing published on {topic} for {event}");
}

/// What Voice audited for `action` (the first record), waited for a while: the hub's
/// host writes records on a thread of its own.
async fn audited(told: &Told, action: &str) -> Option<(String, Value)> {
    for _ in 0..60 {
        let found = told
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

#[tokio::test(flavor = "multi_thread")]
async fn enrolment_codes_work_once_within_their_time_and_wrong_ones_are_throttled() {
    let (addr, v, told) = server().await;
    let ann = login(addr, "ann").await;
    let bob = login(addr, "bob").await;
    // Administrators only.
    let (st, _) = call(
        addr,
        "POST",
        "/voice/api/handsets",
        &[("Cookie", &bob)],
        &json!({"name": "Truck 12"}),
    )
    .await;
    assert_eq!(st, 403);
    let (st, r) = call(
        addr,
        "POST",
        "/voice/api/handsets",
        &[("Cookie", &ann)],
        &json!({"name": "Truck 12"}),
    )
    .await;
    assert_eq!(st, 200, "{r}");
    let code = r["code"].as_str().unwrap().to_owned();
    assert_eq!(code.len(), 11, "ten characters and a dash: {code}");
    assert!(
        r["link"]
            .as_str()
            .unwrap()
            .contains("/voice/api/enrol?code=")
    );
    assert!(r["qr"].as_str().unwrap().starts_with("<svg"));
    // A name is unique.
    let (st, _) = call(
        addr,
        "POST",
        "/voice/api/handsets",
        &[("Cookie", &ann)],
        &json!({"name": "truck 12"}),
    )
    .await;
    assert_eq!(st, 400);

    // Enrolled with the code as typed (lower case, no dash).
    let typed = code.replace('-', "").to_lowercase();
    let (st, e) = call(
        addr,
        "POST",
        "/voice/api/enrol",
        &[],
        &json!({"code": typed, "device": "Inrico B01 / Android 9"}),
    )
    .await;
    assert_eq!(st, 200, "{e}");
    let cred = e["credential"].as_str().unwrap();
    assert!(cred.starts_with("idnv1."));
    assert_eq!(e["handset"]["name"], "Truck 12");
    assert_eq!(e["urls"][0], format!("http://{addr}/voice"));
    assert!(e["cert_sha256"].is_null());
    assert!(audited(&told, "voice.handset.enrol").await.is_some());
    // The credential is kept as a hash only.
    let stored = v.hub.handset_find("Truck 12").unwrap();
    assert!(!stored.secret_sha256.contains(cred) && stored.secret_sha256.len() == 64);
    assert_eq!(stored.device, "Inrico B01 / Android 9");

    // Once only (1), and not past its time (2).
    let (st, _) = call(
        addr,
        "POST",
        "/voice/api/enrol",
        &[],
        &json!({"code": code}),
    )
    .await;
    assert_eq!(st, 403);
    v.hub.handset_add("Truck 9").unwrap();
    let (_, old) = v.hub.handset_code("Truck 9", Duration::ZERO).unwrap();
    let (st, _) = call(addr, "POST", "/voice/api/enrol", &[], &json!({"code": old})).await;
    assert_eq!(st, 403);
    // Three more wrong (five a minute): the next is refused before it is checked.
    for _ in 0..3 {
        let (st, _) = call(
            addr,
            "POST",
            "/voice/api/enrol",
            &[],
            &json!({"code": "AAAAA-AAAAA"}),
        )
        .await;
        assert_eq!(st, 403);
    }
    let (_, good) = v
        .hub
        .handset_code("Truck 9", Duration::from_secs(60))
        .unwrap();
    let (st, _) = call(
        addr,
        "POST",
        "/voice/api/enrol",
        &[],
        &json!({"code": good}),
    )
    .await;
    assert_eq!(st, 429);

    // The list: enrolled or not, never a hash.
    let (st, list) = call(
        addr,
        "GET",
        "/voice/api/handsets",
        &[("Cookie", &ann)],
        &json!({}),
    )
    .await;
    assert_eq!(st, 200);
    let list = list.as_array().unwrap();
    assert_eq!(list.len(), 2);
    assert!(!list.iter().any(|h| h.to_string().contains("sha256")));
    let t12 = list.iter().find(|h| h["name"] == "Truck 12").unwrap();
    assert_eq!(t12["enrolled"], true);
    assert_eq!(t12["connected"], 0);
}

/// Behind the Site Manager's tunnel an enrolment is audited with the client's address,
/// the one its tries are counted by, not the tunnel's.
#[tokio::test(flavor = "multi_thread")]
async fn enrolment_is_audited_with_the_clients_address() {
    let (addr, v, told) = server().await;
    told.trust_proxy
        .store(true, std::sync::atomic::Ordering::Relaxed);
    v.hub.handset_add("Truck 3").unwrap();
    let (_, code) = v
        .hub
        .handset_code("Truck 3", Duration::from_secs(60))
        .unwrap();
    let (st, e) = call(
        addr,
        "POST",
        "/voice/api/enrol",
        &[("X-Forwarded-For", "203.0.113.7")],
        &json!({"code": code}),
    )
    .await;
    assert_eq!(st, 200, "{e}");
    let (_, d) = audited(&told, "voice.handset.enrol")
        .await
        .expect("no enrolment audited");
    assert_eq!(d["address"], "203.0.113.7");
}

/// A handset's secrets never cross plain HTTP from a connection that isn't the Site
/// Manager's trusted proxy (a plant network: its HTTPS port instead), not
/// even one that says `X-Forwarded-Proto: https`.
#[tokio::test(flavor = "multi_thread")]
async fn handsets_need_https() {
    let (addr, v, _told) = server().await;
    let ann = login(addr, "ann").await;
    let (_, cred) = provision(addr, &ann, "Truck 1").await;
    let (_, code) = v
        .hub
        .handset_code("Truck 1", Duration::from_secs(60))
        .unwrap();
    let mut s = v.hub.settings();
    s.plain_handsets = false;
    v.hub.put_settings(s).unwrap();
    let (st, e) = call(
        addr,
        "POST",
        "/voice/api/handsets",
        &[("Cookie", &ann), ("X-Forwarded-Proto", "https")],
        &json!({"name": "Truck 2", "issue": "credential"}),
    )
    .await;
    assert_eq!(st, 403, "{e}");
    assert_eq!(e["ok"], false, "the one error format: {e}");
    assert!(e["error"].as_str().unwrap().contains("HTTPS"));
    let (st, _) = call(
        addr,
        "POST",
        "/voice/api/enrol",
        &[],
        &json!({"code": code}),
    )
    .await;
    assert_eq!(st, 403);
    let bearer = format!("Bearer {cred}");
    let (st, _) = call(
        addr,
        "GET",
        "/voice/api/me",
        &[("Authorization", &bearer)],
        &json!({}),
    )
    .await;
    assert_eq!(st, 403);
    assert!(
        tokio_tungstenite::connect_async(request(addr, &cred, ""))
            .await
            .is_err()
    );
    // A code is no secret of the handset's: still made.
    let (st, _) = call(
        addr,
        "POST",
        "/voice/api/handsets",
        &[("Cookie", &ann)],
        &json!({"name": "Truck 3"}),
    )
    .await;
    assert_eq!(st, 200);
}

/// Provisioning with `url` (VOICE-CLIENT.md §10): the address given comes first in `urls`;
/// without it, the address the request came by. A `url` that can't be one is ignored.
#[tokio::test(flavor = "multi_thread")]
async fn provisioning_puts_the_url_given_first() {
    let (addr, _v, _told) = server().await;
    let ann = login(addr, "ann").await;
    let ask = |body: Value| {
        let ann = ann.clone();
        async move {
            let (st, r) = call(
                addr,
                "POST",
                "/voice/api/handsets",
                &[("Cookie", &ann)],
                &body,
            )
            .await;
            assert_eq!(st, 200, "{r}");
            r
        }
    };
    let r = ask(json!({"name": "Truck 30", "issue": "credential",
        "url": "https://voice.example.org:29203/voice/"}))
    .await;
    assert_eq!(r["urls"][0], "https://voice.example.org:29203/voice", "{r}");
    let r = ask(json!({"name": "Truck 31", "issue": "credential"})).await;
    let first = r["urls"][0].as_str().unwrap().to_owned();
    assert!(first.contains(&addr.port().to_string()), "{r}");
    // One that can't be an address is refused, and no handset is made.
    for (path, body) in [
        (
            "handsets",
            json!({"name": "Truck 32", "issue": "credential", "url": "not an address"}),
        ),
        (
            "handsets",
            json!({"name": "Truck 32", "url": "voice.example.org/voice"}),
        ),
        ("handsets/Truck%2031/code", json!({"url": "https://a b/"})),
    ] {
        let to = format!("/voice/api/{path}");
        let (st, r) = call(addr, "POST", &to, &[("Cookie", &ann)], &body).await;
        assert_eq!(st, 400, "{r}");
        assert!(r["error"].as_str().unwrap().starts_with("url:"), "{r}");
    }
    let none = json!({});
    let (_, r) = call(
        addr,
        "GET",
        "/voice/api/handsets",
        &[("Cookie", &ann)],
        &none,
    )
    .await;
    assert_eq!(r.as_array().unwrap().len(), 2, "{r}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_handset_signs_in_with_its_credential_is_never_admin_and_revoking_ends_it() {
    let (addr, _v, told) = server().await;
    let ann = login(addr, "ann").await;
    let (id, cred) = provision(addr, &ann, "Truck 7").await;
    let bearer = format!("Bearer {cred}");

    let mut h = handset(addr, &cred, "").await;
    let me = &h.hello["me"];
    assert_eq!(me["name"], "Handset Truck 7");
    assert_eq!(me["admin"], false);
    assert_eq!(me["handset"]["name"], "Truck 7");
    assert_eq!(me["roles"], json!(["handset"]));
    assert!(h.hello.get("media").is_none());
    assert!(h.hello["resume"].as_str().is_some_and(|t| t.len() > 20));
    assert_eq!(h.hello["link"]["ping_s"], 10);
    assert_eq!(h.hello["link"]["jitter_start_ms"], 200);

    // Never an administrator, whatever it asks.
    let (st, _) = call(
        addr,
        "GET",
        "/voice/api/handsets",
        &[("Authorization", &bearer)],
        &json!({}),
    )
    .await;
    assert_eq!(st, 401);
    let (st, _) = call(
        addr,
        "POST",
        "/voice/api/channels",
        &[("Authorization", &bearer)],
        &json!({"name": "X", "kind": "walkie", "access": "open"}),
    )
    .await;
    assert_eq!(st, 401);
    let (st, m) = call(
        addr,
        "GET",
        "/voice/api/me",
        &[("Authorization", &bearer)],
        &json!({}),
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(m["handset"]["id"], id.as_str());
    assert_eq!(m["admin"], false);

    // A credential that isn't one: refused.
    let wrong = format!("{}x", &cred[..cred.len() - 1]);
    assert!(
        tokio_tungstenite::connect_async(request(addr, &wrong, ""))
            .await
            .is_err()
    );

    // Revoked: its live session ends at once, and it can't come back.
    let (st, _) = call(
        addr,
        "POST",
        &format!("/voice/api/handsets/{id}/revoke"),
        &[("Cookie", &ann)],
        &json!({}),
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(h.wait("bye").await["why"], "this handset was revoked");
    assert!(
        tokio_tungstenite::connect_async(request(addr, &cred, ""))
            .await
            .is_err()
    );
    assert!(audited(&told, "voice.handset.revoke").await.is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_sites_program_puts_a_driver_on_a_live_handset_and_takes_them_off() {
    let (addr, v, told) = server().await;
    let ann = login(addr, "ann").await;
    let bob = login(addr, "bob").await;
    let dispatch = make_channel(
        addr,
        &ann,
        json!({"name": "Dispatch", "kind": "walkie", "access": "auth", "allow": [{"role": "dispatcher"}]}),
    )
    .await;
    let secret = make_channel(
        addr,
        &ann,
        json!({"name": "Secret", "kind": "walkie", "access": "password", "password": "abc"}),
    )
    .await;
    let yard = make_channel(
        addr,
        &ann,
        json!({"name": "Yard", "kind": "walkie", "access": "open"}),
    )
    .await;
    let (_, cred) = provision(addr, &ann, "Truck 12").await;
    let mut h = handset(addr, &cred, "").await;
    let mut a = Client::connect(addr, &ann, "").await;
    a.send(json!({"t": "join", "channel": dispatch})).await;
    a.wait("joined").await;

    // The dispatch system (an administrator here) puts Dan on Truck 12.
    let (st, r) = call(
        addr,
        "POST",
        "/voice/api/driver",
        &[("Cookie", &ann)],
        &json!({"handset": "Truck 12", "driver": {
            "id": "D1042", "name": "Dan Smith", "roles": ["driver"],
            "channels": ["Dispatch", "secret", "Yard", "Nowhere"],
        }}),
    )
    .await;
    assert_eq!(st, 200, "{r}");
    assert_eq!(r["past_gates"], json!(["Dispatch", "Secret"]));
    assert_eq!(r["unknown_channels"], json!(["Nowhere"]));
    // At once: a fresh hello as Dan, the assigned channels joined past their gates.
    let hello = h.wait("hello").await;
    assert_eq!(hello["me"]["name"], "Dan Smith");
    assert_eq!(hello["me"]["driver"]["id"], "D1042");
    assert_eq!(hello["me"]["key"], "driver:D1042");
    assert_eq!(hello["me"]["admin"], false);
    let mut joined = Vec::new();
    for _ in 0..3 {
        joined.push(h.wait("joined").await["channel"].as_u64().unwrap());
    }
    joined.sort();
    assert_eq!(joined, vec![dispatch, secret, yard]);
    let (_, d) = audited(&told, "voice.driver.assign").await.unwrap();
    assert_eq!(d["past_gates"], json!(["Dispatch", "Secret"]));
    // The gate stays for everyone else.
    let mut b = Client::connect(addr, &bob, "").await;
    b.send(json!({"t": "join", "channel": dispatch})).await;
    assert_eq!(
        b.wait("error").await["error"],
        "not allowed in this channel"
    );

    // What Dan says is his, from Truck 12: messages and recordings.
    h.send(json!({"t": "message", "channel": dispatch, "text": "at the plant"}))
        .await;
    let m = a.wait("message").await;
    assert_eq!(m["message"]["from"], "Dan Smith");
    assert_eq!(m["message"]["handset"], "Truck 12");
    h.send(json!({"t": "talk", "on": true, "channel": dispatch}))
        .await;
    while h.wait("talking").await["on"] != true {}
    h.talk_frame(&[0xF8, 1, 2]).await;
    a.frames(1).await;
    h.send(json!({"t": "talk", "on": false})).await;
    while h.wait("talking").await["on"] != false {}
    a.send(json!({"t": "missed", "since_ms": 0})).await;
    let missed = a.wait("missed").await;
    let t = &missed["transmissions"][0];
    assert_eq!(t["from"], "Dan Smith");
    assert_eq!(t["handset"], "Truck 12");
    // Presence shows the handset and its driver.
    let on = v.hub.status();
    assert_eq!(on["handsets"][0]["driver"]["name"], "Dan Smith");

    // Off shift: back to "Handset Truck 12", out of the channels.
    let (st, r) = call(
        addr,
        "POST",
        "/voice/api/driver",
        &[("Cookie", &ann)],
        &json!({"handset": "Truck 12", "driver": null}),
    )
    .await;
    assert_eq!(st, 200, "{r}");
    // Every channel the assignment put it in, the Open one too.
    let mut left = Vec::new();
    for _ in 0..3 {
        let l = h.wait("left").await;
        assert_eq!(l["why"], "driver changed");
        left.push(l["channel"].as_u64().unwrap());
    }
    left.sort();
    assert_eq!(left, vec![dispatch, secret, yard]);
    let hello = h.wait("hello").await;
    assert_eq!(hello["me"]["name"], "Handset Truck 12");
    assert!(hello["me"]["driver"].is_null());
    assert!(audited(&told, "voice.driver.clear").await.is_some());
}

/// A driver assigned again without a channel keeps only what their roles allow there: in
/// an Auth channel that lets them listen only, their talk ends and none starts; assigned
/// it again, they talk there again.
#[tokio::test(flavor = "multi_thread")]
async fn a_channel_taken_from_an_assignment_keeps_only_what_the_roles_allow() {
    let (addr, v, _told) = server().await;
    let ann = login(addr, "ann").await;
    let stage = make_channel(
        addr,
        &ann,
        json!({"name": "Stage", "kind": "walkie", "access": "auth", "allow": [{"role": "crew", "talk": false}]}),
    )
    .await;
    let (_, cred) = provision(addr, &ann, "Truck 20").await;
    let mut h = handset(addr, &cred, "").await;
    let dan = |channels: Value| {
        serde_json::from_value(
            json!({"id": "D20", "name": "Dan", "roles": ["crew"], "channels": channels}),
        )
        .ok()
    };
    v.hub
        .assign_driver("Truck 20", dan(json!(["Stage"])), "test")
        .unwrap();
    h.wait("hello").await;
    let j = h.wait("joined").await;
    assert_eq!(j["channel"].as_u64(), Some(stage));
    assert_eq!(j["may_talk"], true);
    h.send(json!({"t": "talk", "on": true, "channel": stage}))
        .await;
    while h.wait("talking").await["on"] != true {}

    // Stage no longer assigned: still in it (crew may listen), the talk ended.
    v.hub
        .assign_driver("Truck 20", dan(json!([])), "test")
        .unwrap();
    let t = h.wait("talking").await;
    assert_eq!(t["on"], false, "{t}");
    assert_eq!(t["why"], "driver changed");
    h.send(json!({"t": "talk", "on": true, "channel": stage}))
        .await;
    assert_eq!(
        h.wait("error").await["error"],
        "you can't talk in this channel"
    );
    assert!(h.held.iter().all(|m| m["t"] != "left"));

    // Assigned it again: talk there again.
    v.hub
        .assign_driver("Truck 20", dan(json!(["Stage"])), "test")
        .unwrap();
    h.send(json!({"t": "talk", "on": true, "channel": stage}))
        .await;
    while h.wait("talking").await["on"] != true {}
}

#[tokio::test(flavor = "multi_thread")]
async fn sos_reaches_dispatch_once_until_acknowledged() {
    let (addr, _v, told) = server().await;
    let ann = login(addr, "ann").await;
    let bob = login(addr, "bob").await;
    let (_, cred) = provision(addr, &ann, "Truck 3").await;
    let mut a = Client::connect(addr, &ann, "").await;
    let mut b = Client::connect(addr, &bob, "").await;
    let mut h = handset(addr, &cred, "").await;

    // Not from a site user: only a handset, or a person the program signed in.
    b.send(json!({"t": "sos"})).await;
    assert_eq!(b.wait("error").await["what"], "sos");

    h.send(
        json!({"t": "sos", "position": {"lat": 53.35, "lon": -6.26}, "text": "slid off the road"}),
    )
    .await;
    let id = h.wait("sos_sent").await["id"].as_u64().unwrap();
    let s = a.wait("sos").await;
    assert_eq!(s["sos"]["id"].as_u64(), Some(id));
    assert_eq!(s["sos"]["handset"]["name"], "Truck 3");
    assert!(s["sos"]["person"].is_null());
    assert_eq!(s["sos"]["position"]["lat"], 53.35);
    // Pressed again at once: the same alert, not sent to dispatch again.
    h.send(json!({"t": "sos"})).await;
    assert_eq!(h.wait("sos_sent").await["id"].as_u64(), Some(id));
    a.send(json!({"t": "ping"})).await;
    a.wait("pong").await;
    assert!(a.held.iter().all(|m| m["t"] != "sos"));
    // Not dispatch: can't acknowledge it.
    b.send(json!({"t": "sos_ack", "id": id})).await;
    assert_eq!(b.wait("error").await["what"], "sos_ack");
    h.send(json!({"t": "sos_ack", "id": id})).await;
    assert_eq!(h.wait("error").await["what"], "sos_ack");
    // Dispatch acknowledges: the handset is told.
    a.send(json!({"t": "sos_ack", "id": id})).await;
    assert_eq!(h.wait("sos_ack").await["by"], "ann");
    a.wait("sos_ack").await;
    let ev = published(&told, "events", "sos").await;
    assert_eq!(ev["handset"]["name"], "Truck 3");
    assert_eq!(published(&told, "events", "sos_ack").await["by"], "ann");
    assert!(audited(&told, "voice.sos").await.is_some());
    assert_eq!(audited(&told, "voice.sos.ack").await.unwrap().0, "ann");

    // Over HTTP the body is optional: an empty one counts as none, a broken one doesn't.
    h.send(json!({"t": "sos"})).await;
    let id = h.wait("sos_sent").await["id"].as_u64().unwrap();
    let ack = format!("/voice/api/sos/{id}/ack");
    let admin = [("Cookie", ann.as_str())];
    let (st, r) = call_text(addr, "POST", &ack, &admin, "{").await;
    assert_eq!((st, &r["code"]), (400, &json!("bad_request")), "{r}");
    // A mistyped field is refused, and the alert stays open (the empty body's ack is next).
    let (st, r) = call_text(addr, "POST", &ack, &admin, r#"{"byy": "x"}"#).await;
    assert_eq!((st, &r["code"]), (400, &json!("bad_request")), "{r}");
    assert!(r["error"].as_str().unwrap().contains("byy"), "{r}");
    let (st, r) = call_text(addr, "POST", &ack, &admin, "").await;
    assert_eq!(st, 200, "{r}");
    assert_eq!(h.wait("sos_ack").await["by"], "ann");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_handset_resumes_with_its_token_and_hears_what_came_meanwhile() {
    let (addr, _v, _told) = server().await;
    let ann = login(addr, "ann").await;
    let bob = login(addr, "bob").await;
    let crew = make_channel(
        addr,
        &ann,
        json!({"name": "Crew", "kind": "walkie", "access": "open"}),
    )
    .await;
    let (_, cred) = provision(addr, &ann, "Truck 5").await;
    let mut b = Client::connect(addr, &bob, "").await;
    b.send(json!({"t": "join", "channel": crew})).await;
    b.wait("joined").await;
    let mut h = handset(addr, &cred, "").await;
    let token = h.hello["resume"].as_str().unwrap().to_owned();
    h.send(json!({"t": "join", "channel": crew})).await;
    h.wait("joined").await;

    // The link goes (no close): the session waits, shown "reconnecting", still a member.
    drop(h);
    loop {
        let p = b.wait("presence").await;
        if p["handsets"][0]["state"] == "reconnecting" {
            break;
        }
    }
    // Bob talks meanwhile: kept for the handset.
    b.send(json!({"t": "talk", "on": true, "channel": crew}))
        .await;
    while b.wait("talking").await["on"] != true {}
    for i in 0..3u8 {
        b.talk_frame(&[0xF8, i]).await;
    }
    b.send(json!({"t": "talk", "on": false})).await;
    b.send(json!({"t": "ping"})).await;
    b.wait("pong").await;

    // Back with its token, saying it got bob's first packet (seq 1) before the link went:
    // the same session, no join, the two it didn't get first.
    let have = format!("?resume={token}&have={}:1", b.sid);
    let mut h = handset(addr, &cred, &have).await;
    assert_eq!(h.hello["resumed"], true);
    assert_eq!(h.hello["backlog"], 2);
    assert_eq!(h.hello["joined"][0]["channel"].as_u64(), Some(crew));
    h.frames(2).await;
    assert_eq!(&h.frames[0][13..], &[0xF8, 1]);
    assert_eq!(&h.frames[1][13..], &[0xF8, 2]);
    let fresh = h.hello["resume"].as_str().unwrap().to_owned();
    assert_ne!(fresh, token);

    // Its answer lost too (the link went again): the token it came with still works,
    // until the new one has been used; the connection it left is let go.
    let mut h3 = handset(addr, &cred, &format!("?resume={token}")).await;
    assert_eq!(h3.hello["resumed"], true);
    assert_eq!(h.wait("bye").await["why"], "resumed on another connection");

    // Two of the client's tries resumed with the same token (overlapping reconnects):
    // the token the first's `hello` gave, which the client kept, still works after the
    // second won (a lab check: a fresh session, the held talk under a new talker).
    let mut h4 = handset(addr, &cred, &format!("?resume={fresh}")).await;
    assert_eq!(h4.hello["resumed"], true);
    assert_eq!(h3.wait("bye").await["why"], "resumed on another connection");

    // A token older than the one last used, or a wrong one: a fresh session that takes
    // the other over, its channels joined.
    let mut h2 = handset(addr, &cred, &format!("?resume={token}")).await;
    assert_eq!(h2.hello["resumed"], false);
    assert_eq!(h2.wait("rejoined").await["channels"], json!([crew]));
    h4.wait("bye").await;
    let mut h5 = handset(addr, &cred, "?resume=nope").await;
    assert_eq!(h5.hello["resumed"], false);
    assert_eq!(h5.wait("rejoined").await["channels"], json!([crew]));
    h2.wait("bye").await;
}

/// A driver's name was who they were, so a driver named as a site user got that
/// user's Auth channels, direct messages and calls. Now a handset is its key
/// (`driver:ID`), whatever its name; two drivers of one name are two people.
#[tokio::test(flavor = "multi_thread")]
async fn a_driver_named_as_a_site_user_is_not_them() {
    let (addr, v, _told) = server().await;
    let ann = login(addr, "ann").await;
    let bob = login(addr, "bob").await;
    let ops = make_channel(
        addr,
        &ann,
        json!({"name": "Ops", "kind": "walkie", "access": "auth", "allow": [{"user": "bob"}]}),
    )
    .await;
    let (_, c2) = provision(addr, &ann, "Truck 2").await;
    let (_, c3) = provision(addr, &ann, "Truck 3").await;
    for (truck, id) in [("Truck 2", "D7"), ("Truck 3", "D8")] {
        let d = json!({"id": id, "name": "bob"});
        v.hub
            .assign_driver(truck, serde_json::from_value(d).ok(), "test")
            .unwrap();
    }
    let mut t2 = handset(addr, &c2, "").await;
    let mut t3 = handset(addr, &c3, "").await;
    assert_eq!(t2.hello["me"]["name"], "bob");
    assert_eq!(t2.hello["me"]["key"], "driver:D7");
    // Not on bob's Auth list.
    t2.send(json!({"t": "join", "channel": ops})).await;
    assert_eq!(
        t2.wait("error").await["error"],
        "not allowed in this channel"
    );
    // Ann's message to bob is bob's alone.
    let mut a = Client::connect(addr, &ann, "").await;
    let mut b = Client::connect(addr, &bob, "").await;
    a.send(json!({"t": "message", "user": "bob", "text": "for bob"}))
        .await;
    assert_eq!(b.wait("message").await["message"]["text"], "for bob");
    t2.send(json!({"t": "history", "user": "ann"})).await;
    assert!(
        t2.wait("history").await["messages"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    t2.send(json!({"t": "ping"})).await;
    t2.wait("pong").await;
    assert!(t2.held.iter().all(|m| m["t"] != "message"));
    // A call to one driver rings that driver alone; bob isn't rung.
    a.send(json!({"t": "call", "user": "driver:D8"})).await;
    let ring = t3.wait("ring").await;
    assert_eq!(ring["from"], "ann");
    t2.send(json!({"t": "ping"})).await;
    t2.wait("pong").await;
    b.send(json!({"t": "ping"})).await;
    b.wait("pong").await;
    assert!(t2.held.iter().all(|m| m["t"] != "ring"));
    assert!(b.held.iter().all(|m| m["t"] != "ring"));
    // ... who answers it, and writes back by key.
    t3.send(json!({"t": "answer", "call": ring["call"], "accept": true}))
        .await;
    loop {
        if a.wait("call").await["state"] == "answered" {
            break;
        }
    }
    t3.send(json!({"t": "message", "user": "ann", "text": "on my way"}))
        .await;
    // (Ann's own "for bob" comes back to her first.)
    let m = loop {
        let m = a.wait("message").await;
        if m["message"]["text"] == "on my way" {
            break m;
        }
    };
    assert_eq!(m["message"]["from"], "bob");
    assert_eq!(m["message"]["from_id"], "driver:D8");
    // Presence: bob once (the site user), the drivers by key.
    let p = v.hub.status();
    assert_eq!(p["users"], json!(["ann", "bob"]));
    let keys: Vec<&str> = p["handsets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["key"].as_str().unwrap())
        .collect();
    assert_eq!(keys.len(), 2);
    assert!(keys.contains(&"driver:D7") && keys.contains(&"driver:D8"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_talk_that_goes_quiet_ends_and_frees_the_floor() {
    let (addr, _v, _told) = server().await;
    let ann = login(addr, "ann").await;
    let bob = login(addr, "bob").await;
    // Settings changed one field at a time; the others kept; ranges checked.
    let (st, _) = call(
        addr,
        "POST",
        "/voice/api/settings",
        &[("Cookie", &ann)],
        &json!({"talk_silence_s": 1, "talk_first_s": 1}),
    )
    .await;
    assert_eq!(st, 200);
    let (st, _) = call(
        addr,
        "POST",
        "/voice/api/settings",
        &[("Cookie", &ann)],
        &json!({"store_forward_s": 301}),
    )
    .await;
    assert_eq!(st, 400);
    let (_, s) = call(
        addr,
        "GET",
        "/voice/api/settings",
        &[("Cookie", &ann)],
        &json!({}),
    )
    .await;
    assert_eq!(s["settings"]["keep_days"], 30);
    assert_eq!(s["settings"]["talk_silence_s"], 1);
    assert_eq!(s["settings"]["store_forward_s"], 30);
    // A setting that isn't one: refused by name, not taken in silence.
    let (st, e) = call(
        addr,
        "POST",
        "/voice/api/settings",
        &[("Cookie", &ann)],
        &json!({"talk_silense_s": 1}),
    )
    .await;
    assert_eq!(st, 400);
    assert!(e["error"].as_str().unwrap().contains("talk_silense_s"));

    let gate = make_channel(addr, &ann, json!({"name": "Gate", "kind": "walkie", "half_duplex": true, "limit_s": 0, "access": "open"})).await;
    let mut b = Client::connect(addr, &bob, "").await;
    b.send(json!({"t": "join", "channel": gate})).await;
    b.wait("joined").await;
    b.send(json!({"t": "talk", "on": true, "channel": gate}))
        .await;
    while b.wait("talking").await["on"] != true {}
    b.talk_frame(&[0xF8, 0]).await;
    // Another member is busy while bob holds the floor...
    let cy = login(addr, "cy").await;
    let mut c = Client::connect(addr, &cy, "").await;
    c.send(json!({"t": "join", "channel": gate})).await;
    c.wait("joined").await;
    c.send(json!({"t": "talk", "on": true, "channel": gate}))
        .await;
    assert_eq!(c.wait("busy").await["by"], "bob");
    // ... nothing more from bob: his talk ends within a couple of seconds,
    loop {
        let m = b.wait("talking").await;
        if m["on"] == false {
            assert_eq!(m["why"], "no sound");
            break;
        }
    }
    // ... and the floor is free: cy talks.
    c.send(json!({"t": "talk", "on": true, "channel": gate}))
        .await;
    while c.wait("talking").await["on"] != true {}
}

#[tokio::test(flavor = "multi_thread")]
async fn one_handsets_talk_is_switched_off_in_a_channel_and_on_again() {
    let (addr, _v, told) = server().await;
    let ann = login(addr, "ann").await;
    let stage = make_channel(
        addr,
        &ann,
        json!({"name": "Stage", "kind": "walkie", "access": "auth", "allow": [{"role": "handset", "talk": true}]}),
    )
    .await;
    let (id, cred) = provision(addr, &ann, "Bass").await;
    let mut h = handset(addr, &cred, "").await;
    h.send(json!({"t": "join", "channel": stage})).await;
    assert_eq!(h.wait("joined").await["may_talk"], true);
    h.send(json!({"t": "talk", "on": true, "channel": stage}))
        .await;
    while h.wait("talking").await["on"] != true {}

    // Off: the talk ends at once, the handset stays in the channel, listening.
    let switch = |on: bool| {
        let id = id.clone();
        let ann = ann.clone();
        async move {
            call(
                addr,
                "POST",
                &format!("/voice/api/handsets/{id}/talk"),
                &[("Cookie", &ann)],
                &json!({"channel": stage, "on": on}),
            )
            .await
        }
    };
    let (st, r) = switch(false).await;
    assert_eq!(st, 200, "{r}");
    assert_eq!(r["talk_off"], json!([stage]));
    let t = h.wait("talking").await;
    assert_eq!(
        (&t["on"], &t["why"]),
        (&json!(false), &json!("talk switched off"))
    );
    let c = h.wait("channels").await;
    let mine = |c: &Value| {
        c["channels"]
            .as_array()
            .unwrap()
            .iter()
            .find(|x| x["id"].as_u64() == Some(stage))
            .cloned()
            .unwrap()
    };
    assert_eq!(mine(&c)["may_talk"], false);
    h.send(json!({"t": "talk", "on": true, "channel": stage}))
        .await;
    assert_eq!(
        h.wait("error").await["error"],
        "you can't talk in this channel"
    );
    assert!(h.held.iter().all(|m| m["t"] != "left"));
    assert!(audited(&told, "voice.handset.talk").await.is_some());

    // Kept with the handset: a new session of it listens only there too.
    drop(h);
    let mut h = handset(addr, &cred, "").await;
    assert_eq!(mine(&h.hello)["may_talk"], false, "{}", h.hello);

    // On again: it talks there.
    let (st, r) = switch(true).await;
    assert_eq!(st, 200, "{r}");
    assert_eq!(r["talk_off"], json!([]));
    assert_eq!(mine(&h.wait("channels").await)["may_talk"], true);
    h.send(json!({"t": "join", "channel": stage})).await;
    h.send(json!({"t": "talk", "on": true, "channel": stage}))
        .await;
    while h.wait("talking").await["on"] != true {}

    // Neither a handset nor a channel that isn't there.
    let (st, _) = call(
        addr,
        "POST",
        &format!("/voice/api/handsets/{id}/talk"),
        &[("Cookie", &ann)],
        &json!({"channel": 9999, "on": false}),
    )
    .await;
    assert_eq!(st, 404);
    let (st, _) = call(
        addr,
        "POST",
        "/voice/api/handsets/nobody/talk",
        &[("Cookie", &ann)],
        &json!({"channel": stage, "on": false}),
    )
    .await;
    assert_eq!(st, 404);
}

/// Now, Unix ms.
fn unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

/// `METHOD path body` as `ann` (her session cookie): (status, body).
async fn as_admin(
    addr: SocketAddr,
    ann: &str,
    method: &str,
    path: &str,
    body: Value,
) -> (u16, Value) {
    call(addr, method, path, &[("Cookie", ann)], &body).await
}

/// Handset `id` as the list shows it, if it is there.
async fn listed(addr: SocketAddr, ann: &str, id: &str) -> Option<Value> {
    let (st, list) = as_admin(addr, ann, "GET", "/voice/api/handsets", json!({})).await;
    assert_eq!(st, 200);
    list.as_array()
        .unwrap()
        .iter()
        .find(|h| h["id"] == id)
        .cloned()
}

/// A revoked handset reinstated: the credential it had works again, no new enrolment.
/// Not one that isn't revoked, nor one never enrolled (a new code then).
#[tokio::test(flavor = "multi_thread")]
async fn a_revoked_handset_is_reinstated_with_the_credential_it_had() {
    let (addr, _v, told) = server().await;
    let ann = login(addr, "ann").await;
    let bob = login(addr, "bob").await;
    let (id, cred) = provision(addr, &ann, "Truck 8").await;
    let mut h = handset(addr, &cred, "").await;
    assert_eq!(h.hello["me"]["handset"]["name"], "Truck 8");

    // Revoked: its session ends, and it can't come back.
    let (st, _) = as_admin(
        addr,
        &ann,
        "POST",
        &format!("/voice/api/handsets/{id}/revoke"),
        json!({}),
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(h.wait("bye").await["why"], "this handset was revoked");
    assert!(
        tokio_tungstenite::connect_async(request(addr, &cred, ""))
            .await
            .is_err()
    );

    // Administrators only.
    let reinstate = format!("/voice/api/handsets/{id}/reinstate");
    let (st, _) = as_admin(addr, &bob, "POST", &reinstate, json!({})).await;
    assert_eq!(st, 403);

    // Reinstated: the same credential connects again.
    let (st, r) = as_admin(addr, &ann, "POST", &reinstate, json!({})).await;
    assert_eq!(st, 200, "{r}");
    assert_eq!(
        (&r["revoked"], &r["enrolled"]),
        (&json!(false), &json!(true))
    );
    let (who, d) = audited(&told, "voice.handset.reinstate")
        .await
        .expect("no reinstatement audited");
    assert_eq!((who.as_str(), &d["handset"]), ("ann", &json!(id)));
    let h = handset(addr, &cred, "").await;
    assert_eq!(h.hello["me"]["handset"]["name"], "Truck 8");
    assert_eq!(listed(addr, &ann, &id).await.unwrap()["revoked"], false);

    // Not again: it isn't revoked.
    let (st, r) = as_admin(addr, &ann, "POST", &reinstate, json!({})).await;
    assert_eq!(st, 400, "{r}");
    assert!(
        r["error"].as_str().unwrap().contains("isn't revoked"),
        "{r}"
    );

    // One made with a code and never enrolled has no credential to reinstate.
    let (st, r) = as_admin(
        addr,
        &ann,
        "POST",
        "/voice/api/handsets",
        json!({"name": "Truck 4"}),
    )
    .await;
    assert_eq!(st, 200, "{r}");
    let fresh = r["handset"]["id"].as_str().unwrap().to_owned();
    let (st, _) = as_admin(
        addr,
        &ann,
        "POST",
        &format!("/voice/api/handsets/{fresh}/revoke"),
        json!({}),
    )
    .await;
    assert_eq!(st, 200);
    let (st, r) = as_admin(
        addr,
        &ann,
        "POST",
        &format!("/voice/api/handsets/{fresh}/reinstate"),
        json!({}),
    )
    .await;
    assert_eq!(st, 400, "{r}");
    assert!(r["error"].as_str().unwrap().contains("new code"), "{r}");

    // Nor one that isn't there.
    let (st, _) = as_admin(
        addr,
        &ann,
        "POST",
        "/voice/api/handsets/nobody/reinstate",
        json!({}),
    )
    .await;
    assert_eq!(st, 404);
}

/// An expiry is checked as given, at creation and when changed, and shown.
#[tokio::test(flavor = "multi_thread")]
async fn a_handsets_expiry_is_checked_as_given_and_shown() {
    let (addr, _v, _told) = server().await;
    let ann = login(addr, "ann").await;
    let add = |body: Value| {
        let ann = ann.clone();
        async move { as_admin(addr, &ann, "POST", "/voice/api/handsets", body).await }
    };
    // In the past, or an expiry that does what isn't one: refused.
    let (st, r) = add(json!({"name": "Truck 9", "expires_ms": unix_ms() - 1000})).await;
    assert_eq!(st, 400, "{r}");
    let (st, r) = add(json!({"name": "Truck 9", "at_expiry": "explode"})).await;
    assert_eq!(st, 400, "{r}");
    assert!(listed_named(addr, &ann, "Truck 9").await.is_none());

    // Ahead: kept and shown, the code's answer and the list alike.
    let until = unix_ms() + 3_600_000;
    let (st, r) = add(json!({"name": "Truck 9", "expires_ms": until, "at_expiry": "delete"})).await;
    assert_eq!(st, 200, "{r}");
    assert_eq!(r["handset"]["expires_ms"], until);
    assert_eq!(r["handset"]["at_expiry"], "delete");
    let id = r["handset"]["id"].as_str().unwrap().to_owned();
    let h = listed(addr, &ann, &id).await.unwrap();
    assert_eq!(
        (&h["expires_ms"], &h["at_expiry"]),
        (&json!(until), &json!("delete"))
    );

    // Changed: what isn't a time, one in the past, or an action that isn't one, refused;
    // nothing given, refused.
    let path = format!("/voice/api/handsets/{id}");
    for bad in [
        json!({"expires_ms": "tomorrow"}),
        json!({"expires_ms": unix_ms() - 1000}),
        json!({"at_expiry": "later"}),
        json!({}),
    ] {
        let (st, r) = as_admin(addr, &ann, "PUT", &path, bad.clone()).await;
        assert_eq!(st, 400, "{bad}: {r}");
    }
    // (A refused change changes nothing, the name given with it neither.)
    let (st, _) = as_admin(
        addr,
        &ann,
        "PUT",
        &path,
        json!({"name": "Truck 10", "expires_ms": unix_ms() - 1000}),
    )
    .await;
    assert_eq!(st, 400);
    assert_eq!(listed(addr, &ann, &id).await.unwrap()["name"], "Truck 9");

    // Moved, and what it does changed: the name kept where none is given.
    let later = until + 60_000;
    let (st, r) = as_admin(
        addr,
        &ann,
        "PUT",
        &path,
        json!({"expires_ms": later, "at_expiry": "revoke"}),
    )
    .await;
    assert_eq!(st, 200, "{r}");
    assert_eq!(
        (&r["name"], &r["expires_ms"], &r["at_expiry"]),
        (&json!("Truck 9"), &json!(later), &json!("revoke"))
    );
    // Cleared.
    let (st, r) = as_admin(addr, &ann, "PUT", &path, json!({"expires_ms": null})).await;
    assert_eq!(st, 200, "{r}");
    assert!(r["expires_ms"].is_null(), "{r}");
    // A rename alone still works as before.
    let (st, r) = as_admin(addr, &ann, "PUT", &path, json!({"name": "Truck 10"})).await;
    assert_eq!(st, 200, "{r}");
    assert_eq!(r["name"], "Truck 10");
}

/// Handset `name` as the list shows it, if it is there.
async fn listed_named(addr: SocketAddr, ann: &str, name: &str) -> Option<Value> {
    let (_, list) = as_admin(addr, ann, "GET", "/voice/api/handsets", json!({})).await;
    list.as_array()
        .unwrap()
        .iter()
        .find(|h| h["name"] == name)
        .cloned()
}

/// At its expiry a handset is revoked (`revoke`, the default): its live session ends, it
/// is listed revoked, its credential refused; it can't be reinstated until its expiry is
/// cleared or moved. One whose expiry is cleared in time is kept.
#[tokio::test(flavor = "multi_thread")]
async fn a_handset_past_its_expiry_is_revoked_unless_it_was_cleared() {
    let (addr, _v, told) = server().await;
    let ann = login(addr, "ann").await;
    let (id, cred) = provision(addr, &ann, "Truck 5").await;
    let (kept, kept_cred) = provision(addr, &ann, "Truck 2").await;
    let mut h = handset(addr, &cred, "").await;

    let soon = unix_ms() + 1500;
    for k in [&id, &kept] {
        let (st, r) = as_admin(
            addr,
            &ann,
            "PUT",
            &format!("/voice/api/handsets/{k}"),
            json!({"expires_ms": soon}),
        )
        .await;
        assert_eq!(st, 200, "{r}");
        assert_eq!(
            (&r["expires_ms"], &r["at_expiry"]),
            (&json!(soon), &json!("revoke"))
        );
    }
    assert!(audited(&told, "voice.handset.expiry").await.is_some());
    let (st, r) = as_admin(
        addr,
        &ann,
        "PUT",
        &format!("/voice/api/handsets/{kept}"),
        json!({"expires_ms": null}),
    )
    .await;
    assert_eq!(st, 200, "{r}");

    // Past it: the session ends, the handset is listed revoked, its credential refused.
    assert_eq!(h.wait("bye").await["why"], "this handset expired");
    let l = listed(addr, &ann, &id)
        .await
        .expect("an expired handset is kept");
    assert_eq!(l["revoked"], true);
    assert!(
        tokio_tungstenite::connect_async(request(addr, &cred, ""))
            .await
            .is_err()
    );
    let (who, d) = audited(&told, "voice.handset.expired")
        .await
        .expect("no expiry audited");
    assert_eq!(
        (who.as_str(), &d["handset"], &d["action"]),
        ("voice", &json!(id), &json!("revoke"))
    );

    // The one cleared in time is kept, and connects.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let k = listed(addr, &ann, &kept).await.unwrap();
    assert_eq!(
        (&k["revoked"], &k["expires_ms"]),
        (&json!(false), &Value::Null)
    );
    let k = handset(addr, &kept_cred, "").await;
    assert_eq!(k.hello["me"]["handset"]["name"], "Truck 2");

    // Not reinstated while its expiry has passed; once cleared, it is.
    let reinstate = format!("/voice/api/handsets/{id}/reinstate");
    let (st, r) = as_admin(addr, &ann, "POST", &reinstate, json!({})).await;
    assert_eq!(st, 400, "{r}");
    assert!(r["error"].as_str().unwrap().contains("expiry"), "{r}");
    let (st, _) = as_admin(
        addr,
        &ann,
        "PUT",
        &format!("/voice/api/handsets/{id}"),
        json!({"expires_ms": null}),
    )
    .await;
    assert_eq!(st, 200);
    let (st, r) = as_admin(addr, &ann, "POST", &reinstate, json!({})).await;
    assert_eq!(st, 200, "{r}");
    let h = handset(addr, &cred, "").await;
    assert_eq!(h.hello["me"]["handset"]["name"], "Truck 5");
}

/// At its expiry a handset made to be deleted is removed: its live session ends and it
/// is gone from the list.
#[tokio::test(flavor = "multi_thread")]
async fn a_handset_past_its_expiry_is_deleted_where_it_says_so() {
    let (addr, v, told) = server().await;
    let ann = login(addr, "ann").await;
    let (id, cred) = provision(addr, &ann, "Truck 6").await;
    let mut h = handset(addr, &cred, "").await;
    let (st, r) = as_admin(
        addr,
        &ann,
        "PUT",
        &format!("/voice/api/handsets/{id}"),
        json!({"expires_ms": unix_ms() + 1000, "at_expiry": "delete"}),
    )
    .await;
    assert_eq!(st, 200, "{r}");
    assert_eq!(h.wait("bye").await["why"], "this handset expired");
    assert!(v.hub.handset_find(&id).is_none());
    assert!(listed(addr, &ann, &id).await.is_none());
    assert!(
        tokio_tungstenite::connect_async(request(addr, &cred, ""))
            .await
            .is_err()
    );
    let (_, d) = audited(&told, "voice.handset.expired")
        .await
        .expect("no expiry audited");
    assert_eq!(
        (&d["handset"], &d["action"]),
        (&json!(id), &json!("delete"))
    );
}

/// Wrong sign-ins are counted by the client's own address, given by the trusted proxy in
/// front: five in a minute and the right password is refused there too, while another
/// client behind the same proxy signs in.
#[tokio::test(flavor = "multi_thread")]
async fn wrong_sign_ins_count_by_the_clients_address() {
    let (addr, _v, told) = server().await;
    told.trust_proxy
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let sign_in = async |from: &str, password: &str| {
        let body = json!({"user": "bob", "password": password});
        let headers = [("X-Forwarded-For", from)];
        call(addr, "POST", "/voice/api/login", &headers, &body)
            .await
            .0
    };
    for _ in 0..5 {
        assert_eq!(sign_in("203.0.113.7", "nope").await, 403);
    }
    assert_eq!(sign_in("203.0.113.7", "pw-bob").await, 429);
    assert_eq!(sign_in("203.0.113.8", "pw-bob").await, 200);
}

/// A guest's connection behind the trusted proxy, from `from`.
async fn guest_from(addr: SocketAddr, from: &str) -> Client {
    let mut req = format!("ws://{addr}/voice/ws?guest=Visitor")
        .into_client_request()
        .unwrap();
    req.headers_mut()
        .insert("X-Forwarded-For", from.parse().unwrap());
    Client::open(req).await
}

/// A channel's password is guessed five times a minute from one address, twenty from all
/// together: past that the right one is refused too.
#[tokio::test(flavor = "multi_thread")]
async fn wrong_channel_passwords_are_limited() {
    let (addr, _v, told) = server().await;
    told.trust_proxy
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let ann = login(addr, "ann").await;
    let mut locked = Vec::new();
    for name in ["Locked A", "Locked B"] {
        let body = json!({"name": name, "kind": "walkie",
            "access": "password", "password": "open sesame"});
        locked.push(make_channel(addr, &ann, body).await);
    }
    // The code of a refused join; none: let in.
    let join = async |c: &mut Client, channel: u64, password: &str| {
        c.send(json!({"t": "join", "channel": channel, "password": password}))
            .await;
        loop {
            let m = c.next(20).await.expect("no answer to the join");
            if m["t"] == "joined" {
                return None;
            }
            if m["t"] == "error" {
                assert_eq!(m["channel"], channel, "{m}");
                return Some(m["code"].as_str().unwrap().to_owned());
            }
        }
    };
    let wrong = Some("code_wrong".to_owned());
    let too_many = Some("too_many".to_owned());
    // One address: its own five, whichever connection.
    for _ in 0..5 {
        let mut g = guest_from(addr, "203.0.113.1").await;
        assert_eq!(join(&mut g, locked[0], "nope").await, wrong);
    }
    let mut g = guest_from(addr, "203.0.113.1").await;
    assert_eq!(join(&mut g, locked[0], "open sesame").await, too_many);
    let mut other = guest_from(addr, "203.0.113.2").await;
    assert_eq!(join(&mut other, locked[0], "open sesame").await, None);
    // Twenty over four addresses: a fifth is refused at its first.
    for n in 11..15 {
        let mut g = guest_from(addr, &format!("203.0.113.{n}")).await;
        for _ in 0..5 {
            assert_eq!(join(&mut g, locked[1], "nope").await, wrong);
        }
    }
    let mut fifth = guest_from(addr, "203.0.113.15").await;
    assert_eq!(join(&mut fifth, locked[1], "open sesame").await, too_many);
}
