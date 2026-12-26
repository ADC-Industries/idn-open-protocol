//! QUIC against a server of the tests' own speaking the link's framing for `idn-voice/1`
//! (docs/VOICE-CLIENT.md §12; Voice's own listener is tested in quic_server.rs): the
//! certificate pinned, a throwaway client certificate shown when asked (this fake asks;
//! Voice's listener doesn't), the `auth` frame, sound both ways (the fake sends the
//! microphone back as another talker's), and a wrong pin refused before anything is sent.
//! (A session moving from the WebSocket to it: quic_server.rs, as Voice must offer it.)

use crate::common::{Ear, block_rms, client, speak};
use idn_common::sync::LockOk as _;
use idn_voice_client::{AudioFrame, Event, Transport};
use rustls::client::danger::HandshakeSignatureValid;
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{DigitallySignedStruct, DistinguishedName, SignatureScheme};
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

const S5: Duration = Duration::from_secs(5);

/// Takes any client certificate, recording the signature scheme it signed with.
#[derive(Debug)]
struct AnyCert {
    provider: Arc<CryptoProvider>,
    schemes: Arc<Mutex<Vec<SignatureScheme>>>,
}

impl ClientCertVerifier for AnyCert {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }
    fn verify_client_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        Ok(ClientCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("TLS 1.2 is not used".into()))
    }
    fn verify_tls13_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.schemes.lock_ok().push(d.scheme);
        rustls::crypto::verify_tls13_signature(
            m,
            c,
            d,
            &self.provider.signature_verification_algorithms,
        )
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }
}

/// The fake link listener.
pub(crate) struct Fake {
    pub(crate) addr: SocketAddr,
    /// Its certificate's SHA-256, hex.
    pub(crate) pin: String,
    /// Every `auth` frame it got.
    pub(crate) auths: Arc<Mutex<Vec<Value>>>,
    schemes: Arc<Mutex<Vec<SignatureScheme>>>,
    /// Off: each sign-in is answered with an error, `refusal`.
    pub(crate) open: Arc<AtomicBool>,
    /// The error's text and code.
    pub(crate) refusal: Arc<Mutex<(&'static str, &'static str)>>,
    /// On: a signed-in connection gets nothing more (a path that died without a word).
    pub(crate) mute: Arc<AtomicBool>,
    _endpoint: quinn::Endpoint,
}

async fn read<R: AsyncRead + Unpin>(r: &mut R) -> Option<(u8, Vec<u8>)> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len).await.ok()?;
    let len = u32::from_le_bytes(len) as usize;
    assert!((1..=65_536).contains(&len), "frame length {len}");
    let mut b = vec![0u8; len];
    r.read_exact(&mut b).await.ok()?;
    let kind = b.remove(0);
    Some((kind, b))
}

async fn write<W: AsyncWrite + Unpin>(w: &mut W, kind: u8, payload: &[u8]) -> bool {
    let mut b = ((payload.len() + 1) as u32).to_le_bytes().to_vec();
    b.push(kind);
    b.extend_from_slice(payload);
    w.write_all(&b).await.is_ok()
}

pub(crate) fn fake(rt: &tokio::runtime::Runtime) -> Fake {
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
    let cert = rcgen::CertificateParams::new(vec!["idn-link".to_owned()])
        .unwrap()
        .self_signed(&key)
        .unwrap();
    let der = cert.der().clone();
    let pin: String = idn_pin::sha256(der.as_ref())
        .as_ref()
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(":");
    let provider = idn_pin::crypto_provider();
    let schemes: Arc<Mutex<Vec<SignatureScheme>>> = Arc::default();
    let mut tls = rustls::ServerConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_client_cert_verifier(Arc::new(AnyCert {
            provider,
            schemes: schemes.clone(),
        }))
        .with_single_cert(
            vec![der],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
        )
        .unwrap();
    tls.alpn_protocols = vec![b"idn-voice/1".to_vec()];
    let crypto = quinn::crypto::rustls::QuicServerConfig::try_from(tls).unwrap();
    let sc = quinn::ServerConfig::with_crypto(Arc::new(crypto));
    let endpoint = rt
        .block_on(async { quinn::Endpoint::server(sc, "127.0.0.1:0".parse().unwrap()) })
        .unwrap();
    let addr = endpoint.local_addr().unwrap();
    let auths: Arc<Mutex<Vec<Value>>> = Arc::default();
    let open = Arc::new(AtomicBool::new(true));
    let refusal = Arc::new(Mutex::new((
        "QUIC is off on this site: use the WebSocket",
        "not_running",
    )));
    let mute = Arc::new(AtomicBool::new(false));
    // Where the link is, as the server's hello says it (§12).
    let quic = json!({"port": addr.port(), "addrs": [addr.to_string()], "cert_sha256": pin});
    let (ep, a2, o2, m2) = (endpoint.clone(), auths.clone(), open.clone(), mute.clone());
    let r2 = refusal.clone();
    rt.spawn(async move {
        while let Some(inc) = ep.accept().await {
            let (a, o, r, m) = (a2.clone(), o2.clone(), r2.clone(), m2.clone());
            tokio::spawn(serve(inc, a, o, r, m, quic.clone()));
        }
    });
    Fake {
        addr,
        pin,
        auths,
        schemes,
        open,
        refusal,
        mute,
        _endpoint: endpoint,
    }
}

/// One connection: `auth`, then `hello`; pings answered, talks acknowledged, the
/// microphone's packets sent back as talker 9's in channel 3.
async fn serve(
    inc: quinn::Incoming,
    auths: Arc<Mutex<Vec<Value>>>,
    open: Arc<AtomicBool>,
    refusal: Arc<Mutex<(&'static str, &'static str)>>,
    mute: Arc<AtomicBool>,
    quic: Value,
) {
    let Ok(conn) = inc.await else { return };
    let Ok((mut send, mut recv)) = conn.accept_bi().await else {
        return;
    };
    let Some((0, auth)) = read(&mut recv).await else {
        return;
    };
    let auth: Value = serde_json::from_slice(&auth).unwrap();
    auths.lock_ok().push(auth.clone());
    if !open.load(Ordering::SeqCst) {
        let (error, code) = *refusal.lock_ok();
        let m = json!({"t": "error", "what": "auth", "error": error, "code": code});
        write(&mut send, 0, m.to_string().as_bytes()).await;
        let _ = send.finish();
        tokio::time::sleep(Duration::from_millis(200)).await;
        return;
    }
    let hello = json!({
        "t": "hello", "sid": 7,
        "features": {"voice": true, "messaging": true, "data": true},
        "me": {"name": "Handset Truck 9", "key": "handset:h1", "user": true,
               "handset": {"id": "h1", "name": "Truck 9"}, "driver": null},
        "channels": [{"id": 3, "name": "Crew", "jitter_start_ms": 60, "jitter_max_ms": 2000}],
        "joined": [{"channel": 3, "may_talk": true}],
        "link": {"ping_s": 2, "idle_timeout_s": 30, "resume_s": 120,
                 "jitter_start_ms": 60, "jitter_max_ms": 2000, "quic": quic,
                 "link_connect_ms": 2000, "link_retry_s": 60, "link_keepalive_ms": 5000,
                 "data_max_bytes": 32768},
        "resume": "fake-token",
        "resumed": auth["resume"].is_string(),
    });
    if !write(&mut send, 0, hello.to_string().as_bytes()).await {
        return;
    }
    tokio::spawn(serve_data(conn.clone()));
    let mut seq = 0u32;
    while let Some((kind, b)) = read(&mut recv).await {
        if mute.load(Ordering::SeqCst) {
            continue;
        }
        let ok = match kind {
            0 => {
                let v: Value = serde_json::from_slice(&b).unwrap();
                let reply = match (v["t"].as_str(), v["on"].as_bool()) {
                    (Some("ping"), _) => json!({"t": "pong"}),
                    (Some("data"), _) => {
                        json!({"t": "data_answer", "id": v["id"], "status": "commands"})
                    }
                    (Some("talk"), Some(true)) => json!({"t": "talking", "on": true, "n": v["n"]}),
                    (Some("talk"), _) => json!({"t": "talking", "on": false, "why": "released"}),
                    _ => continue,
                };
                write(&mut send, 0, reply.to_string().as_bytes()).await
            }
            1 if b.first() == Some(&1) => {
                seq += 1;
                let f = AudioFrame {
                    kind: 1,
                    talker: 9,
                    channel: 3,
                    seq,
                    packet: &b[1..],
                };
                write(&mut send, 1, &f.to_bytes()).await
            }
            _ => true,
        };
        if !ok {
            break;
        }
    }
}

/// The app data's stream: each request answered with its own payload, a push after it; a
/// request on the topic `end` ends the stream.
async fn serve_data(conn: quinn::Connection) {
    let Ok((mut send, mut recv)) = conn.accept_bi().await else {
        return;
    };
    if read(&mut recv).await != Some((0, br#"{"t":"data_stream"}"#.to_vec())) {
        return;
    }
    while let Some((0, b)) = read(&mut recv).await {
        let v: Value = serde_json::from_slice(&b).unwrap();
        if v["topic"] == "end" {
            return;
        }
        let answer = json!({"t": "data_answer", "id": v["id"], "status": "stream",
                            "payload": v["payload"]});
        let push = json!({"t": "data", "topic": "pushed", "payload": "p"});
        for m in [answer, push] {
            write(&mut send, 0, m.to_string().as_bytes()).await;
        }
    }
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap()
}

#[test]
fn quic_first_pinned_signed_in_and_sound_both_ways() {
    let rt = runtime();
    let f = fake(&rt);
    let (c, ev) = client(
        &json!({"credential": "idnv1.h1.secret"}),
        json!({"link": [f.addr.to_string()], "link_cert_sha256": f.pin}),
    );
    ev.wait("connected", 0, S5, |e| {
        matches!(e, Event::Connected(Transport::Quic))
    });
    let (_, resumed, _) = ev.hello(0);
    assert!(!resumed);
    let auth = f.auths.lock_ok()[0].clone();
    assert_eq!(auth["t"], "auth");
    assert_eq!(auth["credential"], "idnv1.h1.secret");
    assert_eq!(auth["app"], "voice-client tests");
    assert!(auth.get("resume").is_none(), "{auth}");
    // The client signed with its throwaway certificate (the link asks every client).
    assert_eq!(f.schemes.lock_ok().as_slice(), [SignatureScheme::ED25519]);

    let ear = Ear::start(c.clone());
    c.talk_start(3u32);
    ev.wait("talk on", 0, S5, |e| {
        matches!(e, Event::Talk { on: true, .. })
    });
    speak(&c, 600);
    c.talk_stop();
    std::thread::sleep(Duration::from_millis(400));
    let rms = block_rms(&ear.samples());
    drop(ear);
    let loud = rms.iter().filter(|&&r| r > 0.1).count();
    assert!(loud >= 25, "{loud} loud blocks for 30 sent");
    assert_eq!(c.transport(), Some(Transport::Quic));
    let r = c.resume_state().unwrap();
    assert_eq!(r.token, "fake-token");
    assert!(r.have.starts_with("9:"), "{r:?}");
    c.close();
}

#[test]
fn a_wrong_pin_is_refused_before_the_credential_goes() {
    let rt = runtime();
    let f = fake(&rt);
    let (c, ev) = client(
        &json!({"credential": "idnv1.h1.secret"}),
        json!({"link": [f.addr.to_string()], "link_cert_sha256": "00".repeat(32), "transport": "quic"}),
    );
    ev.wait("reconnecting", 0, S5, |e| {
        matches!(e, Event::Reconnecting { .. })
    });
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        f.auths.lock_ok().is_empty(),
        "the credential went to a wrong server"
    );
    assert!(!ev.all().iter().any(|e| matches!(e, Event::Connected(_))));
    assert_eq!(c.transport(), None);
    c.close();
}

/// Each of the server's refusals of a sign-in ends a client that has QUIC alone, with the
/// server's code (one told in words it didn't know was tried again for ever, and the app
/// never asked for a new sign-in). QUIC off is no such refusal.
#[test]
fn a_refused_sign_in_ends_a_quic_only_client() {
    let rt = runtime();
    let f = fake(&rt);
    f.open.store(false, Ordering::SeqCst);
    let start = || {
        client(
            &json!({"credential": "idnp1.p1.secret"}),
            json!({"link": [f.addr.to_string()], "link_cert_sha256": f.pin, "transport": "quic"}),
        )
    };
    for why in [
        "not an enrolled handset (revoked, or enrolled again)",
        "not a credential of this site",
        "not a sign-in of this site (withdrawn, replaced or expired)",
    ] {
        *f.refusal.lock_ok() = (why, "not_signed_in");
        let (c, ev) = start();
        ev.wait(
            "the error",
            0,
            S5,
            |e| matches!(e, Event::Error { error, code: Some(code), .. } if error == why && code == "not_signed_in"),
        );
        ev.wait(
            "closed",
            0,
            S5,
            |e| matches!(e, Event::Closed { why: w } if w == why),
        );
        assert!(
            !(ev.all().iter()).any(|e| matches!(e, Event::Reconnecting { .. })),
            "{why}"
        );
        c.close();
    }
    *f.refusal.lock_ok() = ("QUIC is off on this site: use the WebSocket", "not_running");
    let (c, ev) = start();
    ev.wait("tried again", 0, S5, |e| {
        matches!(e, Event::Reconnecting { .. })
    });
    assert!(!(ev.all().iter()).any(|e| matches!(e, Event::Closed { .. })));
    c.close();
}

#[test]
fn a_path_that_dies_without_a_word_is_left_in_seconds_not_at_the_idle_timeout() {
    let rt = runtime();
    let f = fake(&rt);
    let (c, ev) = client(
        &json!({"credential": "idnv1.h1.secret"}),
        json!({"link": [f.addr.to_string()], "link_cert_sha256": f.pin, "transport": "quic"}),
    );
    ev.wait("connected", 0, S5, |e| {
        matches!(e, Event::Connected(Transport::Quic))
    });
    // The fake's hello: ping_s 2, link_connect_ms 2000, idle 30 s (QUIC's own timeout too).
    let n = ev.all().len();
    f.mute.store(true, Ordering::SeqCst);
    let t0 = std::time::Instant::now();
    let (i, _) = ev.wait(
        "dropped",
        n,
        Duration::from_secs(8),
        |e| matches!(e, Event::Reconnecting { why, .. } if why.starts_with("no answer to a ping")),
    );
    assert!(t0.elapsed() < Duration::from_secs(6), "{:?}", t0.elapsed());
    // Back on a fresh connection, resumed.
    f.mute.store(false, Ordering::SeqCst);
    let (j, _) = ev.wait("again", i, S5, |e| {
        matches!(e, Event::Connected(Transport::Quic))
    });
    let (_, resumed, _) = ev.hello(j);
    assert!(resumed);
    c.close();
}

/// App data goes on a stream of its own; once the server ends that, on the commands'.
#[test]
fn app_data_has_its_own_stream_and_falls_back_to_the_commands() {
    let rt = runtime();
    let f = fake(&rt);
    let (c, ev) = client(
        &json!({"credential": "idnv1.h1.secret"}),
        json!({"link": [f.addr.to_string()], "link_cert_sha256": f.pin, "transport": "quic"}),
    );
    ev.hello(0);
    assert!(c.data_on());
    let ask = |topic: &str, payload: &str, within: Duration| {
        let (tx, rx) = std::sync::mpsc::channel();
        c.request_data(topic, payload, None, within, move |r| {
            let _ = tx.send(r);
        });
        rx.recv_timeout(S5).expect("told how it ended")
    };
    let long = "grüße ".repeat(4_000);
    let a = ask("orders", &long, S5).unwrap();
    assert_eq!(a.status, "stream");
    assert_eq!(a.payload.unwrap().as_str(), long);
    ev.wait(
        "push",
        0,
        S5,
        |e| matches!(e, Event::Data { topic, payload } if topic == "pushed" && payload.as_str() == "p"),
    );
    // Lost with the stream: it ends at its time, and isn't sent again.
    let e = ask("end", "", Duration::from_millis(500)).unwrap_err();
    assert_eq!(e.code, idn_voice_client::Code::Timeout);
    let a = ask("orders", "x", S5).unwrap();
    assert_eq!((a.status.as_str(), a.payload), ("commands", None));
    // By `send_json` it would be sent again after a drop: refused.
    assert!(c.send_json(r#"{"t": "data", "id": 1}"#).is_err());
    c.close();
}
