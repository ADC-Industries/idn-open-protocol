use super::*;
use std::sync::atomic::AtomicUsize;

#[test]
fn visca_bytes() {
    assert_eq!(
        Move::Recall {
            preset: 3,
            speed: 1.0
        }
        .visca(),
        [vec![0x81, 0x01, 0x04, 0x3F, 0x02, 0x02, 0xFF]]
    );
    assert_eq!(
        Move::Store { preset: 1 }.visca(),
        [vec![0x81, 0x01, 0x04, 0x3F, 0x01, 0x00, 0xFF]]
    );
    // Right and up at full speed; left and stopped tilt.
    assert_eq!(
        Move::Drive {
            pan: 1.0,
            tilt: 1.0
        }
        .visca()[0],
        [0x81, 0x01, 0x06, 0x01, 0x18, 0x14, 0x02, 0x01, 0xFF]
    );
    assert_eq!(
        Move::Drive {
            pan: -0.5,
            tilt: 0.0
        }
        .visca()[0][6..8],
        [0x01, 0x03]
    );
    assert_eq!(Move::Zoom(1.0).visca()[0][4], 0x27);
    assert_eq!(Move::Zoom(-1.0).visca()[0][4], 0x37);
    assert_eq!(Move::Zoom(0.0).visca()[0][4], 0x00);
    // Focus: manual mode, then far / near at a speed; stopping needs no mode.
    let manual = vec![0x81, 0x01, 0x04, 0x38, 0x03, 0xFF];
    assert_eq!(
        Move::Focus(1.0).visca(),
        [manual.clone(), vec![0x81, 0x01, 0x04, 0x08, 0x27, 0xFF]]
    );
    assert_eq!(
        Move::Focus(-0.5).visca(),
        [manual, vec![0x81, 0x01, 0x04, 0x08, 0x34, 0xFF]]
    );
    assert_eq!(
        Move::Focus(0.0).visca(),
        [vec![0x81, 0x01, 0x04, 0x08, 0x00, 0xFF]]
    );
}

#[test]
fn ndi_messages_and_json() {
    assert_eq!(
        Move::Recall {
            preset: 1,
            speed: 1.0
        }
        .ndi(),
        [r#"<ntk_ptz_recall_preset index="0" speed="1.000000"/>"#]
    );
    // Right is negative pan speed on the wire.
    assert!(
        Move::Drive {
            pan: 1.0,
            tilt: 0.0
        }
        .ndi()[0]
            .contains(r#"pan_speed="-1.000000""#)
    );
    let m = Move::from_json(&json!({"move": "recall", "preset": 4, "speed": 0.5})).unwrap();
    assert_eq!(
        m,
        Move::Recall {
            preset: 4,
            speed: 0.5
        }
    );
    assert!(Move::from_json(&json!({"move": "store", "preset": 0})).is_err());
    assert_eq!(Move::from_json(&json!("home")).unwrap(), Move::Home);
    assert_eq!(
        Move::from_json(&json!({"move": "focus", "speed": -0.25})).unwrap(),
        Move::Focus(-0.25)
    );
    assert_eq!(
        Move::from_json(&json!({"move": "focus", "speed": 3})).unwrap(),
        Move::Focus(1.0)
    );
    assert_eq!(
        Move::Focus(0.5).ndi(),
        [r#"<ntk_ptz_focus_speed mode="manual" distance="0.500000"/>"#]
    );
    assert!(
        Move::from_json(&json!({"move": "spin"}))
            .unwrap_err()
            .contains("focus")
    );
    let c = Control::from_json(&json!({"visca": "ip", "address": "10.0.0.9"})).unwrap();
    assert_eq!(Control::from_json(&c.to_json()).unwrap(), c);
    assert_eq!(c.to_json()["reply_timeout_ms"], REPLY_TIMEOUT_MS);
    let c = json!({"visca": "udp", "address": "cam", "reply_timeout_ms": 250});
    assert!(matches!(
        Control::from_json(&c).unwrap(),
        Control::Visca {
            reply_timeout_ms: 250,
            ..
        }
    ));
    let c = json!({"visca": "udp", "address": "cam", "reply_timeout_ms": 0});
    assert!(Control::from_json(&c).is_err());
    assert_eq!(
        Control::from_json(&json!("network")).unwrap(),
        Control::Network
    );
}

#[test]
fn visca_over_ip_frames_its_commands() {
    let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
    rx.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let link = ViscaLink::new(
        Visca::Ip,
        &rx.local_addr().unwrap().to_string(),
        Duration::from_secs(1),
    );
    link.send(Move::Home).unwrap();
    link.send(Move::Recall {
        preset: 2,
        speed: 1.0,
    })
    .unwrap();
    let mut buf = [0u8; 64];
    let n = rx.recv(&mut buf).unwrap();
    assert_eq!(
        &buf[..n],
        [
            0x01, 0x00, 0x00, 0x05, 0, 0, 0, 1, 0x81, 0x01, 0x06, 0x04, 0xFF
        ]
    );
    let n = rx.recv(&mut buf).unwrap();
    assert_eq!(&buf[4..8], [0, 0, 0, 2]);
    assert_eq!(&buf[8..n], [0x81, 0x01, 0x04, 0x3F, 0x02, 0x01, 0xFF]);
}

#[test]
fn replies_parsed() {
    assert_eq!(Reply::parse(&[0x90, 0x41, 0xFF]), Some(Reply::Ack));
    assert_eq!(Reply::parse(&[0x90, 0x52, 0xFF]), Some(Reply::Done));
    assert_eq!(
        Reply::parse(&[0x90, 0x60, 0x02, 0xFF]),
        Some(Reply::Error(0x02))
    );
    // An inquiry's answer, a command, a broadcast: not replies.
    assert_eq!(Reply::parse(&[0x90, 0x50, 0x02, 0xFF]), None);
    assert_eq!(Reply::parse(&[0x81, 0x01, 0x06, 0x04, 0xFF]), None);
    assert_eq!(Reply::parse(&[0x88, 0x30, 0x02, 0xFF]), None);
    // VISCA over IP: payload type 0x0111, length 3, sequence 7, an ACK.
    let p = [0x01, 0x11, 0x00, 0x03, 0, 0, 0, 7, 0x90, 0x41, 0xFF];
    assert_eq!(ip_reply(&p), Some(&[0x90, 0x41, 0xFF][..]));
    assert_eq!(ip_reply(&p[..10]), None, "shorter than its length");
    let mut cmd = p;
    cmd[1] = 0x00;
    assert_eq!(ip_reply(&cmd), None, "a command, not a reply");
    let st = ReplyStatus {
        last: Some((Reply::Error(0x41), Instant::now())),
        answering: true,
    };
    let v = st.reply_json();
    assert_eq!(
        (v["state"].as_str(), v["error"].as_u64()),
        (Some("error"), Some(0x41))
    );
    assert!(v["ms"].is_u64());
    let none = ReplyStatus {
        last: None,
        answering: true,
    };
    assert_eq!(none.reply_json(), json!({"state": "none"}));
}

/// Waits up to 2 s for the link's status to satisfy `f`.
fn status_until(link: &ViscaLink, f: impl Fn(&ReplyStatus) -> bool) -> ReplyStatus {
    let end = Instant::now() + Duration::from_secs(2);
    loop {
        let s = link.status();
        if f(&s) || Instant::now() > end {
            return s;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_camera_that_answers_shows_ack_then_done() {
    let cam = UdpSocket::bind("127.0.0.1:0").unwrap();
    cam.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let link = ViscaLink::new(
        Visca::Ip,
        &cam.local_addr().unwrap().to_string(),
        Duration::from_millis(300),
    );
    let changes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let c = changes.clone();
    link.on_change(move || {
        c.fetch_add(1, Ordering::Relaxed);
    });
    assert_eq!(link.status().last, None);
    link.send(Move::Recall {
        preset: 2,
        speed: 1.0,
    })
    .unwrap();
    let mut buf = [0u8; 64];
    let (_, from) = cam.recv_from(&mut buf).unwrap();
    let reply = |r: &[u8]| {
        let mut p = vec![0x01, 0x11];
        p.extend_from_slice(&(r.len() as u16).to_be_bytes());
        p.extend_from_slice(&buf[4..8]);
        p.extend_from_slice(r);
        p
    };
    cam.send_to(&reply(&[0x90, 0x41, 0xFF]), from).unwrap();
    let s = status_until(&link, |s| s.last.is_some());
    assert_eq!(s.last.map(|l| l.0), Some(Reply::Ack));
    assert!(s.answering);
    cam.send_to(&reply(&[0x90, 0x51, 0xFF]), from).unwrap();
    let s = status_until(&link, |s| s.last.map(|l| l.0) == Some(Reply::Done));
    assert_eq!(s.last.map(|l| l.0), Some(Reply::Done));
    // Answered: still answering well past the timeout.
    std::thread::sleep(Duration::from_millis(500));
    assert!(link.status().answering);
    assert!(changes.load(Ordering::Relaxed) >= 2);
}

#[test]
fn a_silent_camera_is_not_answering() {
    let cam = UdpSocket::bind("127.0.0.1:0").unwrap();
    let link = ViscaLink::new(
        Visca::Udp,
        &cam.local_addr().unwrap().to_string(),
        Duration::from_millis(200),
    );
    link.send(Move::Home).unwrap();
    assert!(link.status().answering, "not yet: within the timeout");
    let s = status_until(&link, |s| !s.answering);
    assert!(!s.answering);
    assert_eq!(s.last, None);
    // A reply, late: answering again.
    let mut buf = [0u8; 64];
    let (_, from) = cam.recv_from(&mut buf).unwrap();
    cam.send_to(&[0x90, 0x51, 0xFF], from).unwrap();
    let s = status_until(&link, |s| s.answering);
    assert!(s.answering);
    assert_eq!(s.last.map(|l| l.0), Some(Reply::Done));
}

/// A link to `cam` and how often what the camera was told was lost.
fn link_counting_lost(how: Visca, at: std::net::SocketAddr) -> (ViscaLink, Arc<AtomicUsize>) {
    let link = ViscaLink::new(how, &at.to_string(), Duration::from_millis(200));
    let lost = Arc::new(AtomicUsize::new(0));
    let l = lost.clone();
    link.on_lost(move || {
        l.fetch_add(1, Ordering::Relaxed);
    });
    (link, lost)
}

fn comes_to(lost: &AtomicUsize, n: usize) -> bool {
    idn_common::testing::wait_until(Duration::from_secs(3), || lost.load(Ordering::Relaxed) == n)
}

/// A command refused, or not answered (each time, not only as the camera goes silent), is
/// said to be lost; one done isn't.
#[test]
fn commands_refused_or_unanswered_are_lost() {
    let cam = UdpSocket::bind("127.0.0.1:0").unwrap();
    cam.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let (link, lost) = link_counting_lost(Visca::Udp, cam.local_addr().unwrap());
    let recall = Move::Recall {
        preset: 2,
        speed: 1.0,
    };
    let mut buf = [0u8; 64];
    link.send(recall).unwrap();
    let (_, from) = cam.recv_from(&mut buf).unwrap();
    cam.send_to(&[0x90, 0x41, 0xFF, 0x90, 0x51, 0xFF], from)
        .unwrap();
    status_until(&link, |s| s.last.map(|l| l.0) == Some(Reply::Done));
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(lost.load(Ordering::Relaxed), 0, "done");
    link.send(recall).unwrap();
    cam.send_to(&[0x90, 0x60, 0x41, 0xFF], from).unwrap();
    assert!(comes_to(&lost, 1), "refused");
    link.send(recall).unwrap();
    assert!(comes_to(&lost, 2), "not answered");
    assert!(!link.status().answering);
    link.send(recall).unwrap();
    assert!(comes_to(&lost, 3), "not answered again");
}

/// A camera that closes its TCP connection (switched off) has lost what it was told.
#[test]
fn a_connection_the_camera_closes_is_lost() {
    use std::io::Read as _;
    let cam = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let (link, lost) = link_counting_lost(Visca::Tcp, cam.local_addr().unwrap());
    link.send(Move::Home).unwrap();
    let (mut conn, _) = cam.accept().unwrap();
    let mut buf = [0u8; 64];
    assert!(conn.read(&mut buf).unwrap() > 0);
    conn.write_all(&[0x90, 0x41, 0xFF, 0x90, 0x51, 0xFF])
        .unwrap();
    status_until(&link, |s| s.last.map(|l| l.0) == Some(Reply::Done));
    assert_eq!(lost.load(Ordering::Relaxed), 0);
    drop(conn);
    assert!(comes_to(&lost, 1));
}
