use super::*;
use crate::frame::kind;

#[test]
fn connections_are_capped_in_all_and_per_address() {
    let held: Arc<Mutex<Held>> = Arc::default();
    let a: std::net::IpAddr = [10, 0, 0, 1].into();
    let mine: Vec<_> = (0..MAX_PER_ADDRESS)
        .map(|_| Slot::take(&held, a).expect("under the limit"))
        .collect();
    assert!(Slot::take(&held, a).is_none(), "the address's limit");
    let others: Vec<_> = (0..MAX_CONNECTIONS - MAX_PER_ADDRESS)
        .map(|i| Slot::take(&held, [10, 0, 1, i as u8].into()).expect("under the limit"))
        .collect();
    assert!(
        Slot::take(&held, [10, 0, 2, 1].into()).is_none(),
        "the total"
    );
    drop(mine);
    drop(others);
    assert_eq!(held.lock_ok().total, 0);
    assert!(held.lock_ok().by_ip.is_empty());
    assert!(Slot::take(&held, a).is_some());
}

#[test]
fn offer_attrs_roundtrip() {
    let o = Offer {
        port: 4321,
        video_id: 7,
        audio_id: 9,
        token: secure_random(),
    };
    let mut e = crate::xml::Element::new("ndi_enabled_streams");
    for (k, v) in o.attrs() {
        e = e.with_attr(&k, &v);
    }
    let parsed = crate::control::parse_element(&e.to_xml()).unwrap();
    assert_eq!(Offer::parse(&parsed), Some(o));
}

type Collected = Arc<Mutex<Vec<(MediaKind, Frame)>>>;

fn collecting_sink() -> (Sink, Collected) {
    let got: Arc<Mutex<Vec<(MediaKind, Frame)>>> = Default::default();
    let g = got.clone();
    (
        Arc::new(move |k, _via, f: Result<Frame, _>| g.lock_ok().push((k, f.unwrap()))),
        got,
    )
}

fn wait_for(got: &Collected, n: usize) {
    let end = std::time::Instant::now() + Duration::from_secs(5);
    while got.lock_ok().len() < n && std::time::Instant::now() < end {
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_token_never_given_out_closes_the_connection_and_is_reported() {
    let key = Creds::Passphrase(crate::secure::SiteKey::from_passphrase("squic test").unwrap());
    let alarms: Arc<Mutex<Vec<&'static str>>> = Default::default();
    let a = alarms.clone();
    let sink: Sink = Arc::new(move |_k, via, f: Result<Frame, _>| {
        if f.is_err() {
            a.lock_ok().push(via);
        }
    });
    let server = SquicServer::start(&key, 0, Limits::default(), sink).unwrap();
    let offer = server.new_session();
    let forged = Offer {
        token: secure_random(),
        ..offer
    };
    let tx = connect(&key, Ipv4Addr::LOCALHOST.into(), &forged, CONNECT_TIMEOUT).unwrap();
    let end = std::time::Instant::now() + Duration::from_secs(5);
    while tx.failed().is_none() && std::time::Instant::now() < end {
        // The sender notices the close on its next write.
        tx.send(true, Frame::text(kind::VIDEO, 0, "x").encode());
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(tx.failed().is_some(), "the connection is closed");
    // Reported (once per stream: video and audio).
    let a = alarms.lock_ok();
    assert!(
        !a.is_empty() && a.iter().all(|v| *v == WRONG_TOKEN),
        "{a:?}"
    );
}

#[test]
fn media_flows_and_is_bound_to_the_session_token() {
    let key = Creds::Passphrase(crate::secure::SiteKey::from_passphrase("squic test").unwrap());
    let (sink, got) = collecting_sink();
    let server = SquicServer::start(&key, 0, Limits::default(), sink).unwrap();
    let offer = server.new_session();
    let ip = Ipv4Addr::LOCALHOST.into();
    let tx = connect(&key, ip, &offer, CONNECT_TIMEOUT).unwrap();
    let video = Frame {
        kind: kind::VIDEO,
        scrambled: true,
        version: 0,
        ext: vec![1; 20],
        payload: vec![7; 100_000],
    };
    let audio = Frame {
        kind: kind::AUDIO,
        scrambled: true,
        version: 1,
        ext: vec![2; 20],
        payload: vec![9; 4000],
    };
    tx.send(true, video.encode());
    tx.send(false, audio.encode());
    wait_for(&got, 2);
    {
        let g = got.lock_ok();
        assert_eq!(g.len(), 2);
        let v = g.iter().find(|(k, _)| *k == MediaKind::Video).unwrap();
        assert_eq!(
            (v.1.ext.as_slice(), v.1.payload.len()),
            (video.ext.as_slice(), 100_000)
        );
        assert!(
            g.iter()
                .any(|(k, f)| *k == MediaKind::Audio && f.payload == audio.payload)
        );
    }
    // A new control session invalidates the old token: the old connection's streams
    // are closed and deliver nothing more.
    let offer2 = server.new_session();
    tx.send(true, video.encode());
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(got.lock_ok().len(), 2, "stale-token media must be dropped");
    let tx2 = connect(&key, ip, &offer2, CONNECT_TIMEOUT).unwrap();
    tx2.send(true, video.encode());
    wait_for(&got, 3);
    assert_eq!(got.lock_ok().len(), 3);
}

/// First packets from an address that never answers the Retry (as with a forged
/// source address) take none of the address's places: a real sender still connects.
#[test]
fn unproven_addresses_hold_no_place() {
    use std::net::UdpSocket;
    let key = Creds::Passphrase(crate::secure::SiteKey::from_passphrase("forged").unwrap());
    let (sink, got) = collecting_sink();
    let server = SquicServer::start(&key, 0, Limits::default(), sink).unwrap();
    let offer = server.new_session();
    // More one-way relays than an address has places: each passes a QUIC client's
    // packets to the server from its own port of 127.0.0.1 and drops every answer.
    let end = std::time::Instant::now() + Duration::from_secs(4);
    let forgers: Vec<_> = (0..MAX_PER_ADDRESS + 2)
        .map(|_| {
            let front = UdpSocket::bind("127.0.0.1:0").unwrap();
            let back = UdpSocket::bind("127.0.0.1:0").unwrap();
            back.connect(("127.0.0.1", server.port())).unwrap();
            front
                .set_read_timeout(Some(Duration::from_millis(20)))
                .unwrap();
            let port = front.local_addr().unwrap().port();
            std::thread::spawn(move || {
                let mut buf = vec![0u8; 65536];
                while std::time::Instant::now() < end {
                    if let Ok((n, _)) = front.recv_from(&mut buf) {
                        let _ = back.send(&buf[..n]);
                    }
                }
            });
            let (key, o) = (key.clone(), Offer { port, ..offer });
            std::thread::spawn(move || {
                let ip = Ipv4Addr::LOCALHOST.into();
                assert!(connect(&key, ip, &o, Duration::from_secs(2)).is_err());
            })
        })
        .collect();
    // Their first packets are in.
    std::thread::sleep(Duration::from_millis(300));
    let tx = connect(&key, Ipv4Addr::LOCALHOST.into(), &offer, CONNECT_TIMEOUT)
        .expect("a real sender connects");
    let video = Frame {
        kind: kind::VIDEO,
        scrambled: true,
        version: 0,
        ext: vec![1; 20],
        payload: vec![7; 1000],
    };
    tx.send(true, video.encode());
    wait_for(&got, 1);
    assert_eq!(got.lock_ok().len(), 1);
    for f in forgers {
        f.join().unwrap();
    }
}

/// Credentials set again between a sender's Retry and its answer (a new session) leave
/// the Retry token good: a new config made a new token key, and the sender was refused
#[test]
fn a_retry_given_before_set_creds_still_checks() {
    use std::net::UdpSocket;
    let key = Creds::Passphrase(crate::secure::SiteKey::from_passphrase("retry").unwrap());
    let (sink, got) = collecting_sink();
    let server = Arc::new(SquicServer::start(&key, 0, Limits::default(), sink).unwrap());
    let offer = server.new_session();
    // A relay to the server that sets the credentials again before it passes on the
    // server's first answer (the Retry).
    let front = UdpSocket::bind("127.0.0.1:0").unwrap();
    let back = UdpSocket::bind("127.0.0.1:0").unwrap();
    back.connect(("127.0.0.1", server.port())).unwrap();
    for s in [&front, &back] {
        s.set_read_timeout(Some(Duration::from_millis(2))).unwrap();
    }
    let relay_port = front.local_addr().unwrap().port();
    let (srv, k) = (server.clone(), key.clone());
    let end = std::time::Instant::now() + Duration::from_secs(5);
    let relay = std::thread::spawn(move || {
        let (mut client, mut set) = (None, false);
        let mut buf = vec![0u8; 65536];
        while std::time::Instant::now() < end {
            while let Ok((n, from)) = front.recv_from(&mut buf) {
                client = Some(from);
                let _ = back.send(&buf[..n]);
            }
            while let Ok(n) = back.recv(&mut buf) {
                if !set {
                    srv.set_creds(&k).unwrap();
                    set = true;
                }
                if let Some(to) = client {
                    let _ = front.send_to(&buf[..n], to);
                }
            }
        }
        set
    });
    let o = Offer {
        port: relay_port,
        ..offer
    };
    let tx = connect(&key, Ipv4Addr::LOCALHOST.into(), &o, CONNECT_TIMEOUT)
        .expect("the Retry's token still checks");
    let video = Frame {
        kind: kind::VIDEO,
        scrambled: true,
        version: 0,
        ext: vec![1; 20],
        payload: vec![7; 1000],
    };
    tx.send(true, video.encode());
    wait_for(&got, 1);
    assert_eq!(got.lock_ok().len(), 1);
    assert!(relay.join().unwrap(), "the credentials were set again");
}

#[test]
fn other_site_is_rejected_and_silence_is_unreachable() {
    let key = Creds::Passphrase(crate::secure::SiteKey::from_passphrase("site one").unwrap());
    let other = Creds::Passphrase(crate::secure::SiteKey::from_passphrase("site two").unwrap());
    let (sink, got) = collecting_sink();
    let server = SquicServer::start(&key, 0, Limits::default(), sink).unwrap();
    let offer = server.new_session();
    let ip = Ipv4Addr::LOCALHOST.into();
    match connect(&other, ip, &offer, CONNECT_TIMEOUT) {
        Err(ConnectError::Rejected(_)) => {}
        Err(e) => panic!("expected a rejection, got {e}"),
        Ok(_) => panic!("a different site key must not connect"),
    }
    assert!(got.lock_ok().is_empty());
    // Nothing listening (as with UDP blocked): unreachable, which allows the fallback.
    let dead = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let o = Offer {
        port: dead.local_addr().unwrap().port(),
        ..offer
    };
    match connect(&key, ip, &o, Duration::from_millis(500)) {
        Err(ConnectError::Unreachable(_)) => {}
        Err(e) => panic!("expected unreachable, got {e}"),
        Ok(_) => panic!("nothing listens there"),
    }
}

#[test]
fn a_stalled_link_skips_video_instead_of_queueing_it() {
    use std::net::UdpSocket;
    let key = Creds::Passphrase(crate::secure::SiteKey::from_passphrase("slow link").unwrap());
    let (sink, _got) = collecting_sink();
    let server = SquicServer::start(&key, 0, Limits::default(), sink).unwrap();
    let offer = server.new_session();
    // A relay to the server that can go silent, like a Wi-Fi link that stalls.
    let front = UdpSocket::bind("127.0.0.1:0").unwrap();
    let back = UdpSocket::bind("127.0.0.1:0").unwrap();
    back.connect(("127.0.0.1", server.port())).unwrap();
    for s in [&front, &back] {
        s.set_read_timeout(Some(Duration::from_millis(2))).unwrap();
    }
    let relay_port = front.local_addr().unwrap().port();
    let cut = Arc::new(AtomicBool::new(false));
    let c = cut.clone();
    std::thread::spawn(move || {
        let mut client = None;
        let mut buf = vec![0u8; 65536];
        loop {
            while let Ok((n, from)) = front.recv_from(&mut buf) {
                client = Some(from);
                if !c.load(Ordering::Relaxed) {
                    let _ = back.send(&buf[..n]);
                }
            }
            while let Ok(n) = back.recv(&mut buf) {
                if let (Some(to), false) = (client, c.load(Ordering::Relaxed)) {
                    let _ = front.send_to(&buf[..n], to);
                }
            }
        }
    });
    let o = Offer {
        port: relay_port,
        ..offer
    };
    let tx = connect(&key, Ipv4Addr::LOCALHOST.into(), &o, CONNECT_TIMEOUT).unwrap();
    cut.store(true, Ordering::Relaxed);
    // 100 frames of 300 kB (30 MB) into a dead link: only a few frames' worth may be
    // accepted (quinn's 2 MB window plus about two frames waiting).
    let frame = vec![7u8; 300_000];
    let accepted = (0..100)
        .filter(|_| {
            let ok = tx.send(true, frame.clone());
            std::thread::sleep(Duration::from_millis(3));
            ok
        })
        .count();
    assert!(
        (3..=15).contains(&accepted),
        "{accepted} of 100 frames queued"
    );
    assert!(tx.pending.load(Ordering::Relaxed) <= 2 * 300_004 + 300_004);
}
