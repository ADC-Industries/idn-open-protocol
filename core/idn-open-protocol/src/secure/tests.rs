//! Tests of site keys, TLS and the negotiation.

use super::negotiate::{read_until, write_text};
use super::tls::loopback_pair_with;
use super::*;

#[test]
fn a_site_key_planted_outside_the_spki_is_not_accepted() {
    let site = SiteKey::from_passphrase("correct horse battery staple").unwrap();
    // An attacker's own Ed25519 certificate whose issuer name is a 44-character
    // placeholder, then replaced by the site key's SPKI pattern.
    let kp = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
    let mut params = rcgen::CertificateParams::new(Vec::new()).unwrap();
    params.distinguished_name = rcgen::DistinguishedName::new();
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "A".repeat(44));
    let mut der = params.self_signed(&kp).unwrap().der().to_vec();
    let planted = crate::trust::pki::spki(&site.public_key);
    let at = der.windows(44).position(|w| w == [b'A'; 44]).unwrap();
    der[at..at + 44].copy_from_slice(&planted);
    let own: [u8; 32] = kp.public_key_raw().try_into().unwrap();
    assert!(
        der.windows(44).position(|w| w == planted.as_slice())
            < der
                .windows(44)
                .position(|w| w == crate::trust::pki::spki(&own).as_slice()),
        "the planted key comes first"
    );
    let v = SiteVerifier::new(site.clone(), &crate::secure::crypto_provider());
    assert!(
        v.check(&CertificateDer::from(der)).is_err(),
        "planted site key must not pass"
    );
    assert!(
        v.check(&site.cert).is_ok(),
        "the real site certificate passes"
    );
}

/// A peer that stays connected but stops reading: the threads that copy to it must
/// give up (a write timeout on the network socket), not stay blocked for as long as
/// the peer keeps the connection open, leaking two threads per session.
#[test]
fn a_peer_that_stops_reading_doesnt_hold_the_tls_threads() {
    let key = SiteKey::from_passphrase("stalled reader").unwrap();
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let k2 = key.clone();
    let client =
        std::thread::spawn(move || connect_tls(&k2, TcpStream::connect(addr).unwrap()).unwrap());
    let (net, _) = l.accept().unwrap();
    let mut app = accept_tls(&key, net).unwrap();
    // The peer's application never reads: its side fills, then the network does.
    let _peer_app = client.join().unwrap();
    app.set_write_timeout(Some(std::time::Duration::from_millis(500)))
        .unwrap();
    let chunk = vec![7u8; 256 * 1024];
    let end = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let gone = loop {
        match app.write(&chunk) {
            Ok(_) => {}
            Err(e) if crate::transport::is_poll_timeout(&e) => {}
            Err(e) if e.kind() == io::ErrorKind::TimedOut => {}
            Err(_) => break true, // the copying thread ended: the pipe is closed
        }
        if std::time::Instant::now() > end {
            break false;
        }
    };
    assert!(
        gone,
        "the TLS writer thread is still blocked on the stalled peer"
    );
}

#[test]
fn derivation_is_deterministic_and_keyed() {
    let a = SiteKey::from_passphrase("correct horse battery staple").unwrap();
    let b = SiteKey::from_passphrase("correct horse battery staple").unwrap();
    let c = SiteKey::from_passphrase("another site").unwrap();
    assert_eq!(a.key_id, b.key_id);
    assert_eq!(a.key_id.len(), 16);
    assert_eq!(a.cert, b.cert, "deterministic certificate");
    assert_ne!(a.key_id, c.key_id);
    assert_ne!(a.public_key, c.public_key);
    assert!(!format!("{a:?}").contains(&idn_common::hex::hex(&a.public_key)));
}

fn pair() -> (TcpStream, TcpStream) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
    (c, l.accept().unwrap().0)
}

#[test]
fn tls_roundtrip_same_site_and_rejects_other_site() {
    let k = SiteKey::from_passphrase("site one passphrase").unwrap();
    let (c, s) = pair();
    let ks = k.clone();
    let srv = std::thread::spawn(move || {
        let mut p = accept_tls(&ks, s).unwrap();
        let mut buf = vec![0u8; 300_000];
        p.read_exact(&mut buf).unwrap();
        p.write_all(&buf).unwrap(); // echo
    });
    let mut p = connect_tls(&k, c).unwrap();
    let data: Vec<u8> = (0..300_000u32).map(|i| (i * 7) as u8).collect();
    p.write_all(&data).unwrap();
    let mut back = vec![0u8; data.len()];
    p.read_exact(&mut back).unwrap();
    assert_eq!(back, data);
    srv.join().unwrap();

    // A peer with a different passphrase cannot complete the handshake.
    let other = SiteKey::from_passphrase("site two passphrase").unwrap();
    let (c, s) = pair();
    let srv = std::thread::spawn(move || accept_tls(&k, s).is_err());
    assert!(connect_tls(&other, c).is_err());
    assert!(srv.join().unwrap());
}

#[test]
fn sticky_store_persists() {
    let dir = idn_common::testing::TempDir::new("sticky");
    let path = dir.join("sticky.txt");
    let s = StickyStore::with_file(path.clone());
    s.remember("0123456789abcdef", "HOST (CAM 1)");
    // (Written behind the call: waited for.)
    s.flush();
    assert!(StickyStore::with_file(path.clone()).contains("0123456789abcdef", "HOST (CAM 1)"));
    s.forget_all();
    assert!(!StickyStore::with_file(path).contains("0123456789abcdef", "HOST (CAM 1)"));
}

/// A deadline for the whole exchange far off (only the frames' start timed).
fn far() -> std::time::Instant {
    std::time::Instant::now() + std::time::Duration::from_secs(60)
}

#[test]
fn read_until_clears_its_timeout_on_every_exit() {
    let (mut a, mut b) = pair();
    let ms = std::time::Duration::from_millis;
    // Nothing arrives: no match, and the socket is left without a read timeout.
    assert!(
        read_until(&mut a, "ndi_version", ms(100), far())
            .unwrap()
            .1
            .is_none()
    );
    assert_eq!(a.read_timeout().unwrap(), None);
    // Other frames, then the deadline.
    write_text(&mut b, "<ndi_identify name=\"X\"/>").unwrap();
    let (got, hit) = read_until(&mut a, "ndi_version", ms(200), far()).unwrap();
    assert_eq!((got.len(), hit.is_none()), (1, true));
    assert_eq!(a.read_timeout().unwrap(), None);
    // The match.
    write_text(&mut b, "<ndi_version text=\"3\"/>").unwrap();
    assert!(
        read_until(&mut a, "ndi_version", ms(500), far())
            .unwrap()
            .1
            .is_some()
    );
    assert_eq!(a.read_timeout().unwrap(), None);
}

/// A frame trickled in a byte at a time, each well within the wait for the next byte:
/// given up at the whole exchange's deadline, not read for as long as the peer trickles
/// (a 1 MiB frame at a byte every 4 s held a sender's session for weeks).
#[test]
fn a_trickled_frame_is_given_up_at_the_deadline() {
    let (mut a, mut b) = pair();
    // A control frame announcing a 1000-byte payload: its header here already, then a
    // byte every 20 ms (20 s for the whole of it), until the reader is done.
    let text = "x".repeat(1000);
    let whole = crate::frame::Frame::text(crate::frame::kind::CONTROL, 0, &text).encode();
    b.write_all(&whole[..crate::frame::HEADER_LEN]).unwrap();
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let d = done.clone();
    let writer = std::thread::spawn(move || {
        for byte in &whole[crate::frame::HEADER_LEN..] {
            if d.load(std::sync::atomic::Ordering::Relaxed) || b.write_all(&[*byte]).is_err() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        b
    });
    let end = std::time::Instant::now() + std::time::Duration::from_secs(1);
    let r = read_until(
        &mut a,
        "ndi_version",
        std::time::Duration::from_secs(5),
        end,
    );
    done.store(true, std::sync::atomic::Ordering::Relaxed);
    let _b = writer.join().unwrap();
    let Err(e) = r else {
        panic!("a frame trickled past the deadline was read");
    };
    assert_eq!(e.kind(), io::ErrorKind::TimedOut, "{e}");
    assert_eq!(a.read_timeout().unwrap(), None);
}

#[test]
fn a_deadline_in_the_middle_of_a_frame_loses_nothing() {
    let (mut a, mut b) = pair();
    let first = crate::frame::Frame::text(crate::frame::kind::CONTROL, 0, "<one/>").encode();
    let second = crate::frame::Frame::text(crate::frame::kind::CONTROL, 0, "<two/>").encode();
    b.write_all(&first[..5]).unwrap();
    let writer = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(400));
        b.write_all(&first[5..]).unwrap();
        b.write_all(&second).unwrap();
        b
    });
    // The 200 ms deadline passes while the first frame is half here: it is still read
    // whole, and the connection stays in step for the next one.
    let (got, hit) =
        read_until(&mut a, "two", std::time::Duration::from_millis(200), far()).unwrap();
    assert!(hit.is_none());
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].text_payload().unwrap(), "<one/>");
    let _b = writer.join().unwrap();
    let next = crate::frame::read_frame(&mut a, &crate::frame::Limits::default())
        .unwrap()
        .unwrap();
    assert_eq!(next.text_payload().unwrap(), "<two/>");
}

#[test]
fn plain_text_frames_injected_before_tls_are_not_part_of_the_session() {
    let cfg = SecureConfig::new("injection test").unwrap();
    let evil = r#"<ndi_routing ip="192.0.2.1:5961" name="EVIL (CAM)"/>"#;
    let (mut c, mut s) = pair();
    // On-path injection: a forged routing message ahead of each side's ndi_version.
    write_text(&mut s, evil).unwrap();
    write_text(&mut c, evil).unwrap();
    let sc = cfg.clone();
    let sender = std::thread::spawn(move || negotiate_sender(s, &sc, &sc.version(true)));
    let rx = negotiate_receiver(c, &cfg, &cfg.version(false), "HOST (SRC)").unwrap();
    let tx = sender.join().unwrap().unwrap();
    for n in [&rx, &tx] {
        assert!(n.secure);
        let texts: Vec<&str> = n.pre.iter().filter_map(|f| f.text_payload().ok()).collect();
        assert_eq!(texts.len(), 1, "{texts:?}");
        assert!(texts[0].starts_with("<ndi_version"), "{texts:?}");
    }
}

#[test]
fn the_plaintext_bridge_takes_only_its_own_connection() {
    let mut intruder = None;
    let (app, pipe) = loopback_pair_with(|addr| {
        intruder = Some(TcpStream::connect(addr).unwrap());
    })
    .unwrap();
    assert_eq!(pipe.peer_addr().unwrap(), app.local_addr().unwrap());
    // The intruder's connection was accepted and dropped: it reads end of stream.
    let mut intruder = intruder.unwrap();
    intruder
        .set_read_timeout(Some(std::time::Duration::from_secs(2)))
        .unwrap();
    let mut b = [0u8; 1];
    assert!(matches!(intruder.read(&mut b), Ok(0) | Err(_)));
    // And the pair works.
    let (mut app, mut pipe) = (app, pipe);
    app.write_all(b"x").unwrap();
    pipe.read_exact(&mut b).unwrap();
    assert_eq!(&b, b"x");
}

#[test]
fn bytes_after_close_notify_end_the_session() {
    let k = SiteKey::from_passphrase("site one passphrase").unwrap();
    let (mut c, s) = pair();
    let ks = k.clone();
    let srv = std::thread::spawn(move || {
        let mut p = accept_tls(&ks, s).unwrap();
        p.set_read_timeout(Some(std::time::Duration::from_secs(3)))
            .unwrap();
        let mut got = Vec::new();
        let r = p.read_to_end(&mut got);
        (r.is_ok(), got)
    });
    let name = ServerName::try_from("idn-site").unwrap();
    let mut conn =
        rustls::ClientConnection::new(Arc::new(k.client_config().unwrap()), name).unwrap();
    while conn.is_handshaking() {
        conn.complete_io(&mut c).unwrap();
    }
    conn.writer().write_all(b"hello").unwrap();
    conn.send_close_notify();
    let mut out = Vec::new();
    while conn.wants_write() {
        conn.write_tls(&mut out).unwrap();
    }
    // More after close_notify, in the same segment, with the connection left open.
    out.extend_from_slice(&[0x17, 0x03, 0x03, 0x00, 0x05, 1, 2, 3, 4, 5]);
    c.write_all(&out).unwrap();
    let (clean_eof, got) = srv.join().unwrap();
    assert!(clean_eof, "the plaintext end is closed (not left waiting)");
    assert_eq!(got, b"hello");
    drop(c);
}

/// Data the client sends with its last handshake flight (in one read on the server)
/// reaches the server's plaintext side at once, not only once the client sends again (bug
/// run 2026-12: a device's first messages to the authority sat in rustls).
#[test]
fn data_sent_with_the_last_handshake_flight_is_not_held() {
    let k = SiteKey::from_passphrase("site one passphrase").unwrap();
    let (mut c, s) = pair();
    let ks = k.clone();
    let srv = std::thread::spawn(move || {
        let mut p = accept_tls(&ks, s).unwrap();
        p.set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .unwrap();
        let mut got = [0u8; 5];
        p.read_exact(&mut got).map(|_| got)
    });
    let name = ServerName::try_from("idn-site").unwrap();
    let mut conn =
        rustls::ClientConnection::new(Arc::new(k.client_config().unwrap()), name).unwrap();
    // The handshake driven by hand, so the client's last flight isn't sent on its own.
    while conn.is_handshaking() {
        while conn.wants_write() {
            conn.write_tls(&mut c).unwrap();
        }
        conn.read_tls(&mut c).unwrap();
        conn.process_new_packets().unwrap();
    }
    conn.writer().write_all(b"hello").unwrap();
    let mut out = Vec::new();
    while conn.wants_write() {
        conn.write_tls(&mut out).unwrap();
    }
    // Its last flight and the data in one write, then nothing more.
    c.write_all(&out).unwrap();
    let got = srv.join().unwrap();
    assert_eq!(
        &got.expect("the data, with nothing more from the client"),
        b"hello"
    );
    drop(c);
}

#[test]
fn a_trickled_handshake_is_given_up() {
    let k = SiteKey::from_passphrase("site one passphrase").unwrap();
    let (mut c, s) = pair();
    let t = std::time::Instant::now();
    let srv = std::thread::spawn(move || accept_tls(&k, s).is_err());
    // A handshake record header announcing 16000 bytes, then a byte every 500 ms:
    // each read succeeds well within its own timeout.
    let _ = c.write_all(&[0x16, 0x03, 0x01, 0x3e, 0x80]);
    while !srv.is_finished() && t.elapsed() < std::time::Duration::from_secs(20) {
        let _ = c.write_all(&[0]);
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    assert!(srv.join().unwrap());
    assert!(
        t.elapsed() < std::time::Duration::from_secs(12),
        "{:?}",
        t.elapsed()
    );
}

/// A passphrase shorter than eight characters (not bytes) is refused wherever one is given.
#[test]
fn a_short_passphrase_is_refused() {
    for short in ["", "St Mark", "seven77", "ééééééé"] {
        assert!(check_passphrase(short).is_err(), "{short:?}");
        let e = SecureConfig::new(short).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput);
        assert!(short.is_empty() || !e.to_string().contains(short), "{e}");
    }
    check_passphrase("eight ch").unwrap();
    check_passphrase("éééééééé").unwrap();
}

/// §E.8.1, §E.10.4: everything derived from a passphrase, computed here step by step: the
/// stretch, the key id, the certificate's key and the two join proofs.
#[test]
fn a_passphrase_gives_the_spec_s_keys_and_proofs() {
    use ring::hmac::{HMAC_SHA256, Key, sign};
    let params = argon2::Params::new(65536, 3, 1, Some(32)).unwrap();
    let mut psk = [0u8; 32];
    argon2::Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, params)
        .hash_password_into(b"St Mark", b"IDN secure/1 site key", &mut psk)
        .unwrap();
    assert_eq!(SiteKey::psk("St Mark").unwrap(), psk);
    // HKDF-SHA256 without a salt, one block (RFC 5869).
    let derived = |info: &[u8]| -> Vec<u8> {
        let prk = sign(&Key::new(HMAC_SHA256, &[0u8; 32]), &psk);
        let block = [info, &[1u8]].concat();
        sign(&Key::new(HMAC_SHA256, prk.as_ref()), &block)
            .as_ref()
            .to_vec()
    };
    let k = SiteKey::from_psk(&psk).unwrap();
    assert_eq!(
        k.key_id,
        idn_common::hex::hex(&derived(b"IDN secure/1 id")[..8])
    );
    use ring::signature::KeyPair as _;
    let pair =
        ring::signature::Ed25519KeyPair::from_seed_unchecked(&derived(b"IDN secure/1 cert key"))
            .unwrap();
    assert_eq!(&k.public_key()[..], pair.public_key().as_ref());
    let join = Key::new(HMAC_SHA256, &derived(b"IDN trust join"));
    assert_eq!(
        &k.join_mac("authority", b"DEV", b"CA")[..],
        sign(&join, b"authorityDEVCA").as_ref()
    );
    assert_eq!(
        &k.join_mac2(b"DEV", b"CA", "Cam", "app", 1_763_450_000)[..],
        sign(&join, b"device2DEVCACam\0app\x001763450000").as_ref()
    );
}

/// What a peer nobody knows yet may make this side keep is bounded: one frame of over
/// 1 MiB is refused by its size alone, and so are more than 4 MiB in frames that would each
/// pass.
#[test]
fn what_is_read_before_negotiation_is_bounded() {
    let frame = |n: usize| {
        crate::frame::Frame::encode_parts(crate::frame::kind::CONTROL, 2, false, &[], &vec![1; n])
    };
    let read = |frames: Vec<Vec<u8>>| {
        let (mut a, mut b) = pair();
        // (Its end kept open: only the limit ends the reading.)
        let writer = std::thread::spawn(move || {
            for f in frames {
                if b.write_all(&f).is_err() {
                    break;
                }
            }
            b
        });
        let r = read_until(
            &mut a,
            "ndi_version",
            std::time::Duration::from_secs(1),
            far(),
        );
        drop(a);
        let _b = writer.join().unwrap();
        r
    };
    let near = (1 << 20) - 64;
    let (got, _) = read(vec![frame(near); 4]).unwrap();
    assert_eq!(got.len(), 4);
    let e = read(vec![frame(near); 5]).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{e}");
    assert!(e.to_string().contains("too much"), "{e}");
    let e = read(vec![frame((1 << 20) + 1)]).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{e}");
}

/// Two linked computers that share a passphrase too. Someone who takes the links out of
/// their plain-text offers, and nothing else, would have them use the passphrase: each
/// tells the other inside TLS what it saw, and the session ends.
#[test]
fn links_taken_out_of_the_offer_end_the_session() {
    use crate::frame::{Frame, Limits, kind, read_frame};
    use crate::trust::pair::{Linked, short};
    let dir = idn_common::testing::TempDir::new("secure-links-out");
    let key = SiteKey::from_psk(&[7; 32]).unwrap();
    let device = |name: &str| {
        crate::trust::Enrollment::start(crate::trust::EnrollmentConfig {
            discovery_server: String::new(),
            state_dir: dir.join(name),
            name: name.into(),
            role: crate::trust::DeviceRole::App,
            passphrase: None,
        })
        .unwrap()
    };
    let (a, b) = (device("A"), device("B"));
    for (e, to) in [(&a, &b), (&b, &a)] {
        e.set_pairs(vec![Linked {
            fp: to.fingerprint(),
            name: "other".into(),
            since: 0,
            once: false,
        }]);
    }
    let cfg = |e: &Arc<crate::trust::Enrollment>| SecureConfig {
        key: Some(key.clone()),
        ..SecureConfig::with_site(e.clone())
    };
    let linked = [short(&a.fingerprint()), short(&b.fingerprint())].map(str::to_owned);
    for altered in [false, true] {
        let (receiver, mut middle_r) = pair();
        let (sender, mut middle_s) = pair();
        let linked = linked.clone();
        std::thread::spawn(move || {
            // Each side's `ndi_version` passed on, its links blanked when asked to.
            let pass = |from: &mut TcpStream, to: &mut TcpStream| {
                let f = read_frame(from, &Limits::default()).unwrap().unwrap();
                let mut text = f.text_payload().unwrap().to_owned();
                assert!(text.contains("x_idn_pairs="), "{text}");
                if altered {
                    for fp in &linked {
                        text = text.replace(
                            &format!("x_idn_pairs=\"{fp}\""),
                            "x_idn_pairs=\"0000000000000000\"",
                        );
                    }
                    assert!(text.contains("0000000000000000"), "{text}");
                }
                to.write_all(&Frame::text(kind::CONTROL, 0, &text).encode())
                    .unwrap();
            };
            pass(&mut middle_r, &mut middle_s);
            pass(&mut middle_s, &mut middle_r);
            // Then everything as it comes.
            let (mut r2, mut s2) = (middle_r.try_clone().unwrap(), middle_s.try_clone().unwrap());
            let up = std::thread::spawn(move || {
                let _ = io::copy(&mut r2, &mut s2);
                let _ = s2.shutdown(std::net::Shutdown::Write);
            });
            let _ = io::copy(&mut middle_s, &mut middle_r);
            let _ = middle_r.shutdown(std::net::Shutdown::Write);
            up.join().unwrap();
        });
        let (sc, rc) = (cfg(&a), cfg(&b));
        let tx = std::thread::spawn(move || negotiate_sender(sender, &sc, &sc.version(true)));
        let rx = negotiate_receiver(receiver, &rc, &rc.version(false), "A (SRC)");
        let tx = tx.join().unwrap();
        if altered {
            let errors = [rx.err(), tx.err()].map(|e| e.expect("no session").to_string());
            assert!(
                errors.iter().any(|e| e.contains("transcript check failed")),
                "{errors:?}"
            );
        } else {
            for n in [rx.unwrap(), tx.unwrap()] {
                assert_eq!(n.creds.map(|c| c.mode()), Some("pair/1"));
            }
        }
    }
}

/// With a source the site doesn't know, no credentials are used, also where it announces the
/// same ones; where encryption is required it is refused.
#[test]
fn a_stranger_gets_no_credentials_and_what_is_refused_stays_refused() {
    let cfg = SecureConfig::new("the words of a site").unwrap();
    let plain = crate::ext::ndi_version_with(false, None);
    let session = |cfg: &SecureConfig| {
        let (sender, receiver) = pair();
        let sc = SecureConfig::new("the words of a site").unwrap();
        let tx = std::thread::spawn(move || negotiate_sender(sender, &sc, &sc.version(true)));
        let rx = negotiate_stranger(receiver, cfg, &plain, "CAMERA (Main)");
        let secure = rx.as_ref().is_ok_and(|n| n.secure || n.creds.is_some());
        assert!(!secure);
        let rx = rx.map(|_| ()).map_err(|e| e.to_string());
        let tx = tx.join().unwrap();
        assert!(!tx.is_ok_and(|n| n.secure));
        rx
    };
    session(&cfg).unwrap();
    let strict = SecureConfig {
        require: true,
        ..cfg.clone()
    };
    let why = session(&strict).unwrap_err();
    assert!(why.contains("found on the local network"), "{why}");
    assert!(why.contains("\"require encryption\" is on"), "{why}");
}

/// A sender that waits for its Node lets nobody in: not one that can't encrypt, nor one
/// that can.
#[test]
fn a_refusing_sender_takes_no_receiver() {
    let cfg = SecureConfig::refusing();
    assert!(cfg.is_refusing() && cfg.requires());
    let with_key = SecureConfig::new("a site passphrase").unwrap();
    assert!(!with_key.is_refusing());
    let keyed_and_required = SecureConfig {
        require: true,
        ..with_key.clone()
    };
    assert!(!keyed_and_required.is_refusing());
    let (sender, receiver) = pair();
    let tx = std::thread::spawn(move || negotiate_sender(sender, &cfg, &cfg.version(true)));
    let got = negotiate_receiver(receiver, &with_key, &with_key.version(false), "A (SRC)");
    let sent = tx.join().unwrap();
    let why = sent
        .err()
        .expect("a session without encryption")
        .to_string();
    assert!(why.contains("waits for its IDN Node"), "{why}");
    drop(got);
    // A receiver that must refuse it says what the source said, not a fault of its own.
    let cfg = SecureConfig::refusing();
    let (sender, receiver) = pair();
    let tx = std::thread::spawn(move || negotiate_sender(sender, &cfg, &cfg.version(true)));
    let rx = &keyed_and_required;
    let why = negotiate_receiver(receiver, rx, &rx.version(false), "A (SRC)")
        .err()
        .expect("refused")
        .to_string();
    assert!(why.contains("waiting for its IDN Node"), "{why}");
    assert!(tx.join().unwrap().is_err());
}
