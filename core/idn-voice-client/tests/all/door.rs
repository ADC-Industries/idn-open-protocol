//! Voice's QUIC on a door two sites share (idn-nat.md §NAT.6): each handset reaches its
//! own site's Voice by the site's name, as the enrolment answer gives it; a name no site
//! on the door has is turned away; a rush of handsets past the door's limit for its site
//! all get in by themselves, those told "busy" trying again soon, while the other site's
//! handsets are not held up.

use crate::common::{Server, client};
use idn_voice_client::{Event, Transport};
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

const SITE_A: &str = "0000000000000000000000000000000a.site.idn";
const SITE_B: &str = "0000000000000000000000000000000b.site.idn";
const NOBODY: &str = "0000000000000000000000000000000c.site.idn";
const S5: Duration = Duration::from_secs(5);

/// `srv`'s Voice on `door` for `site`, with a key of the test's own: the link (hold it)
/// and its certificate's SHA-256.
fn on_door(
    srv: &Server,
    door: &Arc<idn_nat::door::Door>,
    site: &str,
) -> (idn_voice::VoiceLink, [u8; 32]) {
    let _in = srv.rt.enter();
    let id = idn_open_protocol::link::LinkConfig::ephemeral().identity;
    let certs = id
        .certified(&idn_open_protocol::secure::crypto_provider())
        .unwrap();
    let pin = idn_open_protocol::hash::sha256_hex(id.cert_der());
    let link = srv
        .voice
        .serve_link(
            door,
            certs,
            &pin,
            &idn_voice::LinkName::Routed(site.into()),
            srv.rt.handle(),
        )
        .unwrap();
    (link, idn_pin::sha256(id.cert_der()))
}

/// A handset's settings from its provisioning answer: QUIC only, the busy waits short.
fn on_quic(answer: &Value, name: Option<&str>) -> Value {
    json!({
        "link": answer["link"],
        "link_cert_sha256": answer["link_cert_sha256"],
        "link_server_name": name.map_or(answer["link_server_name"].clone(), |n| json!(n)),
        "transport": "quic",
        "link_busy_first_ms": [50, 300],
        "link_busy_then_ms": [50, 300],
        "link_busy_tries": 20,
    })
}

/// A connection to `site` on the door at `at` that never signs in: it holds one of the
/// site's places among the connections being set up, until closed.
async fn holder(at: SocketAddr, site: &str, pin: [u8; 32]) -> (quinn::Endpoint, quinn::Connection) {
    let provider = idn_pin::crypto_provider();
    let pin = idn_pin::CertFingerprint::from_bytes(pin);
    let check = idn_pin::Pin::new(provider.clone()).sha256(pin);
    let mut tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(check))
        .with_no_client_auth();
    tls.alpn_protocols = vec![b"idn-voice/1".to_vec()];
    let cfg = quinn::ClientConfig::new(Arc::new(
        quinn::crypto::rustls::QuicClientConfig::try_from(tls).unwrap(),
    ));
    let ep = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    let conn = ep.connect_with(cfg, at, site).unwrap().await.unwrap();
    (ep, conn)
}

fn until(what: &str, within: Duration, f: impl Fn() -> bool) {
    let end = Instant::now() + within;
    while !f() {
        assert!(Instant::now() < end, "{what} within {within:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn handsets_reach_their_own_site_on_a_shared_door_and_a_rush_gets_in() {
    let door_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let a = Server::start();
    let b = Server::start();
    let door = {
        let _in = door_rt.enter();
        Arc::new(
            idn_nat::door::Door::bind(
                "127.0.0.1:0".parse().unwrap(),
                idn_nat::door::DoorLimits {
                    handshakes: 64,
                    handshakes_per_address: 64,
                    handshakes_per_site: 2,
                    ..Default::default()
                },
            )
            .unwrap(),
        )
    };
    let at = door.local_addr().unwrap();
    let (_link_a, pin_a) = on_door(&a, &door, SITE_A);
    let (_link_b, _) = on_door(&b, &door, SITE_B);
    assert_eq!(door.services_of(SITE_A), ["voice"]);

    // Each handset told its site's name with the link, and on QUIC with its own site.
    let answer_a = a.provision("A 1");
    let answer_b = b.provision("B 1");
    assert_eq!(answer_a["link_server_name"], SITE_A, "{answer_a}");
    assert_eq!(answer_b["link_server_name"], SITE_B, "{answer_b}");
    let (_ha, ea) = client(&answer_a, on_quic(&answer_a, None));
    let (_hb, eb) = client(&answer_b, on_quic(&answer_b, None));
    for (ev, name, site) in [(&ea, "A 1", SITE_A), (&eb, "B 1", SITE_B)] {
        ev.wait("on QUIC", 0, S5, |e| {
            matches!(e, Event::Connected(Transport::Quic))
        });
        let (_, _, hello) = ev.hello(0);
        assert_eq!(hello["me"]["handset"]["name"], name, "{hello}");
        assert_eq!(hello["link"]["quic"]["server_name"], site, "{hello}");
    }

    // A name no site on the door has: turned away at the handshake, never connected.
    let unknown_before = door.turned_away(SITE_A).unknown_site;
    let stray = a.provision("A stray");
    let (_hs, es) = client(&stray, on_quic(&stray, Some(NOBODY)));
    until("the unknown name turned away", S5, || {
        door.turned_away(SITE_A).unknown_site > unknown_before
    });
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        !es.all().iter().any(|e| matches!(e, Event::Connected(_))),
        "{:#?}",
        es.all()
    );

    // Site A's places among the connections being set up all held: its handsets are
    // told "busy" and wait; site B's still get in.
    let holders: Vec<_> = (0..2)
        .map(|_| door_rt.block_on(holder(at, SITE_A, pin_a)))
        .collect();
    // (Counted by the door once its side of each handshake is done.)
    std::thread::sleep(Duration::from_millis(200));
    let rush: Vec<_> = (0..6)
        .map(|n| {
            let answer = a.provision(&format!("A rush {n}"));
            client(&answer, on_quic(&answer, None))
        })
        .collect();
    until("site A's rush told busy", S5, || {
        door.turned_away(SITE_A).busy >= 1
    });
    let late_b = b.provision("B 2");
    let (_hb2, eb2) = client(&late_b, on_quic(&late_b, None));
    eb2.wait("site B on QUIC while A is busy", 0, S5, |e| {
        matches!(e, Event::Connected(Transport::Quic))
    });
    assert_eq!(door.turned_away(SITE_B).busy, 0);
    for (_, ev) in &rush {
        assert!(
            !ev.all().iter().any(|e| matches!(e, Event::Connected(_))),
            "in while the places are held: {:#?}",
            ev.all()
        );
    }
    // The places let go: every handset of the rush in, on QUIC, by itself.
    for (_, conn) in &holders {
        conn.close(0u32.into(), b"done");
    }
    for (_, ev) in &rush {
        ev.wait("in after busy", 0, Duration::from_secs(15), |e| {
            matches!(e, Event::Connected(Transport::Quic))
        });
    }
    assert!(door.turned_away(SITE_A).busy >= 1);
    drop(rush);
    drop(holders);
}
