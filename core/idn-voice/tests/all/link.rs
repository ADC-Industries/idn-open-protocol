//! Voice over IDN's link (idn-voice.md §V.14) end to end: a handset's QUIC connection to
//! Voice's link listener, the certificate pinned from its provisioning answer; signing in
//! with its credential, hello, a channel joined, sound both ways; a wrong credential, a
//! first frame that isn't `auth`, a frame too long and the site's `link` off refused (and
//! its open sessions ended); a dropped connection resumed over QUIC with `have`; a
//! WebSocket session moved to QUIC; the site's program kept signed in; two listeners'
//! offers.

use crate::handsets::{API_KEY, call, handset, server};
use crate::voice::{Client, http, login, make_channel};
use idn_open_protocol::link::LinkConfig;
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

/// Accepts the server's certificate by its SHA-256 alone, as a handset does (§V.13.2).
#[derive(Debug)]
struct Pin {
    sha256: String,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl rustls::client::danger::ServerCertVerifier for Pin {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        _: &[rustls::pki_types::CertificateDer<'_>],
        _: &rustls::pki_types::ServerName<'_>,
        _: &[u8],
        _: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        if idn_open_protocol::hash::sha256_hex(end_entity.as_ref()) == self.sha256 {
            Ok(rustls::client::danger::ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General(
                "the site's certificate changed".into(),
            ))
        }
    }
    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &rustls::pki_types::CertificateDer<'_>,
        _: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("TLS 1.3 only".into()))
    }
    fn verify_tls13_signature(
        &self,
        m: &[u8],
        c: &rustls::pki_types::CertificateDer<'_>,
        d: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            m,
            c,
            d,
            &self.provider.signature_verification_algorithms,
        )
    }
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// A QUIC connection to `at`, its certificate pinned (`AA:BB:…`).
async fn dial(at: SocketAddr, pin: &str) -> (quinn::Endpoint, quinn::Connection) {
    let provider = idn_open_protocol::secure::crypto_provider();
    let mut tls = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Pin {
            sha256: pin.replace(':', "").to_ascii_lowercase(),
            provider,
        }))
        .with_no_client_auth();
    tls.alpn_protocols = vec![idn_voice::link::ALPN.as_bytes().to_vec()];
    let cfg = quinn::ClientConfig::new(Arc::new(
        quinn::crypto::rustls::QuicClientConfig::try_from(tls).unwrap(),
    ));
    let ep = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    let conn = ep
        .connect_with(cfg, at, "idn-voice")
        .unwrap()
        .await
        .unwrap();
    (ep, conn)
}

/// One frame: its length, its kind, the payload.
fn frame(kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut f = (payload.len() as u32 + 1).to_le_bytes().to_vec();
    f.push(kind);
    f.extend_from_slice(payload);
    f
}

/// A handset's app on the link: the voice tests' `Client`, over QUIC.
struct LinkClient {
    _ep: quinn::Endpoint,
    conn: quinn::Connection,
    send: quinn::SendStream,
    /// Frames read (kind, payload), by a task of its own (a wait that times out loses
    /// nothing).
    rx: tokio::sync::mpsc::UnboundedReceiver<(u8, Vec<u8>)>,
    sid: u64,
    held: Vec<Value>,
    frames: Vec<Vec<u8>>,
    hello: Value,
}

impl LinkClient {
    /// Connects and signs in with `auth`: the client, or the error frame it was answered.
    async fn open(at: SocketAddr, pin: &str, auth: Value) -> Result<LinkClient, Value> {
        let (ep, conn) = dial(at, pin).await;
        let (send, mut recv) = conn.open_bi().await.unwrap();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            loop {
                let mut len = [0u8; 4];
                if recv.read_exact(&mut len).await.is_err() {
                    return;
                }
                let mut b = vec![0u8; u32::from_le_bytes(len) as usize];
                if recv.read_exact(&mut b).await.is_err() {
                    return;
                }
                let kind = b.remove(0);
                if tx.send((kind, b)).is_err() {
                    return;
                }
            }
        });
        let mut c = LinkClient {
            _ep: ep,
            conn,
            send,
            rx,
            sid: 0,
            held: vec![],
            frames: vec![],
            hello: Value::Null,
        };
        c.send(auth).await;
        let first = c.next(5).await.expect("an answer to auth");
        if first["t"] != "hello" {
            // (Closed at once: the server waits for that before its own close.)
            c.conn.close(0u32.into(), b"refused");
            return Err(first);
        }
        c.sid = first["sid"].as_u64().unwrap();
        c.hello = first;
        Ok(c)
    }

    async fn send(&mut self, v: Value) {
        let f = frame(0, v.to_string().as_bytes());
        self.send.write_all(&f).await.unwrap();
    }

    async fn talk_frame(&mut self, data: &[u8]) {
        let mut b = vec![1u8];
        b.extend_from_slice(data);
        self.send.write_all(&frame(1, &b)).await.unwrap();
    }

    async fn next(&mut self, secs: u64) -> Option<Value> {
        loop {
            match tokio::time::timeout(Duration::from_secs(secs), self.rx.recv()).await {
                Ok(Some((0, p))) => return serde_json::from_slice(&p).ok(),
                Ok(Some((1, p))) => self.frames.push(p),
                Ok(Some(_)) => {}
                _ => return None,
            }
        }
    }

    /// The next message of type `t` (others kept).
    async fn wait(&mut self, t: &str) -> Value {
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

    /// Waits until `n` sound frames have come.
    async fn frames(&mut self, n: usize) {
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

/// The site's name handsets are told to send (on a door of the site's own: any is taken).
const SITE_NAME: &str = "00112233445566778899aabbccddeeff.site.idn";

/// Voice on a door of its own on loopback, with a key of the test's own.
fn serve_link(v: &idn_voice::Voice) -> idn_voice::VoiceLink {
    let id = LinkConfig::ephemeral().identity;
    let certs = id
        .certified(&idn_open_protocol::secure::crypto_provider())
        .unwrap();
    let pin = idn_open_protocol::hash::sha256_hex(id.cert_der());
    let door = Arc::new(
        idn_nat::door::Door::bind(
            "127.0.0.1:0".parse().unwrap(),
            idn_nat::door::DoorLimits::default(),
        )
        .unwrap(),
    );
    v.serve_link(
        &door,
        certs,
        &pin,
        &idn_voice::LinkName::Told(SITE_NAME.into()),
        &tokio::runtime::Handle::current(),
    )
    .unwrap()
}

/// A handset provisioned by the site's program: its credential, where the link is and its
/// certificate, as the answer gives them.
async fn provision(addr: SocketAddr, admin: &str, name: &str) -> (String, SocketAddr, String) {
    let (st, r) = call(
        addr,
        "POST",
        "/voice/api/handsets",
        &[("Cookie", admin)],
        &json!({"name": name, "issue": "credential"}),
    )
    .await;
    assert_eq!(st, 200, "{r}");
    assert_eq!(r["link_server_name"], SITE_NAME, "{r}");
    (
        r["credential"].as_str().unwrap().to_owned(),
        r["link"][0].as_str().unwrap().parse().unwrap(),
        r["link_cert_sha256"].as_str().unwrap().to_owned(),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn a_handset_signs_in_and_talks_over_the_link() {
    let (addr, v, _told) = server().await;
    let link = serve_link(&v);
    let ann = login(addr, "ann").await;
    let bob = login(addr, "bob").await;
    let crew = make_channel(
        addr,
        &ann,
        json!({"name": "Crew", "kind": "walkie", "access": "open"}),
    )
    .await;
    let (cred, at, pin) = provision(addr, &ann, "Truck 7").await;
    // The answer names the link at the address the program came by, and its certificate.
    assert_eq!(at.port(), link.port());
    assert_eq!(pin, link.cert_sha256());

    let mut b = Client::connect(addr, &bob, "").await;
    assert_eq!(b.hello["link"]["quic"]["port"], link.port());
    assert_eq!(b.hello["link"]["quic"]["server_name"], SITE_NAME);
    assert_eq!(b.hello["link"]["link_connect_ms"], 3000);
    b.send(json!({"t": "join", "channel": crew})).await;
    b.wait("joined").await;

    let mut h = LinkClient::open(at, &pin, json!({"t": "auth", "credential": cred}))
        .await
        .unwrap();
    assert_eq!(h.hello["me"]["handset"]["name"], "Truck 7");
    assert!(h.hello["resume"].is_string());
    assert_eq!(h.hello["link"]["quic"]["cert_sha256"], pin.as_str());
    h.send(json!({"t": "join", "channel": crew})).await;
    h.wait("joined").await;

    // The handset talks: bob hears it.
    h.send(json!({"t": "talk", "on": true, "channel": crew}))
        .await;
    while h.wait("talking").await["on"] != true {}
    for i in 0..3u8 {
        h.talk_frame(&[0xF8, i]).await;
    }
    b.frames(3).await;
    assert_eq!(&b.frames[0][13..], &[0xF8, 0]);
    assert_eq!(&b.frames[2][13..], &[0xF8, 2]);
    h.send(json!({"t": "talk", "on": false})).await;
    h.send(json!({"t": "ping"})).await;
    h.wait("pong").await;

    // Bob talks: the handset hears it over the link, with the WebSocket's header.
    b.send(json!({"t": "talk", "on": true, "channel": crew}))
        .await;
    while b.wait("talking").await["on"] != true {}
    b.talk_frame(&[0xF8, 9]).await;
    b.talk_frame(&[0xF8, 10]).await;
    h.frames(2).await;
    assert_eq!(&h.frames[0][1..5], &(b.sid as u32).to_le_bytes());
    assert_eq!(&h.frames[1][13..], &[0xF8, 10]);
    b.send(json!({"t": "talk", "on": false})).await;

    // A wrong credential: an error frame, then closed.
    let e = LinkClient::open(
        at,
        &pin,
        json!({"t": "auth", "credential": "idnv1.hnope.x"}),
    )
    .await
    .err()
    .unwrap();
    assert_eq!(e["t"], "error");
    assert!(
        e["error"]
            .as_str()
            .unwrap()
            .contains("not an enrolled handset")
    );
    // No cookies or guests over the link.
    let e = LinkClient::open(at, &pin, json!({"t": "auth", "credential": ""}))
        .await
        .err()
        .unwrap();
    assert_eq!(e["t"], "error");
    // The first frame isn't auth.
    let e = LinkClient::open(at, &pin, json!({"t": "ping"}))
        .await
        .err()
        .unwrap();
    assert_eq!(e["error"], "the first frame is auth");

    // A frame longer than 64 KiB: a protocol error, the connection closed.
    let (_ep, conn) = dial(at, &pin).await;
    let (mut s, _r) = conn.open_bi().await.unwrap();
    s.write_all(&(64 * 1024 + 1u32).to_le_bytes())
        .await
        .unwrap();
    match tokio::time::timeout(Duration::from_secs(5), conn.closed()).await {
        Ok(quinn::ConnectionError::ApplicationClosed(c)) => {
            assert_eq!(c.error_code, quinn::VarInt::from_u32(2))
        }
        other => panic!("not closed for the frame: {other:?}"),
    }

    // A wrong pin: no connection (the handset refuses the server).
    let wrong = "00".repeat(32);
    let ep = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    let provider = idn_open_protocol::secure::crypto_provider();
    let mut tls = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Pin {
            sha256: wrong,
            provider,
        }))
        .with_no_client_auth();
    tls.alpn_protocols = vec![idn_voice::link::ALPN.as_bytes().to_vec()];
    let cfg = quinn::ClientConfig::new(Arc::new(
        quinn::crypto::rustls::QuicClientConfig::try_from(tls).unwrap(),
    ));
    assert!(
        ep.connect_with(cfg, at, "idn-voice")
            .unwrap()
            .await
            .is_err()
    );

    // The site's `link` off: the session on it ended (the app resumes on the WebSocket),
    // new ones refused, and not offered; a session on the WebSocket is told.
    let mut b1 = Client::connect(addr, &bob, "").await;
    assert!(b1.hello["link"]["quic"].is_object(), "{}", b1.hello);
    let mut s = v.hub.settings();
    s.link = false;
    v.hub.put_settings(s.clone()).unwrap();
    assert_eq!(h.wait("bye").await["why"], "QUIC is off on this site");
    assert!(b1.wait("link").await["link"]["quic"].is_null());
    // (A save that leaves `link` as it was tells nobody.)
    v.hub.put_settings(s).unwrap();
    let e = LinkClient::open(at, &pin, json!({"t": "auth", "credential": cred}))
        .await
        .err()
        .unwrap();
    assert!(e["error"].as_str().unwrap().contains("off"));
    let mut b2 = Client::connect(addr, &bob, "").await;
    assert!(b2.hello["link"]["quic"].is_null());
    // On again: told, with where QUIC is (a lab check: a handset moved to the WebSocket
    // stayed there).
    let mut s = v.hub.settings();
    s.link = true;
    v.hub.put_settings(s).unwrap();
    let l = b2.wait("link").await;
    assert_eq!(l["link"]["quic"], b1.hello["link"]["quic"], "{l}");
    assert!(b2.next(1).await.is_none_or(|m| m["t"] != "link"));
    drop(h);
}

/// App data on a stream of its own: requests, answers, errors and pushes go there while it
/// is open, a payload too long is refused without breaking anything, and the first stream
/// has them once it is closed.
#[tokio::test(flavor = "multi_thread")]
async fn app_data_has_its_own_stream() {
    let (addr, v, _told) = server().await;
    let _link = serve_link(&v);
    v.set_data_host(Some(Arc::new(crate::data::Program::default())));
    let ann = login(addr, "ann").await;
    let (cred, at, pin) = provision(addr, &ann, "Truck 8").await;
    let mut c = LinkClient::open(at, &pin, json!({"t": "auth", "credential": cred}))
        .await
        .unwrap();
    let key = c.hello["me"]["key"].as_str().unwrap().to_owned();
    // Not open yet: on the first stream.
    c.send(json!({"t": "data", "id": 1, "topic": "echo", "payload": "a"}))
        .await;
    assert_eq!(c.wait("data_answer").await["payload"], "a");

    let (mut send, mut recv) = c.conn.open_bi().await.unwrap();
    let ask = |v: Value| frame(0, v.to_string().as_bytes());
    async fn read(r: &mut quinn::RecvStream) -> Option<Value> {
        let next = idn_voice_audio::link::read_frame(r, 1 << 20);
        let (_, p) = tokio::time::timeout(Duration::from_secs(5), next)
            .await
            .expect("in time")
            .ok()??;
        serde_json::from_slice(&p).ok()
    }
    let long = "x".repeat(12_000);
    let request = json!({"t": "data", "id": "b", "topic": "echo", "payload": long});
    send.write_all(&ask(json!({"t": "data_stream"})))
        .await
        .unwrap();
    send.write_all(&ask(request)).await.unwrap();
    let a = read(&mut recv).await.unwrap();
    assert_eq!((&a["t"], &a["id"]), (&json!("data_answer"), &json!("b")));
    assert_eq!(a["payload"], long.as_str(), "whole, not in pieces");
    let much = json!({"t": "data", "id": 3, "topic": "echo", "payload": "x".repeat(100_000)});
    send.write_all(&ask(much)).await.unwrap();
    let e = read(&mut recv).await.unwrap();
    assert_eq!((&e["code"], &e["ref"]), (&json!("too_large"), &json!(3)));
    let sent = v.send_data(std::slice::from_ref(&key), "t", "p");
    assert_eq!(sent.unwrap().sessions, 1);
    assert_eq!(read(&mut recv).await.unwrap()["t"], "data");
    c.send(json!({"t": "ping"})).await;
    c.wait("pong").await;
    assert!(!c.held.iter().any(|m| m["t"] == "data"));

    send.finish().unwrap();
    assert!(read(&mut recv).await.is_none());
    assert_eq!(v.send_data(&[key], "t", "again").unwrap().sessions, 1);
    assert_eq!(c.wait("data").await["payload"], "again");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_link_resumes_over_quic_with_what_it_has() {
    let (addr, v, _told) = server().await;
    let _link = serve_link(&v);
    let ann = login(addr, "ann").await;
    let bob = login(addr, "bob").await;
    let crew = make_channel(
        addr,
        &ann,
        json!({"name": "Crew", "kind": "walkie", "access": "open"}),
    )
    .await;
    let (cred, at, pin) = provision(addr, &ann, "Truck 8").await;
    let mut b = Client::connect(addr, &bob, "").await;
    b.send(json!({"t": "join", "channel": crew})).await;
    b.wait("joined").await;
    let mut h = LinkClient::open(at, &pin, json!({"t": "auth", "credential": cred}))
        .await
        .unwrap();
    let token = h.hello["resume"].as_str().unwrap().to_owned();
    h.send(json!({"t": "join", "channel": crew})).await;
    h.wait("joined").await;

    // The connection dies (no bye): the session waits, shown "reconnecting".
    h.conn.close(0u32.into(), b"gone");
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

    // Back over QUIC with its token, having had bob's first packet: the same session,
    // the two it didn't get first.
    let auth = json!({
        "t": "auth", "credential": cred, "resume": token, "have": format!("{}:1", b.sid),
    });
    let mut h = LinkClient::open(at, &pin, auth).await.unwrap();
    assert_eq!(h.hello["resumed"], true);
    assert_eq!(h.hello["backlog"], 2);
    assert_eq!(h.hello["joined"][0]["channel"].as_u64(), Some(crew));
    h.frames(2).await;
    assert_eq!(&h.frames[0][13..], &[0xF8, 1]);
    assert_eq!(&h.frames[1][13..], &[0xF8, 2]);
    assert_ne!(h.hello["resume"], token.as_str());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_websocket_session_moves_to_quic_with_its_token() {
    let (addr, v, _told) = server().await;
    let _link = serve_link(&v);
    let ann = login(addr, "ann").await;
    let bob = login(addr, "bob").await;
    let crew = make_channel(
        addr,
        &ann,
        json!({"name": "Crew", "kind": "walkie", "access": "open"}),
    )
    .await;
    let (cred, at, pin) = provision(addr, &ann, "Truck 9").await;
    let mut b = Client::connect(addr, &bob, "").await;
    b.send(json!({"t": "join", "channel": crew})).await;
    b.wait("joined").await;

    // On the WebSocket first (UDP blocked, say); told where QUIC is.
    let mut w = handset(addr, &cred, "").await;
    assert_eq!(w.hello["link"]["quic"]["port"], at.port());
    let token = w.hello["resume"].as_str().unwrap().to_owned();
    w.send(json!({"t": "join", "channel": crew})).await;
    w.wait("joined").await;

    // QUIC connects later: the session moves over, the WebSocket let go.
    let auth = json!({"t": "auth", "credential": cred, "resume": token});
    let mut q = LinkClient::open(at, &pin, auth).await.unwrap();
    assert_eq!(q.hello["resumed"], true);
    assert_eq!(q.hello["joined"][0]["channel"].as_u64(), Some(crew));
    assert_eq!(w.wait("bye").await["why"], "resumed on another connection");

    // Its sound comes over QUIC now.
    b.send(json!({"t": "talk", "on": true, "channel": crew}))
        .await;
    while b.wait("talking").await["on"] != true {}
    b.talk_frame(&[0xF8, 7]).await;
    q.frames(1).await;
    assert_eq!(&q.frames[0][13..], &[0xF8, 7]);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_sites_program_stays_signed_in() {
    let (addr, v, _told) = server().await;
    let link = serve_link(&v);
    let at: SocketAddr = format!("127.0.0.1:{}", link.port()).parse().unwrap();
    let pin = link.cert_sha256();
    // Its user (`api`) is no site account: sessions are checked against the site's users
    // every 5 s, and its were closed ("your account was removed").
    let mut q = LinkClient::open(at, &pin, json!({"t": "auth", "credential": API_KEY}))
        .await
        .unwrap();
    let mut w = handset(addr, API_KEY, "").await;
    tokio::time::sleep(Duration::from_secs(6)).await;
    q.send(json!({"t": "ping"})).await;
    q.wait("pong").await;
    assert!(q.held.iter().all(|m| m["t"] != "bye"), "{:?}", q.held);
    w.send(json!({"t": "ping"})).await;
    w.wait("pong").await;
    assert!(w.held.iter().all(|m| m["t"] != "bye"), "{:?}", w.held);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_listener_clears_only_its_own_offer() {
    let (_addr, v, _told) = server().await;
    let first = serve_link(&v);
    let second = serve_link(&v);
    drop(first);
    assert_eq!(v.hub.link_offer().map(|o| o.port), Some(second.port()));
    drop(second);
    assert!(v.hub.link_offer().is_none());
}

/// The `datagram` latency mode: a handset on the link hears and talks in QUIC datagrams,
/// each one binary sound message; the WebSocket's member keeps its reliable path.
#[tokio::test(flavor = "multi_thread")]
async fn the_datagram_mode_sends_sound_as_datagrams() {
    let (addr, v, _told) = server().await;
    let _link = serve_link(&v);
    let ann = login(addr, "ann").await;
    let bob = login(addr, "bob").await;
    let (st, _, s) = http(
        addr,
        "POST",
        "/voice/api/settings",
        &ann,
        &json!({"latency": "datagram"}),
    )
    .await;
    assert_eq!(st, 200, "{s}");
    let crew = make_channel(
        addr,
        &ann,
        json!({"name": "Crew", "kind": "walkie", "access": "open"}),
    )
    .await;
    let (cred, at, pin) = provision(addr, &ann, "Truck 9").await;
    let mut b = Client::connect(addr, &bob, "").await;
    b.send(json!({"t": "join", "channel": crew})).await;
    b.wait("joined").await;
    let mut h = LinkClient::open(at, &pin, json!({"t": "auth", "credential": cred}))
        .await
        .unwrap();
    assert_eq!(h.hello["latency"], "datagram");
    assert_eq!(h.hello["frame_ms"], 10);
    h.send(json!({"t": "join", "channel": crew})).await;
    h.wait("joined").await;

    // Bob talks: a datagram to the handset, the WebSocket's header and the packet.
    b.send(json!({"t": "talk", "on": true, "channel": crew}))
        .await;
    while b.wait("talking").await["on"] != true {}
    b.talk_frame(&[0xF8, 3]).await;
    let d = tokio::time::timeout(Duration::from_secs(5), h.conn.read_datagram())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(d[0], 1);
    assert_eq!(&d[1..5], &(b.sid as u32).to_le_bytes());
    assert_eq!(&d[5..9], &(crew as u32).to_le_bytes());
    assert_eq!(&d[13..], &[0xF8, 3]);
    b.send(json!({"t": "talk", "on": false})).await;

    // The handset talks in datagrams: kind 2, its talk number, its packet number, the
    // packet. `talking` echoes the talk's number.
    h.send(json!({"t": "talk", "on": true, "channel": crew, "n": 7}))
        .await;
    let on = loop {
        let m = h.wait("talking").await;
        if m["on"] == true {
            break m;
        }
    };
    assert_eq!(on["n"], 7);
    h.conn.send_datagram(datagram(7, 0, &[0xF8, 4])).unwrap();
    b.frames(1).await;
    assert_eq!(&b.frames[0][13..], &[0xF8, 4]);
    let seq0 = u32::from_le_bytes(b.frames[0][9..13].try_into().unwrap());

    // Packets 1 and 2 lost: the next one is forwarded two numbers further on, so the
    // listeners' jitter buffers see the loss.
    h.conn.send_datagram(datagram(7, 3, &[0xF8, 5])).unwrap();
    b.frames(2).await;
    assert_eq!(&b.frames[1][13..], &[0xF8, 5]);
    assert_eq!(
        u32::from_le_bytes(b.frames[1][9..13].try_into().unwrap()),
        seq0.wrapping_add(3)
    );

    // Late (2 after 3), repeated (3) and another talk's number (8): dropped, counted.
    let before = dropped(&v);
    for d in [
        datagram(7, 2, &[0xF8, 6]),
        datagram(7, 3, &[0xF8, 7]),
        datagram(8, 4, &[0xF8, 8]),
    ] {
        h.conn.send_datagram(d).unwrap();
    }
    let end = tokio::time::Instant::now() + Duration::from_secs(5);
    while dropped(&v) < before + 3 && tokio::time::Instant::now() < end {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(dropped(&v), before + 3);
    // A packet on the stream (one too large for a datagram) still goes, numbered on.
    h.talk_frame(&[0xF8, 9]).await;
    b.frames(3).await;
    assert_eq!(&b.frames[2][13..], &[0xF8, 9]);
    assert_eq!(
        u32::from_le_bytes(b.frames[2][9..13].try_into().unwrap()),
        seq0.wrapping_add(4)
    );
    assert_eq!(b.frames.len(), 3, "nothing dropped was forwarded");

    // Back to `standard`: a client's datagram is not taken (no lossy voice there).
    let (st, _, s) = http(
        addr,
        "POST",
        "/voice/api/settings",
        &ann,
        &json!({"latency": "standard"}),
    )
    .await;
    assert_eq!(st, 200, "{s}");
    let before = dropped(&v);
    h.conn.send_datagram(datagram(7, 5, &[0xF8, 10])).unwrap();
    let end = tokio::time::Instant::now() + Duration::from_secs(5);
    while dropped(&v) < before + 1 && tokio::time::Instant::now() < end {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(dropped(&v), before + 1);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let _ = b.next(1).await;
    assert_eq!(b.frames.len(), 3);
}

/// A channel's own latency mode (§V.8): on a `standard` site, a `datagram` channel's talks
/// go as datagrams and are coded in 10 ms frames (its list entry and `talking` say so); a
/// channel without its own keeps the site's reliable path.
#[tokio::test(flavor = "multi_thread")]
async fn a_channel_s_own_mode_sends_its_talks_as_datagrams() {
    let (addr, v, _told) = server().await;
    let _link = serve_link(&v);
    let ann = login(addr, "ann").await;
    let fast = make_channel(
        addr,
        &ann,
        json!({"name": "Fast", "kind": "walkie", "access": "open", "latency": "datagram"}),
    )
    .await;
    let plain = make_channel(
        addr,
        &ann,
        json!({"name": "Plain", "kind": "walkie", "access": "open"}),
    )
    .await;
    let (cred, at, pin) = provision(addr, &ann, "Truck 9").await;
    let mut h = LinkClient::open(at, &pin, json!({"t": "auth", "credential": cred}))
        .await
        .unwrap();
    assert_eq!(h.hello["latency"], "standard");
    assert_eq!(h.hello["frame_ms"], 20);
    let entry = |id: u64| {
        h.hello["channels"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["id"] == id)
            .cloned()
            .unwrap()
    };
    let (f, p) = (entry(fast), entry(plain));
    assert_eq!(
        (f["latency"].clone(), f["frame_ms"].clone()),
        (json!("datagram"), json!(10))
    );
    assert_eq!(
        (p["latency"].clone(), p["frame_ms"].clone()),
        (json!("standard"), json!(20))
    );
    // (Capped at the site's `low_jitter_start_ms`, 20 by default.)
    assert_eq!(f["jitter_start_ms"], 20);
    assert_eq!(p["jitter_start_ms"], 200);
    for c in [fast, plain] {
        h.send(json!({"t": "join", "channel": c})).await;
        h.wait("joined").await;
    }

    // A talk in the plain channel: 20 ms frames, its datagrams not taken.
    h.send(json!({"t": "talk", "on": true, "channel": plain, "n": 1}))
        .await;
    let on = loop {
        let m = h.wait("talking").await;
        if m["on"] == true {
            break m;
        }
    };
    assert_eq!(
        (on["latency"].clone(), on["frame_ms"].clone()),
        (json!("standard"), json!(20))
    );
    let before = dropped(&v);
    h.conn.send_datagram(datagram(1, 0, &[0xF8, 1])).unwrap();
    let end = tokio::time::Instant::now() + Duration::from_secs(5);
    while dropped(&v) < before + 1 && tokio::time::Instant::now() < end {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(dropped(&v), before + 1);

    // A talk in the fast one: 10 ms frames, its datagrams taken.
    h.send(json!({"t": "talk", "on": true, "channel": fast, "n": 2}))
        .await;
    let on = loop {
        let m = h.wait("talking").await;
        if m["on"] == true {
            break m;
        }
    };
    assert_eq!(
        (on["n"].clone(), on["frame_ms"].clone()),
        (json!(2), json!(10))
    );
    assert_eq!(on["latency"], "datagram");
    let before = dropped(&v);
    h.conn.send_datagram(datagram(2, 0, &[0xF8, 2])).unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(dropped(&v), before, "taken in a datagram channel");

    // The channel's mode taken off (the site's then): its datagrams no longer taken.
    let (st, _, s) = http(
        addr,
        "POST",
        "/voice/api/channels",
        &ann,
        &json!({"id": fast, "name": "Fast", "kind": "walkie", "access": "open",
                "latency": null}),
    )
    .await;
    assert_eq!(st, 200, "{s}");
    let before = dropped(&v);
    h.conn.send_datagram(datagram(2, 1, &[0xF8, 3])).unwrap();
    let end = tokio::time::Instant::now() + Duration::from_secs(5);
    while dropped(&v) < before + 1 && tokio::time::Instant::now() < end {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(dropped(&v), before + 1);
    // A mode that isn't one is refused.
    let (st, _, _) = http(
        addr,
        "POST",
        "/voice/api/channels",
        &ann,
        &json!({"id": fast, "name": "Fast", "kind": "walkie", "access": "open",
                "latency": "fast"}),
    )
    .await;
    assert_eq!(st, 400);
}

/// A client's sound datagram (§V.14): kind 2, the talk's number, the packet's number,
/// the Opus packet.
fn datagram(n: u32, seq: u32, data: &[u8]) -> bytes::Bytes {
    let mut b = vec![2u8];
    b.extend_from_slice(&n.to_le_bytes());
    b.extend_from_slice(&seq.to_le_bytes());
    b.extend_from_slice(data);
    bytes::Bytes::from(b)
}

/// Clients' sound datagrams not taken, so far.
fn dropped(v: &idn_voice::Voice) -> u64 {
    v.hub.status()["datagrams_dropped"].as_u64().unwrap()
}
