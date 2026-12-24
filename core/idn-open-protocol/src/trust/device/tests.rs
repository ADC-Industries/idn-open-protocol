//! Tests of the device side's trust connections and tracked sessions.

use super::*;

#[test]
fn trust_connections_notice_a_vanished_authority() {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let s = trust_socket(l.local_addr().unwrap()).unwrap();
    assert!(socket2::SockRef::from(&s).keepalive().unwrap());
    assert_eq!(
        s.write_timeout().unwrap(),
        Some(crate::transport::WRITE_TIMEOUT)
    );
}

#[test]
fn checking_a_tracked_session_never_disturbs_its_reader() {
    check_never_disturbs(session_alive);
}

/// A blocking reader takes 2000 bytes trickling in while `alive` checks a dup of its
/// socket over and over: none of its reads may fail, and a closed peer is noticed.
fn check_never_disturbs(alive: fn(&TcpStream) -> bool) {
    use std::io::{Read, Write};
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut peer = TcpStream::connect(l.local_addr().unwrap()).unwrap();
    let (live, _) = l.accept().unwrap();
    let tracked = live.try_clone().unwrap();
    let reader = std::thread::spawn(move || {
        let mut live = live;
        let mut b = [0u8; 2000];
        live.read_exact(&mut b)
    });
    let writer = std::thread::spawn(move || {
        for i in 0..2000u32 {
            peer.write_all(&[i as u8]).unwrap();
            std::thread::sleep(Duration::from_micros(200));
        }
        peer
    });
    while !reader.is_finished() {
        assert!(alive(&tracked));
    }
    reader
        .join()
        .unwrap()
        .expect("the session's reads never fail");
    drop(writer.join().unwrap());
    let end = std::time::Instant::now() + Duration::from_secs(2);
    while alive(&tracked) && std::time::Instant::now() < end {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!alive(&tracked), "a closed session is forgotten");
}

#[test]
fn every_trust_state_round_trips_through_its_name() {
    let all = [
        TrustState::Starting,
        TrustState::NoAuthority,
        TrustState::WaitingForPairing,
        TrustState::Pending {
            code: "482913".into(),
        },
        TrustState::ConfirmCode {
            code: "482913".into(),
        },
        TrustState::CodeNeeded,
        TrustState::CodeAccepted,
        TrustState::WrongCode { left: 3 },
        TrustState::CodeExpired,
        TrustState::Enrolled { connected: true },
        TrustState::Denied,
        TrustState::Revoked,
        TrustState::Error("no route".into()),
    ];
    let names: Vec<&str> = all.iter().map(TrustState::name).collect();
    assert_eq!(
        names,
        TrustState::NAMES,
        "NAMES lists every state, in order"
    );
    for s in &all {
        let value = |k: &str| match (s, k) {
            (TrustState::Pending { code } | TrustState::ConfirmCode { code }, "code") => {
                Some(code.as_str())
            }
            (TrustState::Enrolled { connected: true }, "connected") => Some("true"),
            (TrustState::WrongCode { .. }, "left") => Some("3"),
            (TrustState::Error(e), "error") => Some(e.as_str()),
            _ => None,
        };
        assert_eq!(TrustState::from_name(s.name(), value).as_ref(), Some(s));
    }
    assert_eq!(TrustState::from_name("waiting_for_pairing", |_| None), None);
}

/// State changes nobody takes are bounded: the holders that only read
/// `state` let the queue grow for as long as the process ran.
#[test]
fn unread_state_changes_are_bounded() {
    let dir = std::env::temp_dir().join(format!("idn-trust-events-{}", std::process::id()));
    let e = Enrollment::start(EnrollmentConfig {
        discovery_server: String::new(),
        state_dir: dir.clone(),
        name: "TEST (Events)".into(),
        role: DeviceRole::App,
        passphrase: None,
    })
    .unwrap();
    for i in 0..500 {
        e.set(if i % 2 == 0 {
            TrustState::NoAuthority
        } else {
            TrustState::WaitingForPairing
        });
    }
    let mut n = 0;
    while e.recv(Duration::ZERO).is_some() {
        n += 1;
    }
    assert!(n <= super::state::EVENTS_KEPT, "{n} kept");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A pairing asked through the IDN Node: a ticket the Node doesn't know, or one of a machine
/// in no site, is answered, with the Node's own words; any other refusal, and a request that
/// got no answer, leave it waiting.
#[test]
fn a_ticket_only_ends_when_the_node_no_longer_has_it() {
    use crate::trust::KeyStatus;
    let refusal = |code: &str, text: &str| {
        keys::node_key_status(Err(crate::node::Refused::error(
            &Element::new("error")
                .with_attr("code", code)
                .with_attr("text", text),
        )))
    };
    for (code, text) in [
        ("not_found", "no such pairing"),
        ("no_site", "this machine isn't in a site"),
    ] {
        match refusal(code, text) {
            KeyStatus::Answered(g) => {
                assert!(!g.approved);
                assert_eq!(g.error, text);
            }
            s => panic!("still waiting: {s:?}"),
        }
    }
    for code in ["needs_approval", "not_running", "internal", "new_word"] {
        assert_eq!(
            refusal(code, "not now"),
            KeyStatus::Waiting { code_wrong: false },
            "{code}"
        );
    }
    for kind in [io::ErrorKind::TimedOut, io::ErrorKind::NotConnected] {
        assert_eq!(
            keys::node_key_status(Err(io::Error::new(kind, "no answer"))),
            KeyStatus::Waiting { code_wrong: false }
        );
    }
}
