//! An OMT source and receiver over TCP here (§O.3, §O.4): pictures through VMX, sound,
//! metadata both ways, tally back to the source.

use idn_omt::vmx::to_uyvy;
use idn_omt::{Event, Receiver, Sender, SenderConfig};
use std::time::{Duration, Instant};

#[test]
fn a_source_and_a_receiver() {
    let tx = Sender::start(SenderConfig {
        announce: false,
        ..SenderConfig::new("Test")
    })
    .unwrap();
    let rx = Receiver::start(&format!("127.0.0.1:{}", tx.port()), true).unwrap();
    let (w, h) = (640usize, 360usize);
    let y: Vec<u8> = (0..w * h).map(|i| 16 + ((i % w) * 200 / w) as u8).collect();
    let (cb, cr) = (vec![90u8; w * h / 2], vec![160u8; w * h / 2]);
    let plane = |data: &[u8], pw: usize| idn_open_protocol::shq::Plane {
        width: pw,
        height: h,
        data: data.to_vec(),
    };
    let planes = [plane(&y, w), plane(&cb, w / 2), plane(&cr, w / 2)];
    let end = Instant::now() + Duration::from_secs(10);
    let (mut pictures, mut sound, mut connected, mut info) = (0, 0, false, false);
    let mut k = 0i64;
    while Instant::now() < end && (pictures < 10 || sound < 5 || !info) {
        let mut uyvy = to_uyvy(idn_open_protocol::shq::Fourcc::Shq2, &planes, None, w, h);
        tx.send_video(&mut uyvy, w, h, (30, 1), false, false, k * 333_333)
            .unwrap();
        tx.send_audio(&[vec![0.25; 1600], vec![0.0; 1600]], 48000, k * 333_333);
        k += 1;
        while let Some(e) = rx.recv(Duration::from_millis(30)) {
            match e {
                Event::Connected => connected = true,
                Event::Video(p) => {
                    assert_eq!((p.width, p.height, p.rate, p.alpha), (w, h, (30, 1), false));
                    // Below 720 lines: BT.601, as VMX codes it; a whole picture.
                    assert_eq!(
                        (p.color_space, p.preview, p.premultiplied),
                        (601, false, false)
                    );
                    let (y2, cb2, _, _) = idn_omt::vmx::uyvy_to_planes(&p.uyvy, w, h, false);
                    let off: i32 = y
                        .iter()
                        .zip(&y2)
                        .map(|(a, b)| (*a as i32 - *b as i32).abs())
                        .max()
                        .unwrap();
                    assert!(off <= 12, "luma off by {off}");
                    assert!((cb2[100] as i32 - 90).abs() <= 4);
                    pictures += 1;
                }
                Event::Audio {
                    sample_rate,
                    channels,
                    ..
                } => {
                    assert_eq!(sample_rate, 48000);
                    assert_eq!(channels.len(), 2);
                    assert_eq!(channels[0][10], 0.25);
                    assert!(channels[1].iter().all(|s| *s == 0.0));
                    sound += 1;
                }
                Event::Metadata(x) => info |= x.contains("OMTInfo") && x.contains("ADC Industries"),
                Event::Disconnected(e) => panic!("disconnected: {e}"),
            }
        }
    }
    assert!(
        connected && pictures >= 10 && sound >= 5 && info,
        "{connected} {pictures} {sound} {info}"
    );
    // Tally and metadata to the source.
    rx.set_tally(true, false);
    rx.send_metadata("<app hello=\"1\"/>");
    let end = Instant::now() + Duration::from_secs(5);
    let mut got = Vec::new();
    while Instant::now() < end && (tx.tally() != (true, false) || got.is_empty()) {
        got.extend(tx.recv_metadata());
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(tx.tally(), (true, false));
    assert_eq!(got, ["<app hello=\"1\"/>"]);
    assert_eq!(tx.connections(), 2);
}

/// Previews asked for (thumbnails had decoded the whole stream): an
/// eighth of each side, flagged; the sender's premultiplied alpha and the colour matrix
/// told on each picture; whole pictures again once previews are off.
#[test]
fn previews_alpha_and_colour() {
    let tx = Sender::start(SenderConfig {
        announce: false,
        ..SenderConfig::new("Preview test")
    })
    .unwrap();
    tx.set_premultiplied(true);
    // A small picture made with BT.709, said so: marked 709, not 601 by its height.
    tx.set_color_space(Some(709));
    let rx = Receiver::start(&format!("127.0.0.1:{}", tx.port()), false).unwrap();
    rx.set_preview(true);
    let (w, h) = (640usize, 360usize);
    let y = vec![120u8; w * h];
    let (cb, cr) = (vec![128u8; w * h / 2], vec![128u8; w * h / 2]);
    let a = vec![200u8; w * h];
    let plane = |data: &[u8], pw: usize| idn_open_protocol::shq::Plane {
        width: pw,
        height: h,
        data: data.to_vec(),
    };
    let planes = [plane(&y, w), plane(&cb, w / 2), plane(&cr, w / 2)];
    let alpha = plane(&a, w);
    let (mut previews, mut wholes) = (0, 0);
    let mut k = 0i64;
    let mut off_at: Option<Instant> = None;
    let end = Instant::now() + Duration::from_secs(15);
    while Instant::now() < end && (previews < 3 || wholes < 3) {
        let mut uyvy = to_uyvy(
            idn_open_protocol::shq::Fourcc::Shq2,
            &planes,
            Some(&alpha),
            w,
            h,
        );
        tx.send_video(&mut uyvy, w, h, (30, 1), true, false, k * 333_333)
            .unwrap();
        k += 1;
        while let Some(e) = rx.recv(Duration::from_millis(30)) {
            let Event::Video(p) = e else { continue };
            assert!(
                p.alpha && p.premultiplied,
                "premultiplied, as the source said"
            );
            assert_eq!(p.color_space, 709);
            if p.preview {
                assert!(off_at.is_none_or(|t| t.elapsed() < Duration::from_secs(1)));
                assert_eq!((p.width, p.height), (80, 45));
                assert_eq!(p.uyvy.len(), 80 * 45 * 2 + 80 * 45);
                previews += 1;
            } else if off_at.is_some() {
                assert_eq!((p.width, p.height), (w, h));
                wholes += 1;
            }
        }
        if previews >= 3 && off_at.is_none() {
            rx.set_preview(false);
            off_at = Some(Instant::now());
        }
    }
    assert!(
        previews >= 3 && wholes >= 3,
        "{previews} previews, {wholes} whole"
    );
}

/// A source with no sound: the receiver's audio connection stays, quiet, past the 10 s
/// read wait (it was ended and made again every 11 s).
#[test]
fn a_quiet_audio_connection_stays() {
    let tx = Sender::start(SenderConfig {
        announce: false,
        ..SenderConfig::new("Quiet test")
    })
    .unwrap();
    let rx = Receiver::start(&format!("127.0.0.1:{}", tx.port()), true).unwrap();
    let (w, h) = (640usize, 360usize);
    let plane = |v: u8, pw: usize| idn_open_protocol::shq::Plane {
        width: pw,
        height: h,
        data: vec![v; pw * h],
    };
    let planes = [plane(120, w), plane(128, w / 2), plane(128, w / 2)];
    let mut both_since: Option<Instant> = None;
    let mut k = 0i64;
    let end = Instant::now() + Duration::from_secs(30);
    while Instant::now() < end && both_since.is_none_or(|t| t.elapsed() < Duration::from_secs(13)) {
        let mut uyvy = to_uyvy(idn_open_protocol::shq::Fourcc::Shq2, &planes, None, w, h);
        tx.send_video(&mut uyvy, w, h, (10, 1), false, false, k * 1_000_000)
            .unwrap();
        k += 1;
        while let Some(e) = rx.recv(Duration::from_millis(20)) {
            if let Event::Disconnected(e) = e {
                panic!("disconnected: {e}");
            }
        }
        let n = tx.connections();
        match both_since {
            None if n == 2 => both_since = Some(Instant::now()),
            Some(t) => assert_eq!(n, 2, "a connection dropped {:?} in", t.elapsed()),
            None => {}
        }
        std::thread::sleep(Duration::from_millis(80));
    }
    assert!(
        both_since.is_some_and(|t| t.elapsed() >= Duration::from_secs(13)),
        "both connections up for 13 s"
    );
}

/// A receiver dropped lets go of both its connections at once: the quiet audio one too (it
/// stayed until its 10 s read wait ended).
#[test]
fn a_dropped_receiver_closes_both_connections() {
    let tx = Sender::start(SenderConfig {
        announce: false,
        ..SenderConfig::new("Drop test")
    })
    .unwrap();
    let rx = Receiver::start(&format!("127.0.0.1:{}", tx.port()), true).unwrap();
    let end = Instant::now() + Duration::from_secs(10);
    while tx.connections() < 2 && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(tx.connections(), 2, "both connections up");
    // Past the tally the source sends each one first: both quiet.
    std::thread::sleep(Duration::from_millis(500));
    let dropped = Instant::now();
    drop(rx);
    while tx.connections() > 0 && dropped.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        dropped.elapsed() < Duration::from_secs(3),
        "{} connections still up {:?} after the drop",
        tx.connections(),
        dropped.elapsed()
    );
}

/// A live source sending no pictures and no metadata: the receiver's video connection
/// stays, quiet, past the 10 s read wait (OMT has no keepalive message; it was ended and
/// made again every 11 s).
#[test]
fn a_quiet_video_connection_stays() {
    let tx = Sender::start(SenderConfig {
        announce: false,
        ..SenderConfig::new("Quiet video test")
    })
    .unwrap();
    let rx = Receiver::start(&format!("127.0.0.1:{}", tx.port()), false).unwrap();
    let mut up_since: Option<Instant> = None;
    let end = Instant::now() + Duration::from_secs(30);
    while Instant::now() < end && up_since.is_none_or(|t| t.elapsed() < Duration::from_secs(13)) {
        while let Some(e) = rx.recv(Duration::from_millis(100)) {
            if let Event::Disconnected(e) = e {
                panic!("disconnected: {e}");
            }
        }
        let n = tx.connections();
        match up_since {
            None if n == 1 => up_since = Some(Instant::now()),
            Some(t) => assert_eq!(n, 1, "the connection dropped {:?} in", t.elapsed()),
            None => {}
        }
    }
    assert!(
        up_since.is_some_and(|t| t.elapsed() >= Duration::from_secs(13)),
        "the video connection up for 13 s"
    );
}

/// A frame that stops midway (its header half sent, then nothing) still ends the
/// connection at the read wait: only quiet between frames is no failure.
#[test]
fn a_frame_cut_off_midway_ends_the_connection() {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let rx = Receiver::start(&l.local_addr().unwrap().to_string(), false).unwrap();
    let (mut s, _) = l.accept().unwrap();
    let f = idn_omt::wire::Frame::metadata("<x/>", 0).encode(None);
    std::io::Write::write_all(&mut s, &f[..8]).unwrap();
    let started = Instant::now();
    let end = started + Duration::from_secs(20);
    let mut gone = false;
    while Instant::now() < end && !gone {
        if let Some(e) = rx.recv(Duration::from_millis(100)) {
            gone = matches!(e, Event::Disconnected(_));
        }
    }
    assert!(gone, "still connected after {:?}", started.elapsed());
    drop(s);
}

/// A source serves 64 receivers, two connections each: one connection more is closed with
/// nothing sent on it, and taken again once another has gone.
#[test]
fn the_connection_after_the_last_is_refused() {
    use std::io::Read as _;
    use std::net::TcpStream;
    let tx = Sender::start(SenderConfig {
        announce: false,
        ..SenderConfig::new("Full test")
    })
    .unwrap();
    // (One that says nothing for 10 s is let go: each asks for metadata.)
    let hello = idn_omt::wire::Frame::metadata(idn_omt::wire::msg::SUBSCRIBE_METADATA, 0);
    let connect = || {
        let mut s = TcpStream::connect(("127.0.0.1", tx.port())).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        // (Refused already: the read tells.)
        let _ = hello.write(&mut s, None);
        s
    };
    let up = |n: usize| {
        let end = Instant::now() + Duration::from_secs(10);
        while tx.connections() != n && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(tx.connections(), n);
    };
    let mut all: Vec<TcpStream> = (0..128).map(|_| connect()).collect();
    up(128);
    let mut one = [0u8; 1];
    let got = connect().read(&mut one);
    assert!(
        match &got {
            Ok(n) => *n == 0,
            // (Closed with our words unread.)
            Err(e) => matches!(
                e.kind(),
                std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
            ),
        },
        "{got:?}"
    );
    assert_eq!(tx.connections(), 128);
    drop(all.pop());
    up(127);
    let mut again = connect();
    assert_eq!(again.read(&mut one).unwrap(), 1);
    up(128);
}
