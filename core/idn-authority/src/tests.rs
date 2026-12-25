//! Tests of the site authority.

use super::*;

/// A machine's alert as its Node sends it: the event's name and fields apart from the
/// text, control characters gone, fields that are no JSON object left out.
#[test]
fn an_alert_is_read_with_its_event() {
    let m = Element::new("idn_node_alert")
        .with_attr("at", "3000")
        .with_attr("app", "idn-switcher")
        .with_attr("level", "warning")
        .with_attr("event", "lost")
        .with_attr("detail", r#"{"input":3}"#)
        .with_text("Cam 3\tlost\n");
    let a = MachineAlert::read("abc", &m);
    assert_eq!(
        (a.at, a.fingerprint.as_str(), a.app.as_str()),
        (3000, "abc", "idn-switcher")
    );
    assert_eq!(
        (a.level.as_str(), a.text.as_str(), a.event.as_str()),
        ("warning", "Cam 3 lost ", "lost")
    );
    assert_eq!(a.detail["input"], 3);
    // A plain one; fields that aren't an object.
    let plain = Element::new("idn_node_alert")
        .with_attr("detail", "[1]")
        .with_text("t");
    let a = MachineAlert::read("abc", &plain);
    assert_eq!((a.at, a.event.as_str()), (0, ""));
    assert_eq!(a.detail, serde_json::json!({}));
}

/// Alerts that come before anyone takes them are held (the newest 1000), given first and
/// in order; from then on each as it comes.
#[test]
fn alerts_wait_for_who_takes_them() {
    let alert = |k: u64| {
        let m = Element::new("idn_node_alert")
            .with_attr("at", &k.to_string())
            .with_text("t");
        MachineAlert::read("abc", &m)
    };
    let to = alerts::Alerts::default();
    for k in 0..1001 {
        to.tell(alert(k));
    }
    let got: Arc<Mutex<Vec<u64>>> = Arc::default();
    let g = got.clone();
    to.set(Arc::new(move |a: MachineAlert| g.lock_ok().push(a.at)));
    to.tell(alert(5000));
    let got = got.lock_ok();
    assert_eq!(got.len(), 1001);
    assert_eq!((got[0], got[999], got[1000]), (1, 1000, 5000));
}

/// One machine's alert that takes long to be taken holds up nobody else: another machine's is
/// taken meanwhile, and its own next ones wait without holding who brings them, in order.
#[test]
fn a_slow_alert_holds_up_its_own_machine_only() {
    use std::sync::mpsc::channel;
    let alert = |fingerprint: &str, k: u64| {
        let m = Element::new("idn_node_alert").with_attr("at", &k.to_string());
        MachineAlert::read(fingerprint, &m)
    };
    let to = Arc::new(alerts::Alerts::default());
    let (took, taken) = channel();
    let (go, wait) = channel::<()>();
    let wait = Mutex::new(wait);
    to.set(Arc::new(move |a: MachineAlert| {
        took.send((a.fingerprint, a.at)).unwrap();
        if a.at == 1 {
            let _ = wait.lock_ok().recv();
        }
    }));
    let next = || taken.recv_timeout(Duration::from_secs(10)).unwrap();
    let (slow, first) = (to.clone(), alert("slow", 1));
    let t = std::thread::spawn(move || slow.tell(first));
    assert_eq!(next(), ("slow".to_owned(), 1));
    to.tell(alert("slow", 2));
    to.tell(alert("slow", 3));
    to.tell(alert("other", 4));
    assert_eq!(next(), ("other".to_owned(), 4));
    go.send(()).unwrap();
    assert_eq!(next(), ("slow".to_owned(), 2));
    assert_eq!(next(), ("slow".to_owned(), 3));
    t.join().unwrap();
    to.tell(alert("slow", 5));
    assert_eq!(next(), ("slow".to_owned(), 5));
}

/// One join over a fresh connection to `a`: the status the authority answers.
fn join_state(a: &Authority, join: &Element) -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
    let (s, _) = l.accept().unwrap();
    let a2 = a.clone();
    let t = std::thread::spawn(move || a2.serve(s));
    let _ok = proto::recv_into(&mut c, &mut Vec::new(), proto::MAX_PLAIN).unwrap();
    proto::send(&mut c, &join.to_xml()).unwrap();
    let st = proto::recv_into(&mut c, &mut Vec::new(), proto::MAX_PLAIN)
        .unwrap()
        .and_then(|e| e.attr("state").map(str::to_owned))
        .unwrap_or_default();
    drop(c);
    let _ = t.join();
    st
}

#[test]
fn a_passphrase_proof_is_good_once_and_for_its_own_name() {
    let dir = idn_common::testing::TempDir::new("auth-proof");
    let a = Authority::open(AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: Some("St Mark".into()),
    })
    .unwrap();
    let site = idn_open_protocol::secure::SiteKey::from_passphrase("St Mark").unwrap();
    let ca = a.0.ca.key().spki();
    let dev = KeyFile::generate().unwrap();
    let spki = dev.spki();
    let now = idn_common::epoch::secs();
    let join = |name: &str, mac_name: &str, at: u64, second: bool| {
        let mut e = Element::new("idn_join")
            .with_attr("name", name)
            .with_attr("kind", "app")
            .with_attr("key", &b64(&spki));
        if second {
            e = e.with_attr("psk_at", &at.to_string()).with_attr(
                "psk_mac2",
                &b64(&site.join_mac2(&spki, &ca, mac_name, "app", at)),
            );
        }
        e
    };
    let good = join("Cam (App)", "Cam (App)", now, true);
    assert_eq!(join_state(&a, &good), "approved");
    // The same proof again (a replay), the proof under another name, a stale one, and
    // no proof: none is approved by itself (the pairing window is shut).
    assert_eq!(join_state(&a, &good), "closed", "replayed");
    assert_eq!(
        join_state(&a, &join("Evil (App)", "Cam (App)", now + 1, true)),
        "closed",
        "another name"
    );
    assert_eq!(
        join_state(&a, &join("Cam (App)", "Cam (App)", now - 3600, true)),
        "closed",
        "an hour old"
    );
    assert_eq!(
        join_state(&a, &join("Cam (App)", "Cam (App)", now, false)),
        "closed",
        "the first form alone"
    );
}

#[test]
fn revoke_covers_every_certificate_of_the_device() {
    let dir = idn_common::testing::TempDir::new("auth-revoke");
    let a = Authority::open(AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: None,
    })
    .unwrap();
    // The same device key enrolled twice (it joined again after losing its first
    // certificate), plus another device.
    let dev = KeyFile::generate().unwrap();
    let other = KeyFile::generate().unwrap();
    let (_, first) = a.enrol(&dev.spki(), "Cam", "camera").unwrap();
    let (_, second) = a.enrol(&dev.spki(), "Cam", "camera").unwrap();
    a.enrol(&other.spki(), "Other", "camera").unwrap();
    assert_ne!(first.info.serial, second.info.serial);
    a.revoke(&first.info.fingerprint).unwrap();
    {
        let st = a.0.lists.lock_ok();
        let fp = &first.info.fingerprint;
        assert!(
            st.devices
                .iter()
                .filter(|r| &r.info.fingerprint == fp)
                .all(|r| r.revoked)
        );
        assert!(
            st.devices
                .iter()
                .any(|r| r.info.name == "Other" && !r.revoked)
        );
        let (_, crl) = x509_parser::parse_x509_crl(&st.crl_der).unwrap();
        assert_eq!(
            crl.iter_revoked_certificates().count(),
            2,
            "both serials listed"
        );
    }
    // Revoking again finds nothing active.
    assert!(a.revoke(&first.info.fingerprint).is_err());
}

#[test]
fn a_device_that_left_can_still_be_denied() {
    let dir = idn_common::testing::TempDir::new("auth-deny-left");
    let a = Authority::open(AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: None,
    })
    .unwrap();
    let dev = KeyFile::generate().unwrap();
    let (_, rec) = a.enrol(&dev.spki(), "Cam", "camera").unwrap();
    let fp = rec.info.fingerprint.clone();
    a.leave(&fp).unwrap();
    // Withdrawn: not listed, nothing active to revoke, but the site knows it.
    assert!(a.devices().iter().all(|d| d.fingerprint != fp));
    assert!(!a.has_active_certificate(&fp));
    assert!(a.ever_enrolled(&fp));
    assert!(a.revoke(&fp).is_err());
    assert!(!a.is_denied(&fp), "leaving alone doesn't deny");
    assert_eq!(a.deny_fingerprints(&[fp.as_str()]).unwrap(), 1);
    assert_eq!(a.deny_fingerprints(&[fp.as_str()]).unwrap(), 0, "once");
    assert!(a.is_denied(&fp));
    assert!(a.enrol_approved(&dev.spki(), "Cam", "app").is_err());
    // Kept across a restart.
    drop(a);
    let a = Authority::open(AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: None,
    })
    .unwrap();
    assert!(a.is_denied(&fp));
}

#[test]
fn huge_pairing_windows_and_unread_events_are_bounded() {
    let dir = idn_common::testing::TempDir::new("auth-bounds");
    let a = Authority::open(AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: None,
    })
    .unwrap();
    a.open_pairing(Duration::MAX); // used to overflow the clock and poison the lock
    assert!(a.pairing_open());
    a.close_pairing();
    for _ in 0..1000 {
        a.event(AuthorityEvent::JoinCancelled(1));
    }
    assert_eq!(a.0.events.0.lock_ok().len(), MAX_EVENTS);
}

/// A window a caller opened for itself is closed again only while it is still that one: an
/// administrator's opened meanwhile stays open.
#[test]
fn closing_ones_own_pairing_window_leaves_a_newer_one_open() {
    let dir = idn_common::testing::TempDir::new("auth-own-window");
    let a = Authority::open(AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: None,
    })
    .unwrap();
    let mine = a.open_pairing_until(Duration::from_secs(30));
    a.close_pairing_opened(mine);
    assert!(!a.pairing_open(), "its own closed");
    let mine = a.open_pairing_until(Duration::from_secs(30));
    std::thread::sleep(Duration::from_millis(5));
    a.open_pairing(Duration::from_secs(600));
    a.close_pairing_opened(mine);
    assert!(a.pairing_open(), "the administrator's stays");
}

#[test]
fn a_stalled_device_does_not_hold_up_the_authority() {
    use std::time::Instant;
    let dir = idn_common::testing::TempDir::new("auth-stall");
    let a = Authority::open(AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: None,
    })
    .unwrap();
    // An "online device" that never reads: fill its socket buffers, so that the next
    // CRL push blocks until the write timeout.
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let w = TcpStream::connect(l.local_addr().unwrap()).unwrap();
    let _peer = l.accept().unwrap();
    w.set_nonblocking(true).unwrap();
    let junk = vec![0u8; 1 << 16];
    while std::io::Write::write(&mut &w, &junk).is_ok() {}
    w.set_nonblocking(false).unwrap();
    w.set_write_timeout(Some(Duration::from_secs(2))).unwrap();
    a.0.sessions
        .lock_ok()
        .online
        .push(("stalled".into(), 99, Arc::new(Mutex::new(w))));
    let pusher = {
        let a = a.clone();
        std::thread::spawn(move || a.reissue_crl())
    };
    std::thread::sleep(Duration::from_millis(300)); // the push is blocked by now
    let t = Instant::now();
    let _ = a.devices();
    a.open_pairing(Duration::from_secs(1));
    assert!(
        t.elapsed() < Duration::from_millis(200),
        "{:?}",
        t.elapsed()
    );
    pusher.join().unwrap().unwrap();
    assert!(
        a.0.sessions.lock_ok().online.is_empty(),
        "the stalled device was dropped"
    );
}

/// The authority's hello answer and its first answer to `join`, for a device saying
/// `hello` (§E.10.2, §E.10.10).
fn answers(a: &Authority, hello: &str, join: &Element) -> (Element, Element) {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
    let (s, _) = l.accept().unwrap();
    let (a2, h) = (a.clone(), hello.to_owned());
    let t = std::thread::spawn(move || a2.serve_hello(s, &h));
    let ok = proto::recv_into(&mut c, &mut Vec::new(), proto::MAX_PLAIN)
        .unwrap()
        .unwrap();
    proto::send(&mut c, &join.to_xml()).unwrap();
    let first = proto::recv_into(&mut c, &mut Vec::new(), proto::MAX_PLAIN)
        .unwrap()
        .unwrap();
    drop(c);
    let _ = t.join();
    (ok, first)
}

#[test]
fn devices_are_told_the_join_mode_and_version_1_is_not_served() {
    let dir = idn_common::testing::TempDir::new("auth-hello");
    let a = Authority::open(AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: None,
    })
    .unwrap();
    let dev = KeyFile::generate().unwrap();
    let join = Element::new("idn_join")
        .with_attr("name", "Lobby (App)")
        .with_attr("kind", "app")
        .with_attr("key", &b64(&dev.spki()));
    const V2: &str = r#"<idn_trust version="2"/>"#;
    a.set_join_mode(idn_open_protocol::trust::JoinMode::CodeOrApproval)
        .unwrap();
    a.open_pairing(Duration::from_secs(60));
    let (ok, first) = answers(&a, V2, &join);
    assert_eq!(ok.attr("version"), Some("2"));
    assert_eq!(ok.attr("join"), Some("code_or_approval"));
    assert_eq!(first.name, "idn_commit");
    // Code and approval: a join without a code is told it needs one.
    a.set_join_mode(idn_open_protocol::trust::JoinMode::CodeAndApproval)
        .unwrap();
    let (_, first) = answers(&a, V2, &join);
    assert_eq!(first.attr("state"), Some("code_needed"));
    // A version 1 hello, or one without a version, gets no answer: the connection is
    // closed.
    for hello in [r#"<idn_trust version="1"/>"#, "<idn_trust/>"] {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (s, _) = l.accept().unwrap();
        let (a2, h) = (a.clone(), hello.to_owned());
        std::thread::spawn(move || a2.serve_hello(s, &h))
            .join()
            .unwrap();
        assert!(
            matches!(
                proto::recv_into(&mut c, &mut Vec::new(), proto::MAX_PLAIN),
                Ok(None) | Err(_)
            ),
            "{hello}"
        );
    }
}

#[test]
fn join_names_cannot_carry_terminal_controls() {
    assert_eq!(
        display_name("Stage \x1b[2J\x1b]0;x\x07left"),
        "Stage  [2J ]0;x left"
    );
    assert_eq!(
        display_name("a\u{202e}gnp.exe\r\napproved"),
        "a gnp.exe  approved"
    );
    assert_eq!(display_name(&"é".repeat(500)).chars().count(), MAX_NAME);
    assert_eq!(display_name("  Lobby TV  "), "Lobby TV");
}

/// A join relayed by the site gateway is limited and listed under the address the gateway
/// vouches for, never under one an ordinary client claims, one signed by a machine that
/// isn't the site's (or no longer is), or one vouched for before (§E.10.10).
#[test]
fn a_gateways_relayed_address_is_believed_and_no_one_elses() {
    let dir = idn_common::testing::TempDir::new("auth-relayed");
    let a = Authority::open(AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: None,
    })
    .unwrap();
    let gw = KeyFile::generate().unwrap();
    let (gw_cert, _) = a.enrol_approved(&gw.spki(), "Gateway", "app").unwrap();
    a.set_join_mode(idn_open_protocol::trust::JoinMode::CodeOrApproval)
        .unwrap();
    a.issue_join_code("test").unwrap();
    // Address A has used up its wrong codes; this machine's own (127.0.0.1) hasn't.
    let far: IpAddr = "203.0.113.7".parse().unwrap();
    {
        let now = idn_common::epoch::secs();
        let mut st = a.0.joins.lock_ok();
        for _ in 0..idn_open_protocol::trust::codes::ADDRESS_FAILS {
            st.codes.note_fail(Some(far), now);
        }
    }
    let dev = KeyFile::generate().unwrap();
    let join = Element::new("idn_join")
        .with_attr("name", "Remote booth")
        .with_attr("kind", "app")
        .with_attr("key", &b64(&dev.spki()))
        .with_attr("nd", &b64(&[7u8; 32]))
        .with_attr("pake", &b64(&[0x41u8; 33]));
    let state = |hello: &str| {
        let (_, first) = answers(&a, hello, &join);
        first.attr("state").unwrap_or_default().to_owned()
    };
    let plain = Element::new("idn_trust").with_attr("version", "2");
    // A member neither named a gateway nor marked a pairing relay: its word isn't taken.
    let unmarked = proto::vouched(&plain, &gw, &gw_cert, far).unwrap().to_xml();
    assert_ne!(state(&unmarked), "code_limited");
    a.set_relay(&gw.fingerprint(), true).unwrap();
    // Vouched for by the gateway: the far address's limit applies.
    let good = proto::vouched(&plain, &gw, &gw_cert, far).unwrap().to_xml();
    assert_eq!(state(&good), "code_limited");
    // The same vouching again (a replay) is ignored: the connection's own address.
    assert_ne!(state(&good), "code_limited");
    // An ordinary client saying it is from there, unsigned.
    let claimed = plain
        .clone()
        .with_attr("relayed_from", "203.0.113.7")
        .to_xml();
    assert_ne!(state(&claimed), "code_limited");
    // Signed by a machine of another site.
    let other_dir = idn_common::testing::TempDir::new("auth-relayed-other");
    let other = Authority::open(AuthorityConfig {
        state_dir: other_dir.to_path_buf(),
        passphrase: None,
    })
    .unwrap();
    let stranger = KeyFile::generate().unwrap();
    let (stranger_cert, _) = other
        .enrol_approved(&stranger.spki(), "Stranger", "app")
        .unwrap();
    let foreign = proto::vouched(&plain, &stranger, &stranger_cert, far)
        .unwrap()
        .to_xml();
    assert_ne!(state(&foreign), "code_limited");
    // The gateway's certificate with another machine's key signing.
    let forged = proto::vouched(&plain, &stranger, &gw_cert, far)
        .unwrap()
        .to_xml();
    assert_ne!(state(&forged), "code_limited");
    // A pending join is listed under the vouched-for address.
    a.set_join_mode(idn_open_protocol::trust::JoinMode::Approval)
        .unwrap();
    a.open_pairing(Duration::from_secs(60));
    let near: IpAddr = "198.51.100.20".parse().unwrap();
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
    let (s, _) = l.accept().unwrap();
    let hello = proto::vouched(&plain, &gw, &gw_cert, near)
        .unwrap()
        .to_xml();
    let a2 = a.clone();
    let t = std::thread::spawn(move || a2.serve_hello(s, &hello));
    let mut buf = Vec::new();
    let mut next = |c: &mut TcpStream| {
        proto::recv_into(c, &mut buf, proto::MAX_PLAIN)
            .unwrap()
            .unwrap()
    };
    assert_eq!(next(&mut c).name, "idn_trust_ok");
    let ask = Element::new("idn_join")
        .with_attr("name", "Remote booth")
        .with_attr("kind", "app")
        .with_attr("key", &b64(&dev.spki()));
    proto::send(&mut c, &ask.to_xml()).unwrap();
    let commit = next(&mut c);
    assert_eq!(commit.name, "idn_commit");
    let proof = proto::join_proof(
        &dev.spki(),
        &a.0.ca.key().spki(),
        &commit.attr("c").and_then(unb64).unwrap(),
        &[9u8; 32],
    );
    proto::send(
        &mut c,
        &Element::new("idn_nonce")
            .with_attr("n", &b64(&[9u8; 32]))
            .with_attr("sig", &b64(&dev.sign(&proof).unwrap()))
            .to_xml(),
    )
    .unwrap();
    assert_eq!(next(&mut c).name, "idn_reveal");
    assert_eq!(next(&mut c).attr("state"), Some("pending"));
    let pending = a.pending();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].address, Some(near));
    a.close_pairing();
    drop(c);
    let _ = t.join();
    // A revoked gateway vouches for no one.
    a.set_join_mode(idn_open_protocol::trust::JoinMode::CodeOrApproval)
        .unwrap();
    a.issue_join_code("test").unwrap();
    a.revoke(&gw.fingerprint()).unwrap();
    let late = proto::vouched(&plain, &gw, &gw_cert, far).unwrap().to_xml();
    assert_ne!(state(&late), "code_limited");
}

/// A join by approval with `dev`'s public key, up to the nonce; signed with `signer`'s
/// key. Gives the device's end and the authority's thread once the nonce is sent.
fn join_to_nonce(
    a: &Authority,
    dev: &KeyFile,
    signer: &KeyFile,
) -> (TcpStream, std::thread::JoinHandle<()>) {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let (s, _) = l.accept().unwrap();
    let a2 = a.clone();
    let t = std::thread::spawn(move || a2.serve_hello(s, r#"<idn_trust version="2"/>"#));
    let mut buf = Vec::new();
    let mut next = |c: &mut TcpStream| {
        proto::recv_into(c, &mut buf, proto::MAX_PLAIN)
            .unwrap()
            .unwrap()
    };
    assert_eq!(next(&mut c).name, "idn_trust_ok");
    let ask = Element::new("idn_join")
        .with_attr("name", "Cam")
        .with_attr("kind", "app")
        .with_attr("key", &b64(&dev.spki()));
    proto::send(&mut c, &ask.to_xml()).unwrap();
    let commit = next(&mut c);
    assert_eq!(commit.name, "idn_commit");
    let proof = proto::join_proof(
        &dev.spki(),
        &a.0.ca.key().spki(),
        &commit.attr("c").and_then(unb64).unwrap(),
        &[9u8; 32],
    );
    proto::send(
        &mut c,
        &Element::new("idn_nonce")
            .with_attr("n", &b64(&[9u8; 32]))
            .with_attr("sig", &b64(&signer.sign(&proof).unwrap()))
            .to_xml(),
    )
    .unwrap();
    (c, t)
}

#[test]
fn a_join_with_another_machines_key_asks_no_one_and_a_deny_spares_a_member() {
    let dir = idn_common::testing::TempDir::new("auth-key-proof");
    let a = Authority::open(AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: None,
    })
    .unwrap();
    a.set_join_mode(idn_open_protocol::trust::JoinMode::Approval)
        .unwrap();
    a.open_pairing(Duration::from_secs(60));
    let member = KeyFile::generate().unwrap();
    a.enrol_approved(&member.spki(), "Cam", "app").unwrap();
    let fp = member.fingerprint();
    // Someone who only knows the member's public key: its own key signs, so the join
    // ends before the reveal, and no operator is asked about it.
    let stranger = KeyFile::generate().unwrap();
    let (mut c, t) = join_to_nonce(&a, &member, &stranger);
    let got = proto::recv_into(&mut c, &mut Vec::new(), proto::MAX_PLAIN);
    assert!(!matches!(got, Ok(Some(_))), "nothing more is sent: {got:?}");
    let _ = t.join();
    assert!(a.pending().is_empty());
    // The member itself asks again and is denied: this request is refused, but it is
    // not put on the deny list, which would end its membership.
    let (mut c, t) = join_to_nonce(&a, &member, &member);
    let mut buf = Vec::new();
    let mut next = |c: &mut TcpStream| {
        proto::recv_into(c, &mut buf, proto::MAX_PLAIN)
            .unwrap()
            .unwrap()
    };
    assert_eq!(next(&mut c).name, "idn_reveal");
    assert_eq!(next(&mut c).attr("state"), Some("pending"));
    let pending = a.pending();
    assert_eq!(pending.len(), 1);
    a.deny(pending[0].id).unwrap();
    assert_eq!(next(&mut c).attr("state"), Some("denied"));
    let _ = t.join();
    assert!(
        !a.is_denied(&fp),
        "an enrolled machine is not denied by a join"
    );
    assert!(a.has_active_certificate(&fp));
    // A machine the site doesn't hold is denied as before.
    let new = KeyFile::generate().unwrap();
    let (mut c, t) = join_to_nonce(&a, &new, &new);
    let mut buf = Vec::new();
    let mut next = |c: &mut TcpStream| {
        proto::recv_into(c, &mut buf, proto::MAX_PLAIN)
            .unwrap()
            .unwrap()
    };
    assert_eq!(next(&mut c).name, "idn_reveal");
    assert_eq!(next(&mut c).attr("state"), Some("pending"));
    a.deny(a.pending()[0].id).unwrap();
    assert_eq!(next(&mut c).attr("state"), Some("denied"));
    let _ = t.join();
    assert!(a.is_denied(&new.fingerprint()));
}

/// An "online device" of `fp` on a local socket: the authority's end is put on its online
/// list; the device's end is returned.
fn online_peer(a: &Authority, fp: &str, id: u64) -> TcpStream {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let w = TcpStream::connect(l.local_addr().unwrap()).unwrap();
    let (peer, _) = l.accept().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    a.0.sessions
        .lock_ok()
        .online
        .push((fp.into(), id, Arc::new(Mutex::new(w))));
    peer
}

/// A device whose connection takes nothing for now doesn't hold a message back from the
/// others, and one whose connection is gone is named.
#[test]
fn a_message_to_all_is_not_held_up_by_one_device() {
    let dir = idn_common::testing::TempDir::new("auth-send-all");
    let a = Authority::open(AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: None,
    })
    .unwrap();
    let _stuck = online_peer(&a, "stuck", 1);
    let _gone = online_peer(&a, "gone", 2);
    let mut last = online_peer(&a, "last", 3);
    let to = a.0.sessions.lock_ok().online.clone();
    to[1]
        .2
        .lock_ok()
        .shutdown(std::net::Shutdown::Write)
        .unwrap();
    // Its writer is held, as by a write that waits.
    let held = to[0].2.lock_ok();
    std::thread::scope(|s| {
        let sent = s.spawn(|| send_to_all(&to, "<idn_test/>"));
        let m = proto::recv(&mut last).unwrap().expect("a message");
        assert_eq!(m.name, "idn_test");
        assert!(!sent.is_finished());
        drop(held);
        assert_eq!(sent.join().unwrap(), [2]);
    });
    assert!(send_to_all(&[], "<idn_test/>").is_empty());
}

/// The options of a store opened later reach every device, whichever one takes nothing for
/// now.
#[test]
fn options_kept_elsewhere_are_not_held_up_by_one_device() {
    use idn_open_protocol::trust::options::{OptionScope, OptionsStore, SiteOptions};
    struct Kept(SiteOptions);
    impl OptionsStore for Kept {
        fn load(&self) -> io::Result<Option<SiteOptions>> {
            Ok(Some(self.0.clone()))
        }
        fn save(&self, _: &SiteOptions) -> io::Result<()> {
            Ok(())
        }
    }
    let dir = idn_common::testing::TempDir::new("auth-options-all");
    let a = Authority::open(AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: None,
    })
    .unwrap();
    let mut doc = a.options();
    doc.set(&OptionScope::Site, "quality", "80", "").unwrap();
    let _stuck = online_peer(&a, "stuck", 1);
    let mut last = online_peer(&a, "last", 2);
    let stuck = a.0.sessions.lock_ok().online[0].2.clone();
    let held = stuck.lock_ok();
    std::thread::scope(|s| {
        let kept = s.spawn(|| a.keep_options_in(Arc::new(Kept(doc))));
        let m = proto::recv(&mut last).unwrap().expect("a message");
        assert_eq!(m.name, "idn_options");
        assert!(!kept.is_finished());
        drop(held);
        kept.join().unwrap().unwrap();
    });
}

#[test]
fn a_crl_is_pushed_even_when_its_number_cannot_be_written() {
    let dir = idn_common::testing::TempDir::new("auth-crl-unwritable");
    let a = Authority::open(AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: None,
    })
    .unwrap();
    let dev = KeyFile::generate().unwrap();
    let (_, rec) = a.enrol(&dev.spki(), "Cam", "camera").unwrap();
    let mut other = online_peer(&a, "someone-else", 7);
    // crl.number can't be written: a folder is in its place (as a full disk would fail).
    let number = dir.join("crl.number");
    let _ = std::fs::remove_file(&number);
    std::fs::create_dir_all(number.join("in-the-way")).unwrap();
    assert!(
        a.revoke(&rec.info.fingerprint).is_err(),
        "the failed write is reported"
    );
    // The other devices got the new CRL all the same.
    let m = proto::recv(&mut other).unwrap().expect("a message");
    assert_eq!(m.name, "idn_crl");
    let st = a.0.lists.lock_ok();
    let (_, crl) = x509_parser::parse_x509_crl(&st.crl_der).unwrap();
    assert_eq!(crl.iter_revoked_certificates().count(), 1);
}

#[test]
fn a_machine_that_leaves_over_its_link_is_not_left_online() {
    let dir = idn_common::testing::TempDir::new("auth-leave-online");
    let a = Authority::open(AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: None,
    })
    .unwrap();
    let dev = KeyFile::generate().unwrap();
    let (_, rec) = a.enrol(&dev.spki(), "Cam", "camera").unwrap();
    let fp = rec.info.fingerprint.clone();
    let mut session = online_peer(&a, &fp, 7);
    let _other = online_peer(&a, "someone-else", 8);
    // Held here too, as a session's pump holds it: taking it off the list alone doesn't
    // close it, only the authority's shutdown does.
    let _pump = a.0.sessions.lock_ok().online[0].2.clone();
    a.leave(&fp).unwrap();
    {
        let st = a.0.sessions.lock_ok();
        assert!(st.online.iter().all(|(f, _, _)| f != &fp), "off the list");
        assert_eq!(st.online.len(), 1, "the others stay");
    }
    // Its session is closed from the authority's side, with no "revoked" notice: the
    // new CRL (sent to all before), then the end (not the read timeout).
    let mut names = Vec::new();
    let end = loop {
        match proto::recv(&mut session) {
            Ok(Some(m)) => names.push(m.name.clone()),
            other => break other,
        }
    };
    assert!(matches!(end, Ok(None)), "closed, not timed out: {end:?}");
    assert!(names.iter().any(|n| n == "idn_crl"), "{names:?}");
    assert!(!names.iter().any(|n| n == "idn_revoked"), "{names:?}");
}

/// A command to a Node goes on its newest session: after a reconnect its old one may stay
/// listed, half open, for a while.
#[test]
fn a_command_goes_to_a_nodes_newest_session() {
    let dir = idn_common::testing::TempDir::new("auth-newest-session");
    let a = Authority::open(AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: None,
    })
    .unwrap();
    let fp = "node-fp";
    let mut old = online_peer(&a, fp, 7);
    let mut new = online_peer(&a, fp, 8);
    {
        let mut st = a.0.sessions.lock_ok();
        for c in [7, 8] {
            let report = Element::new(idn_open_protocol::node::report::ELEMENT);
            st.node_reports
                .insert(c, (fp.into(), report, Instant::now(), None));
        }
    }
    // No answer comes; what matters is where it went.
    let _ = a.node_set(fp, Element::new("idn_node_set"), Duration::from_millis(200));
    let m = proto::recv(&mut new).unwrap().expect("sent on the newest");
    assert_eq!(m.name, "idn_node_set");
    old.set_read_timeout(Some(Duration::from_millis(300)))
        .unwrap();
    let got = proto::recv(&mut old);
    assert!(
        !matches!(got, Ok(Some(_))),
        "nothing on the old one: {got:?}"
    );
}

/// A session relayed through a site gateway (a loopback socket here, as the link's relay
/// hands it on) is listed under the address the gateway vouches for (the
/// relay's loopback address went to the directory and the Node reports).
#[test]
fn a_relayed_session_is_listed_under_its_vouched_address() {
    use idn_open_protocol::trust::pki::{Anchor, DeviceCreds};
    let dir = idn_common::testing::TempDir::new("auth-relayed-session");
    let a = Authority::open(AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: None,
    })
    .unwrap();
    let gw = KeyFile::generate().unwrap();
    let (gw_cert, _) = a.enrol_approved(&gw.spki(), "Gateway", "app").unwrap();
    a.set_relay(&gw.fingerprint(), true).unwrap();
    let dev = KeyFile::generate().unwrap();
    let (dev_cert, booth) = a.enrol_approved(&dev.spki(), "Booth", "app").unwrap();
    let far: IpAddr = "203.0.113.7".parse().unwrap();
    let plain = Element::new("idn_trust").with_attr("version", "2");
    let hello = proto::vouched(&plain, &gw, &gw_cert, far).unwrap().to_xml();
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let (s, _) = l.accept().unwrap();
    let a2 = a.clone();
    std::thread::spawn(move || a2.serve_relayed(s, &hello));
    let ok = proto::recv(&mut c).unwrap().unwrap();
    assert_eq!(ok.name, "idn_trust_ok");
    proto::send(&mut c, "<idn_starttls/>").unwrap();
    assert_eq!(
        proto::recv(&mut c).unwrap().unwrap().name,
        "idn_starttls_ok"
    );
    let creds = Arc::new(DeviceCreds {
        key: dev,
        cert_der: dev_cert,
        anchor: Arc::new(Anchor::new(a.ca_der()).unwrap()),
    });
    let config = creds
        .client_config_for(proto::TRUST_ALPN, Some("authority"))
        .unwrap();
    let conn =
        rustls::ClientConnection::new(Arc::new(config), "idn-site".try_into().unwrap()).unwrap();
    let mut tls = idn_open_protocol::secure::wrap(c, rustls::Connection::Client(conn)).unwrap();
    let report = Element::new(idn_open_protocol::node::report::ELEMENT);
    proto::send(&mut tls, &report.to_xml()).unwrap();
    idn_common::testing::wait_for("its report", Duration::from_secs(10), || {
        !a.node_reports().is_empty()
    });
    let r = &a.node_reports()[0];
    assert_eq!(r.fingerprint, booth.fingerprint);
    assert_eq!(r.address, Some(far));
}

/// A device option is labelled with the device's newest name, not the one it first
/// joined under.
#[test]
fn a_device_option_carries_the_devices_newest_name() {
    let dir = idn_common::testing::TempDir::new("auth-option-name");
    let a = Authority::open(AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: None,
    })
    .unwrap();
    let dev = KeyFile::generate().unwrap();
    let (_, first) = a.enrol(&dev.spki(), "Cam", "camera").unwrap();
    a.enrol(&dev.spki(), "Stage Cam", "camera").unwrap();
    let scope = idn_open_protocol::trust::options::OptionScope::Device(first.info.fingerprint);
    a.set_option(&scope, "quality", "80").unwrap();
    let doc = a.options().to_element();
    let d = doc
        .children
        .iter()
        .find(|c| c.name == "device")
        .expect("the device's options");
    assert_eq!(d.attr("name"), Some("Stage Cam"));
}

/// Revoking a pairing relay takes its pairing code away too, as every other way of ending
/// it being one does.
#[test]
fn a_revoked_relay_keeps_no_pairing_code() {
    let dir = idn_common::testing::TempDir::new("auth-revoke-relay");
    let a = Authority::open(AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: None,
    })
    .unwrap();
    let dev = KeyFile::generate().unwrap();
    let (_, rec) = a.enrol(&dev.spki(), "Hall", "app").unwrap();
    let fp = rec.info.fingerprint.clone();
    a.set_relay(&fp, true).unwrap();
    let _code = a.pairing_code_for(&fp);
    assert!(a.0.keys.lock_ok().pairing_codes.contains_key(&fp));
    a.revoke(&fp).unwrap();
    assert!(!a.is_relay(&fp));
    assert!(
        !a.0.keys.lock_ok().pairing_codes.contains_key(&fp),
        "its code is gone with it"
    );
}

/// A line of the device list that can't be read stops the authority, naming the line,
/// and a copy of the file is set aside; the file itself is left for a person to mend
/// (the line was dropped without a word, and a revoked
/// certificate with it from the CRL).
#[test]
fn a_damaged_device_list_is_reported_not_dropped() {
    let dir = idn_common::testing::TempDir::new("auth-devices-damaged");
    let cfg = || AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: None,
    };
    let a = Authority::open(cfg()).unwrap();
    for name in ["Cam", "Hall"] {
        let dev = KeyFile::generate().unwrap();
        a.enrol(&dev.spki(), name, "app").unwrap();
    }
    drop(a);
    let path = dir.join("devices.tsv");
    let good = std::fs::read_to_string(&path).unwrap();
    assert_eq!(good.lines().count(), 2);
    // The second line cut short (its state and name gone), and a blank line (passed over).
    let first = good.lines().next().unwrap();
    let second: Vec<&str> = good.lines().nth(1).unwrap().split('\t').take(3).collect();
    let damaged = format!("{first}\n\n{}\n", second.join("\t"));
    std::fs::write(&path, &damaged).unwrap();
    let e = Authority::open(cfg()).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::InvalidData);
    assert!(e.to_string().contains("line 3 "), "{e}");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        damaged,
        "left in place"
    );
    let copies = idn_common::fsutil::set_aside_copies(&path);
    assert_eq!(copies.len(), 1);
    assert_eq!(std::fs::read_to_string(&copies[0]).unwrap(), damaged);
    // Mended, it opens with both again.
    std::fs::write(&path, &good).unwrap();
    assert_eq!(Authority::open(cfg()).unwrap().devices().len(), 2);
}

/// Events that only ask or tell are the first to go from a full queue: a peer repeating
/// them doesn't push out what changed the site. A denied key's refusals are told once in
/// a while, not each time.
#[test]
fn a_flood_of_requests_pushes_no_approval_out() {
    let dir = idn_common::testing::TempDir::new("auth-event-flood");
    let a = Authority::open(AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: None,
    })
    .unwrap();
    let dev = KeyFile::generate().unwrap();
    a.enrol_approved(&dev.spki(), "Cam", "app").unwrap();
    for _ in 0..1000 {
        a.event(AuthorityEvent::JoinCancelled(1));
    }
    {
        let q = a.0.events.0.lock_ok();
        assert_eq!(q.len(), MAX_EVENTS);
        assert!(matches!(q.front(), Some(AuthorityEvent::Approved(_))));
    }
    // Nothing but kept ones: still bounded.
    for _ in 0..2 * MAX_KEPT_EVENTS {
        a.event(AuthorityEvent::CodeBurned {
            id: 1,
            replaced: false,
        });
    }
    assert_eq!(a.0.events.0.lock_ok().len(), MAX_KEPT_EVENTS);
    a.0.events.0.lock_ok().clear();
    let denied = KeyFile::generate().unwrap();
    let fp = denied.fingerprint();
    a.deny_fingerprints(&[fp.as_str()]).unwrap();
    for _ in 0..50 {
        assert!(a.enrol_approved(&denied.spki(), "X", "app").is_err());
    }
    let q = a.0.events.0.lock_ok();
    let refused = q
        .iter()
        .filter(|e| matches!(e, AuthorityEvent::Refused { .. }))
        .count();
    assert_eq!(refused, 1);
}

/// A join approved after its device was denied (revoked by another operator while the
/// request waited) gets no certificate.
#[test]
fn a_join_approved_after_a_deny_gets_no_certificate() {
    let dir = idn_common::testing::TempDir::new("auth-approve-denied");
    let a = Authority::open(AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: None,
    })
    .unwrap();
    a.set_join_mode(idn_open_protocol::trust::JoinMode::Approval)
        .unwrap();
    a.open_pairing(Duration::from_secs(60));
    let dev = KeyFile::generate().unwrap();
    let fp = dev.fingerprint();
    let (mut c, t) = join_to_nonce(&a, &dev, &dev);
    let mut buf = Vec::new();
    let mut next = |c: &mut TcpStream| {
        proto::recv_into(c, &mut buf, proto::MAX_PLAIN)
            .unwrap()
            .unwrap()
    };
    assert_eq!(next(&mut c).name, "idn_reveal");
    assert_eq!(next(&mut c).attr("state"), Some("pending"));
    let id = a.pending()[0].id;
    a.deny_fingerprints(&[fp.as_str()]).unwrap();
    a.approve(id, None).unwrap();
    assert_eq!(next(&mut c).attr("state"), Some("denied"));
    let _ = t.join();
    assert!(!a.has_active_certificate(&fp));
    assert!(a.devices().iter().all(|d| d.fingerprint != fp));
}

/// The lists in memory, their writes failing while `fail` is set.
#[derive(Default)]
struct FailingLists {
    parts: Mutex<std::collections::HashMap<String, Vec<u8>>>,
    fail: std::sync::atomic::AtomicBool,
}

impl store::ListStore for FailingLists {
    fn read(&self, part: &str) -> io::Result<Option<Vec<u8>>> {
        Ok(self.parts.lock_ok().get(part).cloned())
    }

    fn write(&self, parts: &[(&str, &[u8])]) -> io::Result<()> {
        if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(io::Error::other("the store is away"));
        }
        let mut kept = self.parts.lock_ok();
        for (part, bytes) in parts {
            kept.insert((*part).to_owned(), bytes.to_vec());
        }
        Ok(())
    }

    fn place(&self, part: &str) -> String {
        part.to_owned()
    }

    fn copy_aside(&self, part: &str, _bytes: &[u8]) -> io::Result<String> {
        Ok(part.to_owned())
    }
}

/// An authority with its lists in `lists`, joins by approval, its window open.
fn authority_on(dir: &std::path::Path, lists: Arc<FailingLists>) -> Authority {
    let options = idn_open_protocol::trust::options::OptionsFile(dir.join("options.xml"));
    let a = Authority::open_with_stores(
        AuthorityConfig {
            state_dir: dir.to_path_buf(),
            passphrase: None,
        },
        Arc::new(options),
        lists,
    )
    .unwrap();
    a.set_join_mode(idn_open_protocol::trust::JoinMode::Approval)
        .unwrap();
    a.open_pairing(Duration::from_secs(60));
    a
}

/// An approved machine that can't be kept isn't on the site: not listed, and its request
/// told as cancelled. The same by token; once the store is back it joins.
#[test]
fn a_join_that_cannot_be_kept_leaves_no_machine() {
    let dir = idn_common::testing::TempDir::new("auth-join-unkept");
    let lists = Arc::new(FailingLists::default());
    let a = authority_on(&dir, lists.clone());
    let fail = |on| lists.fail.store(on, std::sync::atomic::Ordering::SeqCst);
    let dev = KeyFile::generate().unwrap();
    let (_c, t) = join_to_nonce(&a, &dev, &dev);
    let asked = || a.pending().len() == 1;
    assert!(idn_common::testing::wait_until(
        Duration::from_secs(10),
        asked
    ));
    let id = a.pending()[0].id;
    fail(true);
    a.approve(id, None).unwrap();
    t.join().unwrap();
    assert!(a.devices().is_empty());
    assert!(!a.has_active_certificate(&dev.fingerprint()));
    {
        let q = a.0.events.0.lock_ok();
        let cancelled =
            |e: &AuthorityEvent| matches!(e, AuthorityEvent::JoinCancelled(i) if *i == id);
        assert!(q.iter().any(cancelled));
        assert!(!q.iter().any(|e| matches!(e, AuthorityEvent::Approved(_))));
    }
    assert!(a.enrol_approved(&dev.spki(), "Cam", "app").is_err());
    assert!(a.devices().is_empty());
    fail(false);
    a.enrol_approved(&dev.spki(), "Cam", "app").unwrap();
    assert_eq!(a.devices().len(), 1);
}

/// A device that goes away as it is approved is on the site all the same, and told so.
#[test]
fn an_approved_device_that_went_away_is_told_as_joined() {
    let dir = idn_common::testing::TempDir::new("auth-join-gone");
    let a = authority_on(&dir, Arc::default());
    let dev = KeyFile::generate().unwrap();
    let spki = dev.spki();
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
    let (mut s, _) = l.accept().unwrap();
    // (Nothing can be sent to it any more.)
    s.shutdown(std::net::Shutdown::Write).unwrap();
    let approved = "<idn_join_status state=\"approved\"/>";
    assert!(
        a.finish_join(&mut s, &spki, "Cam", "app", approved, Some(1))
            .is_err()
    );
    drop(c);
    assert!(a.has_active_certificate(&dev.fingerprint()));
    let q = a.0.events.0.lock_ok();
    assert!(q.iter().any(|e| matches!(e, AuthorityEvent::Approved(_))));
    assert!(
        !q.iter()
            .any(|e| matches!(e, AuthorityEvent::JoinCancelled(_)))
    );
}

/// Machines listed and the CA key gone (a restore cut short): the authority doesn't start
/// with a new CA of its own.
#[test]
fn a_missing_ca_key_beside_listed_machines_stops_the_authority() {
    let dir = idn_common::testing::TempDir::new("auth-ca-gone");
    let cfg = || AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: None,
    };
    let a = Authority::open(cfg()).unwrap();
    let ca = a.ca_der();
    drop(a);
    // No machines yet: a missing key is a new site's.
    std::fs::remove_file(dir.join("ca.key")).unwrap();
    let a = Authority::open(cfg()).unwrap();
    assert_ne!(a.ca_der(), ca);
    a.enrol_approved(&KeyFile::generate().unwrap().spki(), "Cam", "app")
        .unwrap();
    drop(a);
    std::fs::remove_file(dir.join("ca.key")).unwrap();
    let e = Authority::open(cfg()).expect_err("no new CA");
    assert!(e.to_string().contains("CA key is missing"), "{e}");
    assert!(!dir.join("ca.key").exists());
}

/// Settings for a Node with no trust connection go over the link the application gave;
/// a Node on neither is said to be offline, and the trust connection's own settings
/// (`set_node_lan`) never take the link.
#[test]
fn settings_for_a_node_on_the_link_alone_go_there() {
    struct Link(Mutex<Vec<(String, String)>>);
    impl NodeLink for Link {
        fn node_set(&self, fp: &str, msg: &Element, _t: Duration) -> io::Result<Element> {
            if fp != "on-link" {
                return Err(io::Error::new(
                    io::ErrorKind::NotConnected,
                    "not on the link",
                ));
            }
            self.0.lock_ok().push((fp.to_owned(), msg.to_xml()));
            Ok(Element::new("idn_node_set_result").with_attr("ok", "true"))
        }
        fn node_report(&self, fp: &str, _t: Duration) -> io::Result<Element> {
            match fp {
                "on-link" => Ok(Element::new(idn_open_protocol::node::report::ELEMENT)
                    .with_attr("name", "Over the link")),
                "not-a-node" => Ok(Element::new("something_else")),
                _ => Err(io::Error::new(
                    io::ErrorKind::NotConnected,
                    "not on the link",
                )),
            }
        }
    }
    let dir = idn_common::testing::TempDir::new("auth-node-link");
    let a = Authority::open(AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: None,
    })
    .unwrap();
    let t = Duration::from_millis(200);
    // No link given: offline, as before.
    let e = a.set_node("on-link", &[("name", "Desk")], t).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::NotConnected);
    let e = a.node_report_now("on-link", t).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::NotConnected);
    let link = Arc::new(Link(Mutex::new(Vec::new())));
    a.set_node_link(Some(link.clone()));
    let r = a.set_node("on-link", &[("name", "Desk")], t).unwrap();
    assert_eq!(r.attr("ok"), Some("true"));
    let sent = link.0.lock_ok().clone();
    assert_eq!(sent.len(), 1);
    assert!(
        sent[0].1.contains("idn_node_set") && sent[0].1.contains("Desk"),
        "{sent:?}"
    );
    // On neither: the trust connection's word.
    let e = a.set_node("nowhere", &[("name", "Desk")], t).unwrap_err();
    assert!(e.to_string().contains("isn't online"), "{e}");
    // The LAN-only call doesn't take the link.
    assert!(a.set_node_lan("on-link", &[("name", "Desk")], t).is_err());
    assert_eq!(link.0.lock_ok().len(), 1);
    // Its report read over the link; on neither, not reporting; an answer that isn't a
    // report refused.
    let r = a.node_report_now("on-link", t).unwrap();
    assert_eq!(r.fingerprint, "on-link");
    assert_eq!(r.report.attr("name"), Some("Over the link"));
    assert_eq!(r.address, None);
    let e = a.node_report_now("nowhere", t).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::NotConnected);
    assert!(e.to_string().contains("isn't reporting"), "{e}");
    let e = a.node_report_now("not-a-node", t).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::InvalidData);
    // A report on the trust connection is the one read, the link not asked.
    a.0.sessions.lock_ok().node_reports.insert(
        9,
        (
            "on-link".into(),
            Element::new(idn_open_protocol::node::report::ELEMENT).with_attr("name", "On the LAN"),
            Instant::now(),
            None,
        ),
    );
    let r = a.node_report_now("on-link", t).unwrap();
    assert_eq!(r.report.attr("name"), Some("On the LAN"));
}
