//! Against Voice's QUIC (`idn-voice/1` on a door, `Voice::serve_link`):
//! built beside this crate by another session (2026-11-26), so behind the feature
//! `quic-server-tests` until both have compiled together:
//! `cargo nextest run -p idn-voice-client --features quic-server-tests`.

use crate::common::{Ear, Server, block_rms, client, speak};
use crate::quic::fake;
use idn_common::sync::LockOk as _;
use idn_open_protocol::link::LinkConfig;
use idn_voice_client::{Event, Transport};
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

const S5: Duration = Duration::from_secs(5);

/// Voice's link listener on loopback with a key of the test's own (hold it: dropped, it
/// stops).
fn link_listener(srv: &Server) -> idn_voice::VoiceLink {
    let _in = srv.rt.enter();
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
    srv.voice
        .serve_link(
            &door,
            certs,
            &pin,
            &idn_voice::LinkName::None,
            srv.rt.handle(),
        )
        .unwrap()
}

/// The provisioning answer's link and pin, as the app passes them on.
fn quic_of(answer: &serde_json::Value) -> serde_json::Value {
    assert!(answer["link"][0].is_string(), "{answer}");
    json!({"link": answer["link"], "link_cert_sha256": answer["link_cert_sha256"]})
}

#[test]
fn a_handset_on_quic_and_one_on_the_websocket_hear_each_other() {
    let srv = Server::start();
    let crew = srv.channel("Crew");
    let _link = link_listener(&srv);
    let qa = srv.provision("Truck 1");
    let mut extra = quic_of(&qa);
    extra["transport"] = json!("quic");
    let (q, qe) = client(&qa, extra);
    let (w, we) = client(&srv.provision("Truck 2"), json!({"urls": [srv.url()]}));
    qe.wait("on QUIC", 0, S5, |e| {
        matches!(e, Event::Connected(Transport::Quic))
    });
    let (_, _, hello) = qe.hello(0);
    assert_eq!(hello["me"]["handset"]["name"], "Truck 1");
    assert!(hello["link"]["link_connect_ms"].is_u64(), "{hello}");
    we.hello(0);
    q.join(crew, None);
    w.join(crew, None);
    for ev in [&qe, &we] {
        ev.wait(
            "joined",
            0,
            S5,
            |e| matches!(e, Event::Joined { channel, .. } if *channel == crew),
        );
    }
    // QUIC talks, the WebSocket hears; then the other way round.
    for (talker, tev, listener) in [(&q, &qe, &w), (&w, &we, &q)] {
        let ear = Ear::start(listener.clone());
        let n = tev.all().len();
        talker.talk_start(crew);
        tev.wait("talk on", n, S5, |e| {
            matches!(e, Event::Talk { on: true, .. })
        });
        speak(talker, 600);
        talker.talk_stop();
        std::thread::sleep(Duration::from_millis(600));
        let loud = block_rms(&ear.samples())
            .iter()
            .filter(|&&r| r > 0.1)
            .count();
        assert!(loud >= 25, "{loud} loud blocks for 30 sent");
    }
}

#[test]
fn a_network_change_keeps_the_quic_session() {
    let srv = Server::start();
    let crew = srv.channel("Crew");
    let _link = link_listener(&srv);
    let qa = srv.provision("Truck 1");
    let mut extra = quic_of(&qa);
    extra["transport"] = json!("quic");
    let (q, qe) = client(&qa, extra);
    let (w, we) = client(&srv.provision("Truck 2"), json!({"urls": [srv.url()]}));
    qe.hello(0);
    we.hello(0);
    q.join(crew, None);
    w.join(crew, None);
    for ev in [&qe, &we] {
        ev.wait(
            "joined",
            0,
            S5,
            |e| matches!(e, Event::Joined { channel, .. } if *channel == crew),
        );
    }
    // A new socket (a new source port): the connection migrates, no resume.
    let n = qe.all().len();
    q.network_changed();
    std::thread::sleep(Duration::from_secs(1));
    let ear = Ear::start(q.clone());
    w.talk_start(crew);
    we.wait("talk on", 0, S5, |e| {
        matches!(e, Event::Talk { on: true, .. })
    });
    speak(&w, 600);
    w.talk_stop();
    std::thread::sleep(Duration::from_millis(600));
    let loud = block_rms(&ear.samples())
        .iter()
        .filter(|&&r| r > 0.1)
        .count();
    assert!(loud >= 25, "{loud} loud blocks for 30 sent");
    let after = &qe.all()[n..];
    assert!(
        !after
            .iter()
            .any(|e| matches!(e, Event::Reconnecting { .. } | Event::Hello { .. })),
        "{after:#?}"
    );
    assert_eq!(q.transport(), Some(Transport::Quic));
}

/// What a hello says of the link is believed only over a pinned connection: over plain
/// HTTP (these tests' server) a client stays on the WebSocket; given the enrolment's
/// link and pin it goes over QUIC first.
#[test]
fn the_link_is_learnt_only_from_a_pinned_server_and_used_when_configured() {
    let srv = Server::start();
    let (st, _, v) = srv.http("POST", "/voice/api/settings", &json!({"link_retry_s": 5}));
    assert_eq!(st, 200, "{v}");
    let _link = link_listener(&srv);
    let (c, ev) = client(&srv.provision("Truck 3"), json!({"urls": [srv.url()]}));
    ev.wait("on the WebSocket", 0, S5, |e| {
        matches!(e, Event::Connected(Transport::WebSocket))
    });
    let (_, _, first) = ev.hello(0);
    assert!(first["link"]["quic"]["cert_sha256"].is_string(), "{first}");
    // Two retries' time: nothing learnt, nothing tried.
    std::thread::sleep(Duration::from_secs(7));
    assert_eq!(c.transport(), Some(Transport::WebSocket));
    // The enrolment's link and pin: QUIC at once.
    let answer = srv.provision("Truck 5");
    let mut extra = quic_of(&answer);
    extra["urls"] = json!([srv.url()]);
    let (q, qe) = client(&answer, extra);
    qe.wait("on QUIC", 0, S5, |e| {
        matches!(e, Event::Connected(Transport::Quic))
    });
    assert_eq!(q.transport(), Some(Transport::Quic));
}

/// The client's side of a move with the server's WebSocket and the tests' own QUIC
/// listener, which Voice offers (`offer_link`): QUIC refused at first (the WebSocket),
/// then working (the session moves, resumed with the WebSocket's token).
#[test]
fn the_websocket_when_quic_fails_then_the_session_moves_to_quic() {
    let srv = Server::start();
    let (st, _, v) = srv.http("POST", "/voice/api/settings", &json!({"link_retry_s": 5}));
    assert_eq!(st, 200, "{v}");
    let answer = srv.provision("Truck 4");
    let f = fake(&srv.rt);
    srv.voice.offer_link(Some((f.addr.port(), f.pin.as_str())));
    f.open.store(false, Ordering::SeqCst);
    let (c, ev) = client(
        &answer,
        json!({"urls": [srv.url()], "link": [f.addr.to_string()], "link_cert_sha256": f.pin,
               "link_connect_ms": 1000}),
    );
    ev.wait("on the websocket", 0, S5, |e| {
        matches!(e, Event::Connected(Transport::WebSocket))
    });
    let (_, _, hello) = ev.hello(0);
    assert!(!f.auths.lock_ok().is_empty(), "QUIC was tried first");
    assert_eq!(hello["link"]["link_retry_s"], 5, "{hello}");
    f.open.store(true, Ordering::SeqCst);
    let (i, _) = ev.wait("moved to QUIC", 0, Duration::from_secs(10), |e| {
        matches!(e, Event::Connected(Transport::Quic))
    });
    let (_, _, moved) = ev.hello(i);
    assert_eq!(moved["resume"], "fake-token");
    // The move resumed the WebSocket's session: its token and credential.
    let last = f.auths.lock_ok().last().cloned().unwrap();
    assert_eq!(last["resume"], hello["resume"]);
    assert_eq!(last["credential"], answer["credential"]);
    assert_eq!(c.transport(), Some(Transport::Quic));
    c.close();
}

/// The site turns its link off under a handset on QUIC: `bye` "QUIC is off on this site",
/// and the session goes on over the WebSocket at once (VOICE-CLIENT.md §12 step 5), not
/// closed for good.
#[test]
fn quic_turned_off_moves_the_session_to_the_websocket_and_on_again_back() {
    let srv = Server::start();
    let _link = link_listener(&srv);
    let qa = srv.provision("Truck 5");
    let mut extra = quic_of(&qa);
    extra["urls"] = json!([srv.url()]);
    let (c, ev) = client(&qa, extra);
    ev.wait("on QUIC", 0, S5, |e| {
        matches!(e, Event::Connected(Transport::Quic))
    });
    let (_, _, first) = ev.hello(0);
    let n = ev.all().len();
    let (st, _, v) = srv.http("POST", "/voice/api/settings", &json!({"link": false}));
    assert_eq!(st, 200, "{v}");
    let (i, _) = ev.wait("on the websocket", n, S5, |e| {
        matches!(e, Event::Connected(Transport::WebSocket))
    });
    let (_, resumed, hello) = ev.hello(i);
    assert!(resumed, "{hello}");
    assert_eq!(hello["sid"], first["sid"]);
    assert!(hello["link"]["quic"].is_null(), "{hello}");
    assert!(
        !ev.all().iter().any(|e| matches!(e, Event::Closed { .. })),
        "closed for good"
    );
    assert_eq!(c.transport(), Some(Transport::WebSocket));
    // Turned on again: the WebSocket session is told (`link`), and back on QUIC within
    // seconds (1–5 s), not at its next `link_retry_s` (60), the same session (lab
    // 595(e): it stayed on the WebSocket).
    let n = ev.all().len();
    let t0 = std::time::Instant::now();
    let (st, _, v) = srv.http("POST", "/voice/api/settings", &json!({"link": true}));
    assert_eq!(st, 200, "{v}");
    let (i, _) = ev.wait("back on QUIC", n, Duration::from_secs(10), |e| {
        matches!(e, Event::Connected(Transport::Quic))
    });
    let (_, resumed, hello) = ev.hello(i);
    assert!(resumed, "{hello}");
    assert_eq!(hello["sid"], first["sid"]);
    assert!(t0.elapsed() < Duration::from_secs(8), "{:?}", t0.elapsed());
    assert_eq!(c.transport(), Some(Transport::Quic));
    c.close();
}

/// A `datagram` site: a handset on QUIC sends its talk as datagrams (once the server
/// confirmed the start: `talking` on with its `n`) and gets the other's as datagrams;
/// both hear all of it.
#[test]
fn a_datagram_site_carries_talk_as_datagrams_both_ways() {
    let srv = Server::start();
    let (st, _, v) = srv.http(
        "POST",
        "/voice/api/settings",
        &json!({"latency": "datagram"}),
    );
    assert_eq!(st, 200, "{v}");
    let crew = srv.channel("Crew");
    let _link = link_listener(&srv);
    let qa = srv.provision("Truck 1");
    let mut extra = quic_of(&qa);
    extra["transport"] = json!("quic");
    let (q, qe) = client(&qa, extra);
    let qb = srv.provision("Truck 2");
    let mut extra = quic_of(&qb);
    extra["transport"] = json!("quic");
    let (r, re) = client(&qb, extra);
    for ev in [&qe, &re] {
        ev.wait("on QUIC", 0, S5, |e| {
            matches!(e, Event::Connected(Transport::Quic))
        });
        let (_, _, hello) = ev.hello(0);
        assert_eq!(hello["latency"], "datagram", "{hello}");
    }
    q.join(crew, None);
    r.join(crew, None);
    for ev in [&qe, &re] {
        ev.wait(
            "joined",
            0,
            S5,
            |e| matches!(e, Event::Joined { channel, .. } if *channel == crew),
        );
    }
    for (talker, tev, listener) in [(&q, &qe, &r), (&r, &re, &q)] {
        let ear = Ear::start(listener.clone());
        let n = tev.all().len();
        let before = listener.stats();
        talker.talk_start(crew);
        tev.wait("talk on", n, S5, |e| {
            matches!(e, Event::Talk { on: true, .. })
        });
        speak(talker, 600);
        talker.talk_stop();
        std::thread::sleep(Duration::from_millis(600));
        let loud = block_rms(&ear.samples())
            .iter()
            .filter(|&&r| r > 0.1)
            .count();
        assert!(loud >= 25, "{loud} loud blocks for 30 sent");
        let (t, l) = (talker.stats(), listener.stats());
        // 60 packets of 10 ms; the first few may go on the stream before `talking` on.
        assert!(t.datagrams_out >= 50, "{t:?}");
        assert!(l.datagrams_in - before.datagrams_in >= 50, "{l:?}");
        // (Loopback: in order; the switch from the stream may put one or two late.)
        assert!(l.lost + l.late + l.duplicates <= 3, "{l:?}");
    }
}
