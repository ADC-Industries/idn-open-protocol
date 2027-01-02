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
    // (With a report on its way no keepalive probe is sent.)
    #[cfg(target_os = "linux")]
    assert_eq!(
        socket2::SockRef::from(&s).tcp_user_timeout().unwrap(),
        Some(crate::transport::UNACKNOWLEDGED)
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

/// A server whose name can't be looked up at the start is no failed start: the membership
/// says why, and goes to the server by itself once the name is known.
#[test]
fn a_server_name_not_known_yet_is_looked_up_again() {
    use crate::discovery::ds::TEST_NAMES;
    let dir = idn_common::testing::TempDir::new("idn-trust-lookup");
    let name = "authority-not-known-yet.test";
    TEST_NAMES.lock_ok().insert(name.into(), None);
    let e = Enrollment::start(EnrollmentConfig {
        discovery_server: name.into(),
        state_dir: dir.to_path_buf(),
        name: "TEST (Lookup)".into(),
        role: DeviceRole::App,
        passphrase: None,
    })
    .unwrap();
    let wait = |what: &str, done: &dyn Fn() -> bool| {
        let end = Instant::now() + Duration::from_secs(20);
        while !done() {
            assert!(Instant::now() < end, "{what}: {:?}", e.state());
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    wait("said", &|| e.lookup_error().is_some());
    wait(
        "in the state",
        &|| matches!(e.state(), TrustState::Error(why) if why.contains(name)),
    );
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.set_nonblocking(true).unwrap();
    TEST_NAMES
        .lock_ok()
        .insert(name.into(), Some(l.local_addr().unwrap()));
    wait("connected to", &|| l.accept().is_ok());
    assert_eq!(e.lookup_error(), None);
    drop(e);
    TEST_NAMES.lock_ok().remove(name);
}

/// A membership held from its files alone whose certificate can't be read at the start says
/// so, and is enrolled once it can.
#[test]
fn a_certificate_not_readable_at_the_start_is_looked_at_again() {
    use crate::trust::pki::Ca;
    let dir = idn_common::testing::TempDir::new("idn-trust-unread");
    let ca = Ca::from_key(KeyFile::generate().unwrap()).unwrap();
    std::fs::write(dir.path().join("ca.crt"), ca.cert_der()).unwrap();
    // (A folder in the file's place: there, and not readable.)
    let cert = dir.path().join("device.crt");
    std::fs::create_dir(&cert).unwrap();
    let e = Enrollment::start(EnrollmentConfig {
        discovery_server: String::new(),
        state_dir: dir.path().to_path_buf(),
        name: "TEST (Files)".into(),
        role: DeviceRole::App,
        passphrase: None,
    })
    .unwrap();
    let TrustState::Error(why) = e.state() else {
        panic!("{:?}", e.state());
    };
    assert!(why.contains("can't be read"), "{why}");
    std::fs::remove_dir(&cert).unwrap();
    std::fs::write(&cert, ca.cert_der()).unwrap();
    idn_common::testing::wait_for("the certificate", Duration::from_secs(20), || {
        e.state() == TrustState::Enrolled { connected: false }
    });
    assert!(e.creds().is_some());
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

/// The site's options: a document older than the one held is not taken (sent again by
/// someone, or late), nor is another site's kept: a site joined later starts again from its
/// own, whatever its version.
#[test]
fn an_older_options_document_is_not_taken_but_a_new_sites_is() {
    use crate::trust::options::{OptionScope, SiteOptions};
    use crate::trust::pki::Ca;
    let dir = idn_common::testing::TempDir::new("idn-trust-options");
    let doc = |version: u64, quality: &str| {
        let mut o = SiteOptions::default();
        o.set(&OptionScope::Site, "quality", quality, "").unwrap();
        o.version = version;
        o
    };
    let join = |ca: &Ca| {
        let key = KeyFile::load_or_create(&dir.join("device.key")).unwrap();
        let (cert, _) = ca.issue(&key.spki(), "TEST (Options)", "app").unwrap();
        install_issued(&dir, &ca.cert_der(), &cert).unwrap();
        Enrollment::start(EnrollmentConfig {
            discovery_server: String::new(),
            state_dir: dir.to_path_buf(),
            name: "TEST (Options)".into(),
            role: DeviceRole::App,
            passphrase: None,
        })
        .unwrap()
    };
    let a = Ca::from_key(KeyFile::generate().unwrap()).unwrap();
    let e = join(&a);
    e.apply_options(&doc(5, "80").to_element());
    assert_eq!(*e.options(), doc(5, "80"));
    for (version, quality) in [(4, "10"), (5, "20")] {
        e.apply_options(&doc(version, quality).to_element());
        assert_eq!(*e.options(), doc(5, "80"), "version {version} taken");
    }
    e.apply_options(&doc(6, "70").to_element());
    assert_eq!(*e.options(), doc(6, "70"));
    // The newest is the one in the folder, with its site.
    let kept = |f: &str| std::fs::read_to_string(dir.join(f)).unwrap();
    assert_eq!(
        SiteOptions::from_xml(&kept("options.xml")),
        Some(doc(6, "70"))
    );
    assert_eq!(kept("options.ca"), a.fingerprint());
    drop(e);
    let b = Ca::from_key(KeyFile::generate().unwrap()).unwrap();
    let e = join(&b);
    let (ca, held) = e.site_options().unwrap();
    assert_eq!((ca, held.version), (b.fingerprint(), 0), "the old site's");
    e.apply_options(&doc(2, "60").to_element());
    assert_eq!(*e.options(), doc(2, "60"));
    e.apply_options(&doc(1, "50").to_element());
    assert_eq!(*e.options(), doc(2, "60"));
}

/// What became of a connection a device made to a stand-in for its authority.
#[derive(Debug, PartialEq)]
enum Seen {
    /// Closed after the hello's answer.
    Closed,
    /// Its TLS session refused by the device.
    Refused,
    /// TLS completed: the device took the stand-in for its authority.
    Taken,
}

/// What this device holds and its site doesn't goes up the trust connection: once a
/// connection, again when it grows, and not at all while the site has as much.
#[test]
fn the_revocations_held_are_offered_to_a_site_that_lacks_them() {
    use crate::trust::pki::Ca;
    let dir = idn_common::testing::TempDir::new("idn-trust-offer");
    let ca = Ca::from_key(KeyFile::generate().unwrap()).unwrap();
    let key = KeyFile::load_or_create(&dir.join("device.key")).unwrap();
    let (cert, _) = ca.issue(&key.spki(), "Booth", "app").unwrap();
    install_issued(&dir, &ca.cert_der(), &cert).unwrap();
    let old = ca.crl(5, &[vec![0x11; 16]]).unwrap();
    std::fs::write(dir.join("crl.der"), &old).unwrap();
    let e = Enrollment::start(EnrollmentConfig {
        discovery_server: String::new(),
        state_dir: dir.to_path_buf(),
        name: "Booth".into(),
        role: DeviceRole::App,
        passphrase: None,
    })
    .unwrap();
    let creds = e.creds().unwrap();
    // The trust connection's other end.
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    *e.trust_writer.lock_ok() = Some(TcpStream::connect(l.local_addr().unwrap()).unwrap());
    let (mut site, _) = l.accept().unwrap();
    site.set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut heard = || {
        let m = proto::recv(&mut site).unwrap().unwrap();
        (m.name.clone(), m.attr("crl").and_then(unb64))
    };
    let comes = |der: &[u8]| {
        assert!(e.apply_crl(&creds, der).unwrap());
        e.site_has_crl(&creds, der);
    };
    // (After each, something else said: what is heard first tells whether a list went.)
    let restored = ca.crl(9, &[]).unwrap();
    comes(&restored);
    comes(&restored);
    e.trust_send("<idn_directory/>");
    let held = [restored, old.clone()].concat();
    assert_eq!(heard(), ("idn_crl".to_owned(), Some(held)));
    assert_eq!(heard().0, "idn_directory", "once");
    // Grown by a list from elsewhere (the link, into the folder).
    let more = ca.crl(8, &[vec![0x22; 16]]).unwrap();
    std::fs::write(dir.join("crl.der"), &more).unwrap();
    e.reload_crl();
    let (name, got) = heard();
    assert_eq!(name, "idn_crl");
    assert_eq!(
        creds.anchor.read_crl(&got.unwrap()).unwrap().serials.len(),
        2
    );
    // The site's list has it all: nothing to offer.
    comes(&ca.crl(10, &[vec![0x11; 16], vec![0x22; 16]]).unwrap());
    e.trust_send("<idn_directory/>");
    assert_eq!(heard().0, "idn_directory");
}

/// A stand-in at a Discovery Server's address: shows `ca` (public: anyone has it) and
/// serves TLS with `creds`. What becomes of each connection goes to the receiver, and with
/// `keep` the TLS session to it, still open.
fn stand_in(
    ca: Vec<u8>,
    creds: Arc<DeviceCreds>,
    keep: Option<std::sync::mpsc::Sender<TcpStream>>,
) -> (SocketAddr, std::sync::mpsc::Receiver<Seen>) {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for s in l.incoming() {
            let mut s = s.unwrap();
            s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let next = |s: &mut TcpStream| proto::recv_into(s, &mut Vec::new(), proto::MAX_PLAIN);
            if !matches!(next(&mut s), Ok(Some(m)) if m.name == "idn_trust") {
                continue;
            }
            let ok = Element::new("idn_trust_ok")
                .with_attr("version", "2")
                .with_attr("ca", &b64(&ca));
            proto::send(&mut s, &ok.to_xml()).unwrap();
            let seen = match next(&mut s) {
                Ok(Some(m)) if m.name == "idn_starttls" => {
                    proto::send(&mut s, "<idn_starttls_ok/>").unwrap();
                    let config = creds.server_config(proto::TRUST_ALPN).unwrap();
                    let conn = rustls::ServerConnection::new(Arc::new(config)).unwrap();
                    match crate::secure::wrap(s, rustls::Connection::Server(conn)) {
                        Ok(tls) => {
                            if let Some(k) = &keep {
                                let _ = k.send(tls);
                            }
                            Seen::Taken
                        }
                        Err(_) => Seen::Refused,
                    }
                }
                _ => Seen::Closed,
            };
            if tx.send(seen).is_err() {
                return;
            }
        }
    });
    (addr, rx)
}

/// An authority that answers is asked again when it is quiet, once, and is there as long as
/// anything comes from it; with nothing for the limit after the question it is gone. One that
/// never answered isn't asked again nor gone, whatever else it says.
#[test]
fn an_authority_that_stops_answering_is_gone() {
    use super::connect::{Presence, Quiet};
    let start = Instant::now();
    let at = |s: u64| start + Duration::from_secs(s);
    let mut p = Presence::new(Duration::from_secs(5), Duration::from_secs(10));
    assert_eq!(p.quiet(0, at(60)), Quiet::Wait, "never answered");
    p.heard(at(60));
    assert_eq!(p.quiet(0, at(600)), Quiet::Wait, "nor by another message");
    p.answered(start);
    assert_eq!(p.quiet(0, at(4)), Quiet::Wait);
    assert_eq!(p.quiet(0, at(5)), Quiet::Ask);
    assert_eq!(p.quiet(0, at(14)), Quiet::Wait, "asked once");
    // Answered late, or something else came: it is there.
    p.heard(at(14));
    assert_eq!(p.quiet(0, at(16)), Quiet::Wait);
    assert_eq!(p.quiet(0, at(19)), Quiet::Ask);
    // A long message still coming counts; one that stopped half-way doesn't.
    assert_eq!(p.quiet(700, at(28)), Quiet::Wait);
    assert_eq!(p.quiet(900, at(32)), Quiet::Wait);
    assert_eq!(p.quiet(900, at(37)), Quiet::Ask);
    assert_eq!(p.quiet(900, at(46)), Quiet::Wait);
    assert_eq!(p.quiet(900, at(47)), Quiet::Gone);
}

/// An enrolled device in a session with a stand-in for its authority, which it asks after
/// 100 ms of quiet and gives `limit`: the device, the stand-in's end, and the session's thread.
#[allow(clippy::type_complexity)]
fn watched_session(
    dir: &std::path::Path,
    limit: Duration,
) -> (
    Arc<Enrollment>,
    TcpStream,
    std::thread::JoinHandle<io::Result<()>>,
) {
    use crate::trust::pki::Ca;
    let site = Ca::from_key(KeyFile::generate().unwrap()).unwrap();
    let key = KeyFile::generate().unwrap();
    let (cert_der, _) = site.issue(&key.spki(), "Site", "authority").unwrap();
    let authority = Arc::new(DeviceCreds {
        key,
        cert_der,
        anchor: Arc::new(Anchor::new(site.cert_der()).unwrap()),
    });
    let key = KeyFile::load_or_create(&dir.join("device.key")).unwrap();
    let (cert, _) = site.issue(&key.spki(), "Booth", "app").unwrap();
    install_issued(dir, &site.cert_der(), &cert).unwrap();
    let e = Enrollment::start(EnrollmentConfig {
        discovery_server: String::new(),
        state_dir: dir.to_path_buf(),
        name: "Booth".into(),
        role: DeviceRole::App,
        passphrase: None,
    })
    .unwrap();
    let (keep, kept) = std::sync::mpsc::channel();
    let (addr, _seen) = stand_in(site.cert_der(), authority, Some(keep));
    let (e2, creds) = (e.clone(), e.creds().unwrap());
    let session = std::thread::spawn(move || {
        let presence = super::connect::Presence::new(Duration::from_millis(100), limit);
        e2.session_while(addr, creds, presence)
    });
    let tls = kept.recv_timeout(Duration::from_secs(20)).unwrap();
    tls.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    (e, tls, session)
}

/// A session whose authority answers goes on; once it stops answering, its connection still
/// open, the device ends the session itself. On every system: nothing here is TCP's doing.
#[test]
fn a_session_ends_when_the_authority_stops_answering() {
    let dir = idn_common::testing::TempDir::new("idn-trust-silent");
    let limit = Duration::from_secs(3);
    let (e, mut tls, session) = watched_session(&dir, limit);
    let asked = |tls: &mut TcpStream| {
        while proto::recv(tls).unwrap().expect("open").name != proto::PING {}
    };
    let mut last = Instant::now();
    for _ in 0..2 {
        asked(&mut tls);
        last = Instant::now();
        proto::send(&mut tls, &Element::new(proto::PING_ANSWERED).to_xml()).unwrap();
    }
    asked(&mut tls);
    assert!(!session.is_finished(), "answered: it goes on");
    let r = session.join().unwrap();
    assert!(last.elapsed() >= limit, "{:?}", last.elapsed());
    let why = r.unwrap_err().to_string();
    assert!(why.contains("doesn't answer any more"), "{why}");
    // Its end of the connection is closed.
    while let Ok(Some(_)) = proto::recv(&mut tls) {}
    e.close();
}

/// An authority that doesn't know the question is asked once, as the session starts, and its
/// session goes on however long it is quiet, until the connection ends.
#[test]
fn a_session_goes_on_with_an_authority_that_never_answers() {
    let dir = idn_common::testing::TempDir::new("idn-trust-unasked");
    let (e, mut tls, session) = watched_session(&dir, Duration::from_millis(100));
    // (The device looks once a second: well past its question and the limit.)
    let end = Instant::now() + Duration::from_secs(4);
    tls.set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    // Another message of its changes nothing.
    proto::send(&mut tls, "<idn_directory_change/>").unwrap();
    let (mut partial, mut asked) = (Vec::new(), 0);
    while Instant::now() < end {
        match proto::recv_into(&mut tls, &mut partial, proto::MAX_MESSAGE) {
            Ok(m) => asked += usize::from(m.expect("open").name == proto::PING),
            Err(e) => assert!(crate::transport::is_poll_timeout(&e), "{e}"),
        }
    }
    assert_eq!(asked, 1);
    assert!(!session.is_finished());
    drop(tls);
    let _ = session.join().unwrap();
    e.close();
}

/// An enrolled device speaks to its own site's authority only: not to one of another CA at
/// the address, nor to a member of the site that shows the site's CA and its own
/// certificate. The same for its dedicated streams.
#[test]
fn a_session_goes_to_the_sites_own_authority_only() {
    use crate::trust::pki::Ca;
    let dir = idn_common::testing::TempDir::new("idn-trust-stand-in");
    let site = Ca::from_key(KeyFile::generate().unwrap()).unwrap();
    let other = Ca::from_key(KeyFile::generate().unwrap()).unwrap();
    let creds = |kind: &str| {
        let key = KeyFile::generate().unwrap();
        let (cert_der, _) = site.issue(&key.spki(), "Someone", kind).unwrap();
        Arc::new(DeviceCreds {
            key,
            cert_der,
            anchor: Arc::new(Anchor::new(site.cert_der()).unwrap()),
        })
    };
    let member = creds("app");
    let wait = Duration::from_secs(20);
    for (n, ca, as_kind, want) in [
        (0, other.cert_der(), &member, Seen::Closed),
        (1, site.cert_der(), &member, Seen::Refused),
        // (The authority itself is taken: the stand-in works.)
        (2, site.cert_der(), &creds("authority"), Seen::Taken),
    ] {
        let (addr, seen) = stand_in(ca, as_kind.clone(), None);
        let why = match want {
            Seen::Closed => "a different site authority",
            Seen::Refused => "not the site authority",
            Seen::Taken => "",
        };
        let ended = |e: Option<io::Error>| {
            let e = e.map(|e| e.to_string()).unwrap_or_default();
            assert!(e.contains(why), "{n}: {e}");
        };
        let enrolled = |name: &str, server: String| {
            let state_dir = dir.join(format!("{name}{n}"));
            std::fs::create_dir_all(&state_dir).unwrap();
            let key = KeyFile::load_or_create(&state_dir.join("device.key")).unwrap();
            let (cert, _) = site.issue(&key.spki(), name, "app").unwrap();
            install_issued(&state_dir, &site.cert_der(), &cert).unwrap();
            Enrollment::start(EnrollmentConfig {
                discovery_server: server,
                state_dir,
                name: name.into(),
                role: DeviceRole::App,
                passphrase: None,
            })
            .unwrap()
        };
        let e = enrolled("session", String::new());
        let r = e.session(addr, e.creds().unwrap());
        assert_eq!(seen.recv_timeout(wait).unwrap(), want, "a session: {r:?}");
        ended(r.err());
        // A stream: only a connected device opens one, so told that it is.
        let e = enrolled("stream", addr.to_string());
        let first = Element::new("idn_screen");
        let r = loop {
            e.set(TrustState::Enrolled { connected: true });
            match e.open_stream(&first) {
                // (Its own session's end said "not connected" in between.)
                Err(e) if e.kind() == io::ErrorKind::NotConnected => {}
                r => break r,
            }
        };
        // (Its session's connections and the stream's.)
        for _ in 0..2 {
            assert_eq!(seen.recv_timeout(wait).unwrap(), want, "a stream: {r:?}");
        }
        // (No stand-in here answers a stream, the authority neither.)
        assert!(r.is_err());
        ended(r.err());
    }
}
