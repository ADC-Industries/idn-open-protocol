use super::*;

#[test]
fn the_nodes_refusal_reads_plainly() {
    let e = quinn::ConnectionError::TransportError(quinn_proto::TransportError {
        code: quinn::TransportErrorCode::crypto(80),
        frame: None,
        reason: format!(
            "unexpected error: {}: IDN Node: this program waits for approval on the IDN Node (idn-node set program-allow=PATH, or the application carrying it) (approval)",
            crate::trust::pki::NODE_SIGNING
        ),
    });
    let e = connect_error(&e);
    assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(
        e.to_string(),
        "IDN Node: this program waits for approval on the IDN Node (idn-node set program-allow=PATH, or the application carrying it) (approval)"
    );
}
use std::io::{Read, Write};

type Got = Arc<Mutex<Vec<(MediaKind, Frame)>>>;

fn sink() -> (Sink, Got) {
    let got: Got = Default::default();
    let g = got.clone();
    (
        Arc::new(move |k, _, f| {
            if let Ok(f) = f {
                g.lock_ok().push((k, f));
            }
        }),
        got,
    )
}

fn server(secure: Option<SecureConfig>) -> (LinkServer, std::sync::mpsc::Receiver<Accepted>) {
    let (tx, rx) = std::sync::mpsc::channel();
    let tx = Mutex::new(tx);
    let s = LinkServer::bind(0, LinkConfig::ephemeral(), secure, move |a| {
        let _ = tx.lock_ok().send(a);
    })
    .unwrap();
    (s, rx)
}

fn dial(port: u16, secure: Option<&SecureConfig>, sink: Sink) -> io::Result<LinkClient> {
    connect(
        SocketAddr::from(([127, 0, 0, 1], port)),
        &LinkConfig::ephemeral(),
        secure,
        Limits::default(),
        sink,
        Duration::from_secs(3),
    )
}

/// Being behind shows as round-trip time above the path's floor.
#[test]
fn queueing_delay_is_the_round_trip_above_its_floor() {
    assert_eq!(super::queueing(300, 300), 0);
    assert_eq!(super::queueing(565_000, 300), 564_700);
    // The floor is the lowest seen, so a measurement below it is no queueing.
    assert_eq!(super::queueing(200, 300), 0);
}

/// The floor rises again with the path's base delay: it only ever fell,
/// so a connection migrated to a slower path counted all of its new delay as queueing.
#[test]
fn the_round_trip_floor_follows_a_slower_path() {
    let t0 = Instant::now();
    let at = |s: u64| t0 + Duration::from_secs(s);
    let mut f = super::RttFloor::new(t0);
    assert_eq!(f.update(1_000, t0), 1_000);
    // Queueing or a slower path: not told apart yet.
    assert_eq!(f.update(320_000, at(1)), 1_000);
    // The last window's floor still counts.
    assert_eq!(f.update(320_000, at(12)), 1_000);
    assert_eq!(f.update(320_000, at(22)), 320_000);
    // Lower again: at once.
    assert_eq!(f.update(2_000, at(23)), 2_000);
}

/// Skipping grows with the delay instead of switching on at a line.
#[test]
fn video_is_skipped_in_proportion_to_the_delay() {
    assert_eq!(super::skip_share(100_000, 150_000), 0.0);
    assert_eq!(super::skip_share(150_000, 150_000), 0.0);
    assert!((super::skip_share(205_000, 150_000) - 0.3667).abs() < 0.001);
    assert_eq!(super::skip_share(300_000, 150_000), 1.0);
    assert_eq!(super::skip_share(3_500_000, 150_000), 1.0);
}

#[test]
fn modes_follow_the_credentials_both_sides_have() {
    let site_a = SecureConfig::new("St Mark").unwrap();
    let site_b = SecureConfig::new("another site").unwrap();
    let mut strict = SecureConfig::new("St Mark").unwrap();
    strict.require = true;
    let cases: [(Option<&SecureConfig>, Option<&SecureConfig>, Option<&str>); 5] = [
        (None, None, Some("open")),
        (Some(&site_a), Some(&site_a), Some("s1")),
        (Some(&site_a), Some(&site_b), Some("open")),
        (Some(&site_a), None, Some("open")),
        (Some(&strict), None, None), // requires encryption: nothing in common
    ];
    for (srv, cli, want) in cases {
        let (s, rx) = server(srv.cloned());
        let r = dial(s.port(), cli, sink().0);
        match want {
            Some(m) => {
                let mut c = r.unwrap_or_else(|e| panic!("{m}: {e}"));
                assert_eq!(c.mode.name(), m);
                // A QUIC stream becomes visible to the peer with its first bytes (a
                // receiver sends ndi_version at once).
                c.control.write_all(b"x").unwrap();
                let a = rx.recv_timeout(Duration::from_secs(3)).unwrap();
                assert_eq!(a.mode.name(), m);
                assert_eq!(a.peer_fingerprint.len(), 64);
                assert_eq!(c.peer_fingerprint.len(), 64);
            }
            None => {
                // No mode in common is a reason to fall back, not an attack.
                let e = r.err().expect("expected no common mode");
                assert_ne!(e.kind(), io::ErrorKind::PermissionDenied, "{e}");
            }
        }
    }
}

#[test]
fn control_and_media_flow() {
    let (s, rx) = server(None);
    let (snk, got) = sink();
    let mut c = dial(s.port(), None, snk).unwrap();
    c.control.write_all(b"hello sender").unwrap();
    let mut a = rx.recv_timeout(Duration::from_secs(3)).unwrap();
    let mut b = [0u8; 12];
    a.control.read_exact(&mut b).unwrap();
    assert_eq!(&b, b"hello sender");
    a.control.write_all(b"hello receiver").unwrap();
    let mut b = [0u8; 14];
    c.control.read_exact(&mut b).unwrap();
    assert_eq!(&b, b"hello receiver");

    let media = a.conn.media(false);
    let video = Frame::text(crate::frame::kind::VIDEO, 0, "<v/>");
    let audio = Frame::text(crate::frame::kind::AUDIO, 0, "<a/>");
    assert!(media.send(true, video.encode()));
    assert!(media.send(false, audio.encode()));
    let end = std::time::Instant::now() + Duration::from_secs(3);
    while got.lock_ok().len() < 2 && std::time::Instant::now() < end {
        std::thread::sleep(Duration::from_millis(10));
    }
    let g = got.lock_ok();
    assert!(
        g.iter()
            .any(|(k, f)| *k == MediaKind::Video && f.payload == video.payload)
    );
    assert!(
        g.iter()
            .any(|(k, f)| *k == MediaKind::Audio && f.payload == audio.payload)
    );
    drop(g);

    // The sender ends the session: the receiver's control stream sees the end.
    drop(a.control);
    c.control
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    assert_eq!(c.control.read(&mut [0u8; 8]).unwrap(), 0);
}

#[test]
fn key_memory_reports_a_changed_key_and_keeps_it() {
    let dir = idn_common::testing::TempDir::new("link-keys");
    let m = KeyMemory::with_file(dir.join("peers.tsv"));
    assert!(!m.check("HOST (Program)", "aa"));
    assert!(!m.check("host (program)", "aa"), "same key, any case");
    assert!(m.check("HOST (Program)", "bb"), "changed");
    assert!(
        !m.check("HOST (Program)", "bb"),
        "the new key is remembered"
    );
    m.flush();
    let again = KeyMemory::with_file(dir.join("peers.tsv"));
    assert!(
        again.check("HOST (Program)", "cc"),
        "remembered across restarts"
    );
    again.forget("HOST (Program)");
    assert!(!again.check("HOST (Program)", "dd"));
    // A memory dropped writes what was not written yet.
    drop(again);
    let third = KeyMemory::with_file(dir.join("peers.tsv"));
    assert!(third.check("HOST (Program)", "ee"), "kept at the drop");
}

/// A key checked as a receiver connects never waits for the disk (found 2026-12-10: the
/// whole file was written and synced on the session's thread, over a second on a busy
/// disk): with the file's write held up, checks still answer at once, and the file
/// catches up afterwards.
#[test]
fn a_key_check_does_not_wait_for_the_disk() {
    use idn_common::sync::LockOk as _;
    let dir = idn_common::testing::TempDir::new("link-keys-slow");
    let m = KeyMemory::with_file(dir.join("peers.tsv"));
    // The disk "busy": the write's turn held.
    let held = m.saved.lock_ok();
    let t = std::time::Instant::now();
    for i in 0..50 {
        assert!(!m.check(&format!("HOST (P{i})"), "aa"));
    }
    assert!(m.check("HOST (P0)", "bb"));
    assert!(
        t.elapsed() < std::time::Duration::from_millis(500),
        "checks waited {:?}",
        t.elapsed()
    );
    assert!(!dir.join("peers.tsv").exists(), "nothing written yet");
    drop(held);
    m.flush();
    let again = KeyMemory::with_file(dir.join("peers.tsv"));
    assert!(!again.check("HOST (P0)", "bb"));
    assert!(again.check("HOST (P49)", "cc"));
}

/// A receiver that names itself anew many times over (`ndi_identify`) starts one writer,
/// not a thread a name (found 2026-12-11): a burst while the disk is busy is written once
/// or twice, and the file ends with the newest keys without a flush.
#[test]
fn a_burst_of_key_changes_is_written_a_few_times_by_one_writer() {
    use idn_common::sync::LockOk as _;
    let dir = idn_common::testing::TempDir::new("link-keys-burst");
    let m = KeyMemory::with_file(dir.join("peers.tsv"));
    let held = m.saved.lock_ok();
    for i in 0..300 {
        m.check(&format!("HOST (P{i})"), "aa");
        m.check("HOST (Program)", &format!("k{i}"));
    }
    assert!(m.keys.lock_ok().writing, "one writer on its way");
    drop(held);
    let t = std::time::Instant::now();
    while m.keys.lock_ok().writing {
        assert!(
            t.elapsed() < std::time::Duration::from_secs(10),
            "the writer never ended"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let writes = m.keys.lock_ok().writes;
    assert!((1..=2).contains(&writes), "{writes} writes");
    // Read back while `m` lives (a drop would write what was missing).
    let again = KeyMemory::with_file(dir.join("peers.tsv"));
    assert!(!again.check("HOST (Program)", "k299"), "the newest key");
    assert!(!again.check("HOST (P299)", "aa"));
    assert!(!again.check("HOST (P0)", "aa"));
}

/// The names kept are bounded: the one seen longest ago goes, also across a restart.
#[test]
fn key_memory_keeps_the_names_seen_last() {
    let dir = idn_common::testing::TempDir::new("link-keys-bound");
    let m = KeyMemory::with_file(dir.join("peers.tsv"));
    for i in 0..MAX_PEERS {
        m.check(&format!("P{i}"), "aa");
    }
    // P0 seen again: P1 is now the oldest.
    assert!(!m.check("P0", "aa"));
    m.check("new", "aa");
    assert!(m.check("P0", "bb"), "kept");
    // (Back as a new name, P1 drops P2 in turn.)
    assert!(!m.check("P1", "bb"), "dropped for the new name");
    m.flush();
    // After a restart the oldest is still P3 (the file is kept oldest first).
    let again = KeyMemory::with_file(dir.join("peers.tsv"));
    again.check("newer", "aa");
    assert!(again.check("P4", "cc"), "kept");
    assert!(again.check("P1", "cc"), "kept");
    assert!(again.check("P0", "cc"), "kept");
    assert!(!again.check("P3", "cc"), "dropped after the restart");
}

#[test]
fn link_is_added_to_the_announcement() {
    let v = r#"<ndi_version text="3" x_idn_ext="resume/1 stats/1"/>"#;
    assert_eq!(
        announce(v),
        r#"<ndi_version text="3" x_idn_ext="resume/1 stats/1 link/1"/>"#
    );
    assert_eq!(announce(&announce(v)), announce(v));
    assert!(offered("resume/1 link/1") && !offered("resume/1 link/2"));
}

#[test]
fn per_frame_streams_abandon_a_late_frame_and_deliver_the_rest() {
    let (s, rx) = server(None);
    let (snk, got) = sink();
    let mut c = dial(s.port(), None, snk).unwrap();
    c.control.write_all(b"x").unwrap();
    let a = rx.recv_timeout(Duration::from_secs(3)).unwrap();
    let media = a.conn.media(true);
    let frame = |n: u8, size: usize| {
        let mut f = Frame::text(crate::frame::kind::VIDEO, 0, "<v/>");
        f.payload = vec![n; size];
        f.encode()
    };
    // 1 ms is far too short for 4 MB: abandoned, never delivered.
    media.set_deadline(Duration::from_millis(1));
    assert!(media.send(true, frame(1, 4 << 20)));
    std::thread::sleep(Duration::from_millis(200));
    // Then normal frames with a normal deadline.
    media.set_deadline(Duration::from_millis(500));
    for n in 2..6 {
        assert!(media.send(true, frame(n, 1000)));
        std::thread::sleep(Duration::from_millis(20));
    }
    let end = std::time::Instant::now() + Duration::from_secs(3);
    while got.lock_ok().len() < 4 && std::time::Instant::now() < end {
        std::thread::sleep(Duration::from_millis(10));
    }
    let g = got.lock_ok();
    let firsts: Vec<u8> = g.iter().map(|(_, f)| f.payload[0]).collect();
    // (On loopback the 4 MB frame now and then crosses within its deadline: then it is
    // delivered, first, and nothing is abandoned. Either way the rest come in order.)
    let (want, abandoned): (&[u8], u64) = if firsts.first() == Some(&1) {
        (&[1, 2, 3, 4, 5], 0)
    } else {
        (&[2, 3, 4, 5], 1)
    };
    assert_eq!(
        firsts, want,
        "the late frame never arrives (or comes in time, first), the others in order"
    );
    assert_eq!(media.abandoned(), abandoned);
}

/// One-way relays: each passes a link client's packets to the server at `port` from its
/// own port of 127.0.0.1 and drops every answer, as with first packets from a forged
/// address. Returns the ports the clients dial.
fn one_way_relays(port: u16, n: usize, end: Instant) -> Vec<u16> {
    let pairs: Vec<(UdpSocket, UdpSocket)> = (0..n)
        .map(|_| {
            let front = UdpSocket::bind("127.0.0.1:0").unwrap();
            let back = UdpSocket::bind("127.0.0.1:0").unwrap();
            back.connect(("127.0.0.1", port)).unwrap();
            front.set_nonblocking(true).unwrap();
            (front, back)
        })
        .collect();
    let ports = pairs
        .iter()
        .map(|(front, _)| front.local_addr().unwrap().port())
        .collect();
    std::thread::spawn(move || {
        let mut buf = vec![0u8; 65536];
        while Instant::now() < end {
            for (front, back) in &pairs {
                while let Ok((n, _)) = front.recv_from(&mut buf) {
                    let _ = back.send(&buf[..n]);
                }
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    });
    ports
}

/// A relay both ways between a link client and the server at `port` until `end`: the
/// port the client dials, and the count of the server's Retry packets.
fn counting_relay(port: u16, end: Instant) -> (u16, std::thread::JoinHandle<usize>) {
    let front = UdpSocket::bind("127.0.0.1:0").unwrap();
    let back = UdpSocket::bind("127.0.0.1:0").unwrap();
    back.connect(("127.0.0.1", port)).unwrap();
    for s in [&front, &back] {
        s.set_read_timeout(Some(Duration::from_millis(2))).unwrap();
    }
    let relay_port = front.local_addr().unwrap().port();
    let relay = std::thread::spawn(move || {
        let (mut client, mut retries) = (None, 0);
        let mut buf = vec![0u8; 65536];
        while Instant::now() < end {
            while let Ok((n, from)) = front.recv_from(&mut buf) {
                client = Some(from);
                let _ = back.send(&buf[..n]);
            }
            while let Ok(n) = back.recv(&mut buf) {
                // A QUIC v1 long header of type Retry (a Retry is never coalesced, so it
                // is the datagram's first packet). The type bits aren't header-protected.
                let version =
                    (n >= 5).then(|| u32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]));
                if buf[0] & 0xb0 == 0xb0 && version == Some(1) {
                    retries += 1;
                }
                if let Some(to) = client {
                    let _ = front.send_to(&buf[..n], to);
                }
            }
        }
        retries
    });
    (relay_port, relay)
}

/// With half the handshake places held by addresses that never answer (forged first
/// packets), more of them get a Retry and take no place: a real receiver proves its
/// address and still connects (they filled every place for the 10 s of
/// a handshake, and real receivers were refused).
#[test]
fn forged_first_packets_take_no_place_under_pressure() {
    let (s, rx) = server(None);
    let end = Instant::now() + Duration::from_secs(6);
    // More than all the places: without the proof, none would be left.
    let forgers: Vec<_> = one_way_relays(s.port(), MAX_HANDSHAKES + 8, end)
        .into_iter()
        .map(|port| {
            std::thread::spawn(move || {
                assert!(dial(port, None, sink().0).is_err(), "no answer reaches it");
            })
        })
        .collect();
    // Their first packets are in.
    std::thread::sleep(Duration::from_millis(500));
    let (port, relay) = counting_relay(s.port(), Instant::now() + Duration::from_secs(4));
    let mut c = dial(port, None, sink().0).expect("a real receiver connects");
    c.control.write_all(b"x").unwrap();
    let a = rx.recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(a.mode.name(), "open");
    assert!(relay.join().unwrap() >= 1, "it proved its address first");
    for f in forgers {
        f.join().unwrap();
    }
}

/// Without pressure a receiver gets no Retry: connecting takes no extra round trip.
#[test]
fn without_pressure_a_link_needs_no_retry() {
    let (s, rx) = server(None);
    let (port, relay) = counting_relay(s.port(), Instant::now() + Duration::from_secs(2));
    let mut c = dial(port, None, sink().0).expect("connects");
    c.control.write_all(b"x").unwrap();
    rx.recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(relay.join().unwrap(), 0, "no Retry");
}

/// Per-frame streams are opened in frame order (§E.13.2), also while frames wait for
/// stream credit (32 streams open at most): opened by each frame's own task, they got their
/// numbers in any order when credit came back, and the receiver, which takes the higher
/// number as the newer frame, showed older frames after newer ones.
#[test]
fn per_frame_streams_keep_frame_order_when_stream_credit_runs_out() {
    let (s, rx) = server(None);
    let (snk, got) = sink();
    let mut c = dial(s.port(), None, snk).unwrap();
    c.control.write_all(b"x").unwrap();
    let a = rx.recv_timeout(Duration::from_secs(3)).unwrap();
    let media = a.conn.media(true);
    media.set_deadline(Duration::from_secs(2));
    let frame = |n: u16| {
        let mut f = Frame::text(crate::frame::kind::VIDEO, 0, "<v/>");
        f.payload = n.to_be_bytes().repeat(500);
        f.encode()
    };
    // Far more frames at once than streams may be open; those that don't fit wait.
    let mut sent = 0;
    for n in 0..400u16 {
        while !media.send(true, frame(n)) {
            std::thread::sleep(Duration::from_millis(1));
        }
        sent += 1;
    }
    let end = std::time::Instant::now() + Duration::from_secs(5);
    let mut seen = 0;
    loop {
        std::thread::sleep(Duration::from_millis(200));
        let now = got.lock_ok().len();
        if now == seen || std::time::Instant::now() > end {
            break;
        }
        seen = now;
    }
    let order: Vec<u16> = got
        .lock_ok()
        .iter()
        .map(|(_, f)| u16::from_be_bytes([f.payload[0], f.payload[1]]))
        .collect();
    // (A frame that completes after a newer one is dropped as late, not shown: of 400
    // sent at once on 32 streams, most are.)
    assert!(order.len() >= 10, "{} of {sent} delivered", order.len());
    assert!(
        order.windows(2).all(|w| w[0] < w[1]),
        "out of frame order: {order:?}"
    );
}

/// On a path far too slow for the pictures, the sound still arrives whole: the pictures
/// leave it the room it needs.
#[test]
fn sound_stays_whole_on_a_path_too_slow_for_the_pictures() {
    let (s, rx) = server(None);
    let (snk, got) = sink();
    // The sender's media goes from the server to the client: the relay is slow that way.
    let port = crate::carrier::testing::slow_relay_from(s.port(), 6_000_000);
    let mut c = dial(port, None, snk).unwrap();
    c.control.write_all(b"x").unwrap();
    let a = rx.recv_timeout(Duration::from_secs(3)).unwrap();
    let media = a.conn.media(false);
    crate::carrier::testing::sound_stays_whole(
        |is_video, m| media.send(is_video, m),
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

fn lateness_over_the_link(per_frame: bool) -> Vec<Duration> {
    let (s, rx) = server(None);
    let (snk, got) = sink();
    let port = crate::carrier::testing::slow_relay_holding(
        s.port(),
        4_000_000,
        false,
        Duration::from_millis(600),
    );
    let mut c = dial(port, None, snk).unwrap();
    c.control.write_all(b"x").unwrap();
    let a = rx.recv_timeout(Duration::from_secs(3)).unwrap();
    let media = a.conn.media(per_frame);
    crate::carrier::testing::sound_lateness(
        15,
        |is_video, m| media.send(is_video, m),
        |pictures| {
            let want = if pictures {
                MediaKind::Video
            } else {
                MediaKind::Audio
            };
            got.lock_ok().iter().filter(|(k, _)| *k == want).count()
        },
    )
}

/// On a path too slow for the pictures, with a deep queue, the sound is whole and in time.
#[test]
fn sound_is_in_time_on_a_path_too_slow_for_the_pictures() {
    for per_frame in [false, true] {
        let late = lateness_over_the_link(per_frame);
        let carrier = format!("the link (a stream for each picture: {per_frame})");
        crate::carrier::testing::assert_in_time(&carrier, 15, &late);
    }
}
