use super::*;
use crate::frame::{Frame, kind};
use crate::quic::server::MAX_PER_ADDRESS;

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
    let key = Creds::Passphrase(
        crate::secure::SiteKey::from_passphrase("squic test passphrase").unwrap(),
    );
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
    // Reported, once for both its streams; and its address is held off.
    assert_eq!(*alarms.lock_ok(), [WRONG_TOKEN]);
    assert!(connect(&key, Ipv4Addr::LOCALHOST.into(), &offer, CONNECT_TIMEOUT).is_err());
}

#[test]
fn media_flows_and_is_bound_to_the_session_token() {
    let key = Creds::Passphrase(
        crate::secure::SiteKey::from_passphrase("squic test passphrase").unwrap(),
    );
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
    let key =
        Creds::Passphrase(crate::secure::SiteKey::from_passphrase("forged passphrase").unwrap());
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

/// One host with four addresses and no credentials answers every Retry and leaves its
/// handshakes unfinished, more of them than there are places: the sender that has the
/// credentials still connects. (They held every place, and it was refused.)
#[cfg(target_os = "linux")] // All of 127.0.0.0/8 is this machine's.
#[test]
fn unfinished_handshakes_of_one_host_keep_no_sender_out() {
    let creds = |p: &str| Creds::Passphrase(crate::secure::SiteKey::from_passphrase(p).unwrap());
    let (key, other) = (
        creds("the site's passphrase"),
        creds("somebody's passphrase"),
    );
    let (sink, got) = collecting_sink();
    let server = SquicServer::start(&key, 0, Limits::default(), sink).unwrap();
    let offer = server.new_session();
    let end = std::time::Instant::now() + Duration::from_secs(5);
    let stalled: Vec<_> = (2..6u8)
        .flat_map(|i| {
            let from = Ipv4Addr::new(127, 0, 0, i);
            crate::carrier::testing::stalling_relays(server.port(), from, true, 6, end)
        })
        .map(|port| {
            let (other, o) = (other.clone(), Offer { port, ..offer });
            std::thread::spawn(move || {
                let ip = Ipv4Addr::LOCALHOST.into();
                assert!(connect(&other, ip, &o, Duration::from_secs(3)).is_err());
            })
        })
        .collect();
    assert!(stalled.len() > PLACES.all);
    // Their handshakes are begun.
    std::thread::sleep(Duration::from_millis(800));
    let tx = connect(&key, Ipv4Addr::LOCALHOST.into(), &offer, CONNECT_TIMEOUT)
        .expect("the sender connects");
    tx.send(true, Frame::text(kind::VIDEO, 0, "x").encode());
    wait_for(&got, 1);
    assert_eq!(got.lock_ok().len(), 1);
    for t in stalled {
        t.join().unwrap();
    }
}

/// A sender that comes back takes the place of its address's oldest connection; the one that
/// carries the current session's media is closed last.
#[test]
fn a_newer_connection_replaces_an_idle_one_not_the_sessions() {
    let key = Creds::Passphrase(crate::secure::SiteKey::from_passphrase("many senders").unwrap());
    let (sink, got) = collecting_sink();
    let server = SquicServer::start(&key, 0, Limits::default(), sink).unwrap();
    let ip = Ipv4Addr::LOCALHOST.into();
    // An earlier session's token: its streams are closed, the connections stay.
    let stale = server.new_session();
    let offer = server.new_session();
    let live = connect(&key, ip, &offer, CONNECT_TIMEOUT).unwrap();
    live.send(true, Frame::text(kind::VIDEO, 0, "x").encode());
    wait_for(&got, 1);
    let others: Vec<_> = (0..MAX_PER_ADDRESS + 2)
        .map(|_| connect(&key, ip, &stale, CONNECT_TIMEOUT).expect("the newest is taken"))
        .collect();
    let end = std::time::Instant::now() + Duration::from_secs(5);
    while others[0].conn.close_reason().is_none() && std::time::Instant::now() < end {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        others[0].conn.close_reason().is_some(),
        "the oldest idle one"
    );
    assert!(live.conn.close_reason().is_none(), "the session's stays");
    live.send(true, Frame::text(kind::VIDEO, 0, "y").encode());
    wait_for(&got, 2);
    assert_eq!(got.lock_ok().len(), 2);
}

/// A receiver that turns a connection away before the handshake says nothing of either
/// side's credentials: the sender may go inline.
#[test]
fn a_refused_connection_allows_the_fallback() {
    let key =
        Creds::Passphrase(crate::secure::SiteKey::from_passphrase("a full house here").unwrap());
    let endpoint = {
        let _g = runtime().enter();
        quinn::Endpoint::server(
            server_config(&key).unwrap(),
            SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 0),
        )
        .unwrap()
    };
    let offer = Offer {
        port: endpoint.local_addr().unwrap().port(),
        video_id: 1,
        audio_id: 2,
        token: secure_random(),
    };
    runtime().spawn(async move {
        while let Some(incoming) = endpoint.accept().await {
            incoming.refuse();
        }
    });
    let r = connect(&key, Ipv4Addr::LOCALHOST.into(), &offer, CONNECT_TIMEOUT);
    assert!(matches!(r, Err(ConnectError::Unreachable(_))));
}

/// Credentials set again between a sender's Retry and its answer (a new session) leave
/// the Retry token good: a new config made a new token key, and the sender was refused
#[test]
fn a_retry_given_before_set_creds_still_checks() {
    use std::net::UdpSocket;
    let key =
        Creds::Passphrase(crate::secure::SiteKey::from_passphrase("retry passphrase").unwrap());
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
    let key =
        Creds::Passphrase(crate::secure::SiteKey::from_passphrase("site one passphrase").unwrap());
    let other =
        Creds::Passphrase(crate::secure::SiteKey::from_passphrase("site two passphrase").unwrap());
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

/// A relay to the server on `port` that can go silent, like a Wi-Fi link that stalls: its
/// own port, and the switch that cuts it.
fn relay_to(port: u16) -> (u16, Arc<AtomicBool>) {
    use std::net::UdpSocket;
    let front = UdpSocket::bind("127.0.0.1:0").unwrap();
    let back = UdpSocket::bind("127.0.0.1:0").unwrap();
    back.connect(("127.0.0.1", port)).unwrap();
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
    (relay_port, cut)
}

#[test]
fn a_stalled_link_skips_video_instead_of_queueing_it() {
    let key =
        Creds::Passphrase(crate::secure::SiteKey::from_passphrase("slow link passphrase").unwrap());
    let (sink, _got) = collecting_sink();
    let server = SquicServer::start(&key, 0, Limits::default(), sink).unwrap();
    let offer = server.new_session();
    let (relay_port, cut) = relay_to(server.port());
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
    assert!(tx.media.backlog().waiting(Kind::Pictures) <= 2 * 300_004 + 300_004);
}

/// Sound waiting on a stalled path doesn't keep pictures skipped: each kind is judged by
/// its own backlog.
#[test]
fn waiting_sound_does_not_skip_video() {
    let key = Creds::Passphrase(
        crate::secure::SiteKey::from_passphrase("much sound passphrase").unwrap(),
    );
    let (sink, _got) = collecting_sink();
    let server = SquicServer::start(&key, 0, Limits::default(), sink).unwrap();
    let offer = server.new_session();
    let (port, cut) = relay_to(server.port());
    let o = Offer { port, ..offer };
    let tx = connect(&key, Ipv4Addr::LOCALHOST.into(), &o, CONNECT_TIMEOUT).unwrap();
    cut.store(true, Ordering::Relaxed);
    // Sound until no more is taken: quinn's window is full, and well over a picture's
    // limit (512 kB) waits.
    let refused = (0..200).any(|_| {
        std::thread::sleep(Duration::from_millis(3));
        !tx.send(false, vec![7u8; 200_000])
    });
    assert!(refused, "the sound is bounded");
    let waiting = tx.media.backlog().waiting(Kind::Sound);
    assert!(waiting > 512 << 10, "{waiting} bytes of sound waiting");
    assert_eq!(tx.media.backlog().waiting(Kind::Pictures), 0);
    assert!(tx.send(true, vec![7u8; 50_000]), "the picture is taken");
}

/// On a path with a backlog, sound goes ahead of the pictures queued before it.
#[test]
fn waiting_sound_goes_ahead_of_video() {
    let key = Creds::Passphrase(
        crate::secure::SiteKey::from_passphrase("sound first passphrase").unwrap(),
    );
    let (sink, got) = collecting_sink();
    let server = SquicServer::start(&key, 0, Limits::default(), sink).unwrap();
    let offer = server.new_session();
    let (port, cut) = relay_to(server.port());
    let o = Offer { port, ..offer };
    let tx = connect(&key, Ipv4Addr::LOCALHOST.into(), &o, CONNECT_TIMEOUT).unwrap();
    cut.store(true, Ordering::Relaxed);
    let message = |kind: u16, bytes: usize| {
        Frame {
            kind,
            scrambled: true,
            version: 0,
            ext: vec![1; 20],
            payload: vec![7; bytes],
        }
        .encode()
    };
    // Both within quinn's window. The sound is the longer: sent in turns with the
    // picture, it would be whole only after it.
    assert!(tx.send(true, message(kind::VIDEO, 400_000)));
    std::thread::sleep(Duration::from_millis(100));
    assert!(tx.send(false, message(kind::AUDIO, 1_000_000)));
    std::thread::sleep(Duration::from_millis(100));
    cut.store(false, Ordering::Relaxed);
    wait_for(&got, 2);
    let order: Vec<_> = got.lock_ok().iter().map(|(k, _)| *k).collect();
    assert_eq!(order, [MediaKind::Audio, MediaKind::Video]);
}

/// On a path far too slow for the pictures, the sound still arrives whole: the pictures
/// waiting never take the room the sound needs.
#[test]
fn sound_stays_whole_on_a_path_too_slow_for_the_pictures() {
    let key =
        Creds::Passphrase(crate::secure::SiteKey::from_passphrase("slow path passphrase").unwrap());
    let (sink, got) = collecting_sink();
    let server = SquicServer::start(&key, 0, Limits::default(), sink).unwrap();
    let offer = server.new_session();
    // 6 Mbit/s for 20 Mbit/s of pictures and 3 Mbit/s of sound.
    let port = crate::carrier::testing::slow_relay_to(server.port(), 6_000_000);
    let o = Offer { port, ..offer };
    let tx = connect(&key, Ipv4Addr::LOCALHOST.into(), &o, CONNECT_TIMEOUT).unwrap();
    crate::carrier::testing::sound_stays_whole(
        |is_video, m| tx.send(is_video, m),
        |pictures| {
            let want = if pictures {
                MediaKind::Video
            } else {
                MediaKind::Audio
            };
            got.lock_ok().iter().filter(|(k, _)| *k == want).count()
        },
    );
}

/// On a path too slow for the pictures, with a deep queue, the sound is whole and in time.
#[test]
fn sound_is_in_time_on_a_path_too_slow_for_the_pictures() {
    let key =
        Creds::Passphrase(crate::secure::SiteKey::from_passphrase("slow path passphrase").unwrap());
    let (sink, got) = collecting_sink();
    let server = SquicServer::start(&key, 0, Limits::default(), sink).unwrap();
    let offer = server.new_session();
    let port = crate::carrier::testing::slow_relay_holding(
        server.port(),
        4_000_000,
        true,
        Duration::from_millis(600),
    );
    let o = Offer { port, ..offer };
    let tx = connect(&key, Ipv4Addr::LOCALHOST.into(), &o, CONNECT_TIMEOUT).unwrap();
    let late = crate::carrier::testing::sound_lateness(
        15,
        |is_video, m| tx.send(is_video, m),
        |pictures| {
            let want = if pictures {
                MediaKind::Video
            } else {
                MediaKind::Audio
            };
            got.lock_ok().iter().filter(|(k, _)| *k == want).count()
        },
    );
    crate::carrier::testing::assert_in_time("secure QUIC", 15, &late);
}
