use super::{
    Adapt, EncodeCache, FrameQueue, MediaFrame, Plane, RateControl, Wants, sdk_at_least,
    target_size,
};
use idn_common::sync::LockOk as _;
use std::sync::Arc;

#[test]
fn rate_control_converges_and_respects_bounds() {
    // A toy encoder whose size halves every 8 Q steps down from Q92.
    let size = |q: f64| (400_000.0 * 2f64.powf((q - 92.0) / 8.0)) as usize;
    let mut rc = RateControl { q: 92.0, max: 92.0 };
    for _ in 0..40 {
        let b = size(rc.q);
        rc.update(b, 100_000.0);
    }
    let s = size(rc.q) as f64;
    assert!(
        (s / 100_000.0 - 1.0).abs() < 0.15,
        "settled at {s} bytes, Q {}",
        rc.q
    );
    // Generous budget: back up to the configured maximum, never beyond.
    for _ in 0..40 {
        rc.update(size(rc.q), 10_000_000.0);
    }
    assert_eq!(rc.quality(), 92);
    // Impossible budget: stops at the floor.
    for _ in 0..80 {
        rc.update(size(rc.q), 10.0);
    }
    assert_eq!(rc.quality(), 50);
}

#[test]
fn out_of_range_transport_ports_are_not_offers() {
    let w = |xml: &str| super::parse_wants(&crate::control::parse_element(xml).unwrap(), false);
    let ok = w(
        r#"<ndi_enabled_streams video_quic_port_v1="5990" video_quic_id_v1="7" audio_quic_id_v1="8"/>"#,
    );
    assert_eq!(ok.quic, Some((5990, 7, 8)));
    // 70000 would truncate to port 4464.
    let big = w(
        r#"<ndi_enabled_streams video_quic_port_v1="70000" video_quic_id_v1="7" audio_quic_id_v1="8" video_tcp_port_v1="0" audio_tcp_port_v1="5"/>"#,
    );
    assert_eq!((big.quic, big.tcp), (None, None));
}

#[test]
fn multi_tcp_pairing_takes_only_the_receivers_connection() {
    use std::net::{SocketAddr, TcpListener, TcpStream};
    let recv = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = recv.local_addr().unwrap().port();
    let fake_receiver = std::thread::spawn(move || {
        let (a, from) = recv.accept().unwrap();
        // Another host gets in first; then the receiver connects back from its address.
        let other =
            socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
        other
            .bind(&SocketAddr::from(([127, 0, 0, 2], 0)).into())
            .unwrap();
        other.connect(&from.into()).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(100));
        let back = TcpStream::connect(from).unwrap();
        (a, other, back)
    });
    let [_a, b] = super::tcp_pair("127.0.0.1".parse().unwrap(), port).unwrap();
    let (_a2, _other, back) = fake_receiver.join().unwrap();
    assert_eq!(b.peer_addr().unwrap(), back.local_addr().unwrap());
}

#[test]
fn receivers_cannot_fill_the_senders_memory_with_metadata() {
    use crate::frame::{Frame, kind};
    use std::io::{Read, Write};
    let sender = super::Sender::start(
        0,
        super::SenderConfig {
            name: "HOST (META)".into(),
            quality: 90,
            capabilities: Vec::new(),
            multicast: false,
            hx: false,
            target_mbps: None,
            color: Default::default(),
            secure: None,
            link: None,
            frame_streams: false,
            adapt_floor: None,
            loss_pct: super::LOSS_PCT,
            regions: false,
            mc: Default::default(),
            codec: None,
            route: None,
            identify: false,
        },
    )
    .unwrap();
    let mut c = std::net::TcpStream::connect(("127.0.0.1", sender.port())).unwrap();
    let send = |c: &mut std::net::TcpStream, k: u16, xml: &str| {
        c.write_all(&Frame::text(k, 0, xml).encode())
    };
    send(
        &mut c,
        kind::CONTROL,
        r#"<ndi_version text="3" video="7" audio="5"/>"#,
    )
    .unwrap();
    // Ten 900 kB messages: only the newest that fit in the byte budget are kept.
    let big = format!("<app_data>{}</app_data>", "x".repeat(900_000));
    for _ in 0..10 {
        send(&mut c, kind::METADATA, &big).unwrap();
    }
    let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let kept = loop {
        let m = sender.metadata.lock_ok();
        let bytes: usize = m.iter().map(|(n, x, _)| n.len() + x.len()).sum();
        if (bytes > 0 && m.len() == 4) || std::time::Instant::now() > end {
            break (m.len(), bytes);
        }
        drop(m);
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    assert!(kept.1 <= super::Sender::METADATA_BYTES_KEPT, "{kept:?}");
    assert_eq!(kept.0, 4, "{kept:?}");
    // A message over the control limit ends the session.
    let huge = format!("<app_data>{}</app_data>", "x".repeat(2 << 20));
    let _ = send(&mut c, kind::METADATA, &huge);
    c.set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .unwrap();
    let mut buf = [0u8; 4096];
    let closed = loop {
        match c.read(&mut buf) {
            Ok(0) => break true,
            Ok(_) => continue,
            Err(e) => break e.kind() == std::io::ErrorKind::ConnectionReset,
        }
    };
    assert!(closed, "the sender closed the connection");
}

#[test]
fn silent_and_excess_connections_are_dropped() {
    use std::io::Read;
    use std::time::{Duration, Instant};
    let sender = super::Sender::start(
        0,
        super::SenderConfig {
            name: "HOST (CAP)".into(),
            quality: 90,
            capabilities: Vec::new(),
            multicast: false,
            hx: false,
            target_mbps: None,
            color: Default::default(),
            secure: None,
            link: None,
            frame_streams: false,
            adapt_floor: None,
            loss_pct: super::LOSS_PCT,
            regions: false,
            mc: Default::default(),
            codec: None,
            route: None,
            identify: false,
        },
    )
    .unwrap();
    // Reads until the sender closes; returns the bytes it sent first.
    let until_closed = |c: &mut std::net::TcpStream, wait: Duration| -> Option<usize> {
        c.set_read_timeout(Some(wait)).unwrap();
        let mut got = 0;
        let mut b = [0u8; 4096];
        loop {
            match c.read(&mut b) {
                Ok(0) => return Some(got),
                Ok(n) => got += n,
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => return Some(got),
                Err(_) => return None, // still open
            }
        }
    };
    let t = Instant::now();
    // (From this machine itself: the total is the limit, not one address's 16.)
    let mut silent: Vec<_> = (0..super::MAX_SESSIONS)
        .map(|_| std::net::TcpStream::connect(("127.0.0.1", sender.port())).unwrap())
        .collect();
    std::thread::sleep(Duration::from_millis(300));
    let mut over = std::net::TcpStream::connect(("127.0.0.1", sender.port())).unwrap();
    assert_eq!(
        until_closed(&mut over, Duration::from_secs(3)),
        Some(0),
        "refused at once"
    );
    // The silent ones are given up after FIRST_MESSAGE.
    for c in &mut silent {
        assert!(until_closed(c, Duration::from_secs(15)).is_some());
    }
    let took = t.elapsed();
    assert!(
        took >= super::FIRST_MESSAGE && took < super::FIRST_MESSAGE + Duration::from_secs(4),
        "{took:?}"
    );
}

/// The multicast stream's queue, like a receiver's: audio sent on its own is kept
/// while a slow encode drops old pictures (it used to be a 2-slot channel that lost
/// audio blocks, audible as gaps).
#[test]
fn a_busy_encoder_drops_pictures_not_audio_blocks() {
    let frame = |picture: bool, tc: i64| MediaFrame {
        fourcc: crate::shq::Fourcc::Shq2,
        width: if picture { 16 } else { 0 },
        height: if picture { 16 } else { 0 },
        planes: Arc::new(if picture {
            vec![Plane {
                width: 16,
                height: 16,
                data: vec![0; 256],
            }]
        } else {
            Vec::new()
        }),
        frame_rate: (30, 1),
        audio: if picture {
            Vec::new()
        } else {
            crate::samples::Samples::share(vec![vec![0.0; 480]])
        },
        sample_rate: 48_000,
        timecode: tc,
        timestamp: tc,
        ..Default::default()
    };
    let q = FrameQueue::default();
    let mut dropped = 0;
    for i in 0..10 {
        dropped += q.push(Arc::new(frame(true, i * 10))).unwrap().pictures;
        for k in 1..4 {
            let d = q.push(Arc::new(frame(false, i * 10 + k))).unwrap();
            assert_eq!((d.pictures, d.sounds), (0, 0));
        }
    }
    let mut audio = 0;
    while let Some(f) = q.recv_timeout(std::time::Duration::ZERO) {
        audio += usize::from(f.planes.is_empty());
    }
    assert_eq!(audio, 30, "every audio block is still there");
    assert_eq!(dropped, 8, "all but the two newest pictures");
}

/// A block of sound a full queue drops counts as sound, not as a skipped picture: the
/// receiver's quality went down for it.
#[test]
fn a_dropped_block_of_sound_is_no_skipped_picture() {
    let sound = |tc: i64| MediaFrame {
        audio: crate::samples::Samples::share(vec![vec![0.0; 480]]),
        sample_rate: 48_000,
        timecode: tc,
        ..Default::default()
    };
    let q = FrameQueue::default();
    let (mut pictures, mut sounds) = (0, 0);
    // (Blocks of 10 ms: 50 have room.)
    for n in 0..55 {
        let d = q.push(Arc::new(sound(n))).unwrap();
        pictures += d.pictures;
        sounds += d.sounds;
    }
    assert_eq!((pictures, sounds), (0, 5));
}

/// Sound on its own waits by its time, not by its blocks: half a second of 32-sample
/// blocks all kept (past 64 of them, 43 ms, the oldest went), then the oldest goes, a
/// block for a block.
#[test]
fn small_blocks_of_sound_wait_by_their_time() {
    let sound = |samples: usize, tc: i64| {
        Arc::new(MediaFrame {
            audio: crate::samples::Samples::share(vec![vec![0.0; samples]]),
            sample_rate: 48_000,
            timecode: tc,
            ..Default::default()
        })
    };
    let q = FrameQueue::default();
    for n in 0..750 {
        let d = q.push(sound(32, n)).unwrap();
        assert_eq!((d.pictures, d.sounds), (0, 0), "block {n}");
    }
    let d = (750..760)
        .map(|n| q.push(sound(32, n)).unwrap().sounds)
        .sum::<u64>();
    assert!((9..=10).contains(&d), "{d}");
    // One longer than the bound takes the place of all that waited.
    q.push(sound(48_000, 1000)).unwrap();
    let left: Vec<i64> = std::iter::from_fn(|| q.recv_timeout(std::time::Duration::ZERO))
        .map(|f| f.timecode)
        .collect();
    assert_eq!(left, [1000]);
    // Messages on their own are still bounded.
    for _ in 0..2 * FrameQueue::MAX {
        q.push(Arc::new(MediaFrame::default())).unwrap();
    }
    let left = std::iter::from_fn(|| q.recv_timeout(std::time::Duration::ZERO)).count();
    assert_eq!(left, FrameQueue::MAX);
}

/// A queue full of small blocks of sound drops the pictures among them first, those
/// without sound of their own; the sound stays.
#[test]
fn a_full_queue_drops_a_picture_before_sound() {
    let sound = |tc: i64| MediaFrame {
        audio: crate::samples::Samples::share(vec![vec![0.0; 32]]),
        sample_rate: 48_000,
        timecode: tc,
        ..Default::default()
    };
    let picture = |tc: i64| MediaFrame {
        width: 16,
        height: 16,
        planes: Arc::new(vec![Plane {
            width: 16,
            height: 16,
            data: vec![0; 256],
        }]),
        timecode: tc,
        ..Default::default()
    };
    let q = FrameQueue::default();
    let most = FrameQueue::MAX as i64;
    q.push(Arc::new(sound(0))).unwrap();
    q.push(Arc::new(picture(1))).unwrap();
    for n in 2..most {
        let d = q.push(Arc::new(sound(n))).unwrap();
        assert_eq!((d.pictures, d.sounds), (0, 0));
    }
    let d = q.push(Arc::new(sound(most))).unwrap();
    assert_eq!((d.pictures, d.sounds), (1, 0), "the picture");
    let d = q.push(Arc::new(sound(most + 1))).unwrap();
    assert_eq!((d.pictures, d.sounds), (0, 0), "no sound");
    let left: Vec<i64> = std::iter::from_fn(|| q.recv_timeout(std::time::Duration::ZERO))
        .map(|f| f.timecode)
        .collect();
    let kept: Vec<i64> = (0..=most + 1).filter(|&n| n != 1).collect();
    assert_eq!(left, kept);
}

/// On the way to the QUIC driver, sound has room by its time and pictures by their number:
/// a burst of small blocks goes whole, a picture without room leaves its sound, and what
/// isn't taken is told.
#[test]
fn frames_for_the_quic_driver_keep_their_sound() {
    use super::{QuicFrame, QuicQueue};
    use std::time::Duration;
    let frame = |picture: bool, sound: Duration| {
        let mut msgs = Vec::new();
        if picture {
            msgs.push((true, vec![1]));
        }
        if !sound.is_zero() {
            msgs.push((false, vec![2]));
        }
        QuicFrame {
            msgs,
            hx_key: picture.then_some(false),
            regions_whole: None,
            sound,
        }
    };
    let ms = Duration::from_millis;
    let (q, rx) = QuicQueue::new();
    let take = || {
        let f = rx.try_recv().ok()?;
        q.waiting.taken(&f);
        Some(f)
    };
    // 500 blocks of 1 ms, and no more until one is taken.
    for n in 0..500 {
        assert_eq!(q.send(frame(false, ms(1))), (true, true), "block {n}");
    }
    assert_eq!(q.send(frame(false, ms(1))), (true, false));
    assert!(take().is_some());
    assert_eq!(q.send(frame(false, ms(1))), (true, true));
    assert_eq!(std::iter::from_fn(take).count(), 500);
    // Pictures: as many as may wait; the next one's sound goes without it.
    for _ in 0..QuicQueue::PICTURES {
        assert_eq!(q.send(frame(true, ms(20))), (true, true));
    }
    assert_eq!(q.send(frame(true, ms(20))), (false, true));
    assert_eq!(q.send(frame(true, Duration::ZERO)), (false, true));
    let got: Vec<QuicFrame> = std::iter::from_fn(take).collect();
    assert_eq!(got.len(), QuicQueue::PICTURES + 1);
    let last = got.last().unwrap();
    assert_eq!((last.msgs.len(), last.msgs[0].0), (1, false));
    assert_eq!(
        last.hx_key, None,
        "nothing said of a picture that isn't there"
    );
    // One block longer than the bound goes when nothing waits.
    assert_eq!(q.send(frame(false, ms(900))), (true, true));
    assert_eq!(q.send(frame(false, ms(1))), (true, false));
    // The driver gone: nothing is taken.
    drop(rx);
    assert_eq!(q.send(frame(true, ms(1))), (false, false));
}

/// The sound of a picture a receiver's queue drops still goes through this machine's
/// sound ring (§E.26): never numbered, it counted as written there by
/// another receiver's thread, and was neither written nor sent.
#[test]
fn the_sound_of_a_dropped_picture_goes_through_the_rings() {
    let cache = EncodeCache::default();
    let _rings = super::RingUse::new(&cache.machine, false);
    let frame = |tc: i64| MediaFrame {
        fourcc: crate::shq::Fourcc::Shq2,
        width: 16,
        height: 16,
        planes: Arc::new(vec![Plane {
            width: 16,
            height: 16,
            data: vec![0; 256],
        }]),
        frame_rate: (30, 1),
        audio: crate::samples::Samples::share(vec![vec![0.0; 1600]]),
        sample_rate: 48_000,
        timecode: tc,
        timestamp: tc,
        ..Default::default()
    };
    let q = FrameQueue::default();
    let kept = |f: &Arc<MediaFrame>, s: &Arc<MediaFrame>| cache.machine.number_like(f, s);
    // Three pictures for a queue of two: the first picture goes, its sound stays.
    for tc in 0..3 {
        let f = Arc::new(frame(tc));
        cache.machine.number(&f);
        q.push_keeping(f, &kept).unwrap();
    }
    let sound = q.recv_timeout(std::time::Duration::ZERO).unwrap();
    assert!(sound.planes.is_empty() && !sound.audio.is_empty());
    assert!(matches!(cache.machine.sound(&sound), super::InRing::At(_)));
}

/// Changed regions over QUIC (§E.15.3): once the driver skipped a picture, updates against
/// it are skipped too until a whole picture goes (they went, against a
/// picture the receiver never had).
#[test]
fn quic_skips_region_updates_after_a_skipped_picture_until_a_whole_one() {
    let mut need_key = false;
    let behind = 600 << 10; // unacknowledged: more than a small picture may wait behind
    let goes = |unacked: u64, whole: bool, need_key: &mut bool| {
        super::video_goes(10_000, unacked, Some(whole), need_key)
    };
    assert!(goes(0, true, &mut need_key));
    assert!(goes(0, false, &mut need_key));
    assert!(!goes(behind, false, &mut need_key), "skipped: behind");
    assert!(!goes(0, false, &mut need_key), "based on the skipped one");
    assert!(goes(0, true, &mut need_key), "a whole picture");
    assert!(goes(0, false, &mut need_key));
    // Without regions (or HX) a frame stands alone.
    assert!(!super::video_goes(10_000, behind, None, &mut need_key));
    assert!(super::video_goes(10_000, 0, None, &mut need_key));
}

/// After a path took long to open, the newest picture goes and the sound queued meanwhile
/// doesn't; HX dropped so is told.
#[test]
fn a_late_path_goes_on_from_the_newest_picture() {
    let frame = |tc: i64, hx: bool, sound: bool| {
        Arc::new(MediaFrame {
            timecode: tc,
            hx_video: hx.then(|| (*b"H264", false, vec![1])),
            audio: if sound {
                crate::samples::Samples::share(vec![vec![0.0; 480]])
            } else {
                Default::default()
            },
            ..Default::default()
        })
    };
    let q = FrameQueue::default();
    let newest = |first, rest: Vec<Arc<MediaFrame>>| {
        for f in rest {
            q.push(f).unwrap();
        }
        let (f, dropped_hx) = q.newest(first);
        assert!(q.recv_timeout(std::time::Duration::ZERO).is_none());
        (f.timecode, dropped_hx)
    };
    let (hx, sound) = (|tc| frame(tc, true, false), |tc| frame(tc, false, true));
    assert_eq!(newest(sound(0), vec![]), (0, false), "nothing waited");
    assert_eq!(newest(sound(0), vec![sound(1), sound(2)]), (2, false));
    assert_eq!(newest(sound(0), vec![hx(1), sound(2)]), (1, false));
    assert_eq!(newest(hx(0), vec![sound(1), hx(2), sound(3)]), (2, true));
}

#[test]
fn a_receiver_far_behind_on_hx_restarts_on_a_keyframe() {
    let hx = |n: usize, key: bool| MediaFrame {
        fourcc: crate::shq::Fourcc::Shq2,
        width: 64,
        height: 36,
        frame_rate: (30, 1),
        audio: crate::samples::Samples::share(vec![vec![0.0; 1600]]),
        sample_rate: 48_000,
        timecode: n as i64,
        timestamp: n as i64,
        hx_video: Some((*b"H264", key, vec![n as u8])),
        ..Default::default()
    };
    let q = FrameQueue::default();
    let (mut pictures_dropped, mut sounds_dropped) = (0, 0);
    // Nobody reads: the 65th frame finds the queue full.
    for n in 0..70 {
        let d = q.push(Arc::new(hx(n, n % 30 == 0))).unwrap();
        pictures_dropped += d.pictures;
        sounds_dropped += d.sounds;
    }
    let mut got = Vec::new();
    while let Some(f) = q.recv_timeout(std::time::Duration::ZERO) {
        got.push((f.timecode, f.hx_video.as_ref().map(|h| h.1)));
    }
    // The HX pictures left start on the newest queued keyframe (60) and run on; the
    // audio of the dropped ones stays (its newest half second, 15 blocks).
    let pictures: Vec<_> = got.iter().filter(|g| g.1.is_some()).collect();
    assert_eq!(
        pictures.first().map(|p| (p.0, p.1)),
        Some((60, Some(true))),
        "{pictures:?}"
    );
    assert_eq!(pictures.len(), 10);
    assert!(pictures.windows(2).all(|w| w[1].0 == w[0].0 + 1));
    assert_eq!(got.len(), 25);
    assert_eq!((pictures_dropped, sounds_dropped), (60, 45));
}

/// Far behind on HX with the newest keyframe at the very front of the full queue: no
/// picture goes out without its keyframe.
#[test]
fn a_full_hx_queue_never_loses_its_front_keyframe() {
    let hx = |n: usize, key: bool| MediaFrame {
        fourcc: crate::shq::Fourcc::Shq2,
        width: 64,
        height: 36,
        frame_rate: (30, 1),
        audio: crate::samples::Samples::share(vec![vec![0.0; 1600]]),
        sample_rate: 48_000,
        timecode: n as i64,
        timestamp: n as i64,
        hx_video: Some((*b"H264", key, vec![n as u8])),
        ..Default::default()
    };
    let q = FrameQueue::default();
    let drain = |q: &FrameQueue| -> Vec<(i64, bool)> {
        std::iter::from_fn(|| q.recv_timeout(std::time::Duration::ZERO))
            .filter_map(|f| f.hx_video.as_ref().map(|h| (f.timecode, h.1)))
            .collect()
    };
    // A keyframe, then deltas: the 65th frame finds the keyframe at the full queue's
    // front, and the receiver catches up right then.
    for n in 0..65 {
        q.push(Arc::new(hx(n, n == 0))).unwrap();
    }
    let caught_up = drain(&q);
    assert!(
        caught_up.first().is_none_or(|p| p.1),
        "pictures without their keyframe: {:?}",
        &caught_up[..caught_up.len().min(3)]
    );
    // Then it restarts on the next keyframe.
    for n in 65..90 {
        q.push(Arc::new(hx(n, n == 80))).unwrap();
    }
    let pictures = drain(&q);
    assert_eq!(pictures.first(), Some(&(80, true)), "{pictures:?}");
    assert!(pictures.windows(2).all(|w| w[1].0 == w[0].0 + 1));
}

#[test]
fn receivers_of_one_picture_share_one_encode() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let cache = Arc::new(EncodeCache::default());
    let encodes = Arc::new(AtomicUsize::new(0));
    let start = Arc::new(std::sync::Barrier::new(8));
    let threads: Vec<_> = (0..8)
        .map(|_| {
            let (cache, encodes, start) = (cache.clone(), encodes.clone(), start.clone());
            std::thread::spawn(move || {
                start.wait();
                let key = super::CacheKey {
                    content: 7,
                    new_format: true,
                    short_dc: true,
                    size: (1920, 1080),
                    quality: 92,
                    field_id: 0,
                    base: None,
                    precise: false,
                };
                cache.shq.get_or_encode(Some(key), || {
                    encodes.fetch_add(1, Ordering::Relaxed);
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    vec![1, 2, 3]
                })
            })
        })
        .collect();
    for t in threads {
        assert_eq!(*t.join().unwrap(), [1, 2, 3]);
    }
    assert_eq!(encodes.load(Ordering::Relaxed), 1);
}

/// An encode that gave nothing is not kept: a still picture keeps its key, and would have
/// stayed black until it changed.
#[test]
fn an_empty_encode_is_tried_again() {
    let cache = EncodeCache::default();
    let encoded = |payload: &[u8]| {
        let key = super::CacheKey {
            content: 7,
            new_format: true,
            short_dc: true,
            size: (1920, 1080),
            quality: 92,
            field_id: 0,
            base: None,
            precise: false,
        };
        cache.shq.get_or_encode(Some(key), || payload.to_vec())
    };
    assert!(encoded(&[]).is_empty());
    assert_eq!(*encoded(&[1, 2]), [1, 2]);
    assert_eq!(*encoded(&[3]), [1, 2], "and that one is kept");
}

/// Multicast with nobody on it wants no pictures; the first receiver on it does.
#[test]
fn multicast_wants_pictures_once_a_receiver_is_on_it() {
    let sender = sender_with("HOST (DEMAND)", None);
    assert!(!sender.samples_wanted() && !sender.pictures_taken());
    for demand in [(1, 0), (0, 1)] {
        *sender.mc_demand.lock_ok() = demand;
        assert!(sender.samples_wanted() && sender.pictures_taken());
        *sender.mc_demand.lock_ok() = (0, 0);
        assert!(!sender.samples_wanted() && !sender.pictures_taken());
    }
}

#[test]
fn adaptation_steps_down_to_the_floor_and_back_up() {
    let mut a = Adapt::new(92, 50);
    // Trouble every second: down 4 a time, never below 50.
    for n in 1..=20u64 {
        a.adjust(n, 0, 0);
    }
    assert_eq!(a.quality(), 50);
    // Clean, but not for 3 s yet: no change.
    a.adjust(20, 0, 0);
    assert_eq!(a.quality(), 50);
    // Clean for 3 s: up one step per look, up to 92.
    a.clean_since -= std::time::Duration::from_secs(3);
    for _ in 0..60 {
        a.adjust(20, 0, 0);
    }
    assert_eq!(a.quality(), 92);
    // A second of losses at the receiver counts as trouble too.
    a.adjust(20, 1, 0);
    assert_eq!(a.quality(), 88);
    // A floor above the output's quality is clamped to it.
    assert_eq!(Adapt::new(40, 50).quality(), 40);
}

/// Losses on the way count by their share of a second's messages; a message alone never.
#[test]
fn a_few_losses_on_the_way_are_no_trouble() {
    let r = |v_rx, v_lost, v_held, a_rx, a_lost| crate::ext::ReceiverReport {
        v_rx,
        v_lost,
        v_held,
        a_rx,
        a_lost,
        ..Default::default()
    };
    let from = r(600, 5, 2, 10_000, 7);
    let of = |now, pct| Adapt::losses(&from, &now, pct);
    let pct = super::LOSS_PCT;
    assert_eq!(of(r(659, 6, 2, 11_000, 8), pct), (false, false), "one each");
    assert_eq!(of(r(658, 7, 2, 10_998, 9), pct), (true, false), "2 of 60");
    assert_eq!(of(r(660, 5, 2, 10_990, 17), pct), (false, true), "1 %");
    assert_eq!(of(r(658, 7, 2, 10_990, 17), 5.0), (false, false), "set");
    // Held back at the receiver: not lost on the way.
    assert_eq!(of(r(660, 25, 22, 11_000, 7), pct), (false, false));
}

/// A receiver's reports, as they come: only the second with several pictures lost counts.
#[test]
fn reports_of_single_losses_leave_the_quality() {
    use crate::frame::{Frame, kind};
    use std::io::Write as _;
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};
    let sender = sender_with("HOST (LOSSES)", None);
    let mut c = std::net::TcpStream::connect(("127.0.0.1", sender.port())).unwrap();
    let mut send = |xml: &str| {
        c.write_all(&Frame::text(kind::CONTROL, 0, xml).encode())
            .unwrap()
    };
    send(r#"<ndi_version text="3" video="7" audio="5" x_idn_ext="stats/1"/>"#);
    // (Pictures received, lost.)
    for (v_rx, v_lost) in [(60, 0), (119, 1), (179, 1), (238, 2), (295, 5), (354, 6)] {
        let r = crate::ext::ReceiverReport {
            v_rx,
            v_lost,
            ..Default::default()
        };
        send(&r.to_xml());
    }
    let end = Instant::now() + Duration::from_secs(5);
    let lossy = loop {
        let shared = sender.clients.lock_ok().first().map(|c| c.shared.clone());
        if let Some(c) = shared
            && c.report.lock_ok().as_ref().is_some_and(|r| r.v_rx == 354)
        {
            break c.lossy.load(Ordering::Relaxed);
        }
        assert!(Instant::now() < end, "the reports arrive");
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(lossy, 1);
}

#[test]
fn hevc_goes_to_receivers_of_sdk_4_2_and_later() {
    assert!(sdk_at_least("4.2.0.0", [4, 2]));
    assert!(sdk_at_least("6.3.2.0", [4, 2]));
    assert!(sdk_at_least("5.0", [4, 2]));
    assert!(!sdk_at_least("4.1.3.0", [4, 2]));
    assert!(!sdk_at_least("3.8.0.0", [4, 2]));
    assert!(!sdk_at_least("", [4, 2]));
}

#[test]
fn requested_sizes_fit_inside_keep_the_aspect_or_take_an_exact_fraction() {
    let f = |w: usize, h: usize| MediaFrame {
        fourcc: crate::shq::Fourcc::Shq2,
        width: w,
        height: h,
        frame_rate: (30, 1),
        audio: Vec::new(),
        sample_rate: 48_000,
        timecode: 0,
        timestamp: 0,
        ..Default::default()
    };
    let want = |size: Option<(u32, u32)>, low: bool| Wants {
        size,
        low,
        ..Default::default()
    };
    assert_eq!(
        target_size(&f(1920, 1080), &want(Some((480, 270)), false)),
        (480, 270)
    );
    assert_eq!(
        target_size(&f(1920, 1080), &want(Some((480, 480)), false)),
        (480, 270)
    );
    assert_eq!(
        target_size(&f(1920, 1080), &want(Some((4000, 4000)), false)),
        (1920, 1080)
    );
    assert_eq!(target_size(&f(1920, 1080), &want(None, true)), (640, 360));
    assert_eq!(
        target_size(&f(1920, 1080), &want(None, false)),
        (1920, 1080)
    );
    // Rounded down to even sizes, still inside what was asked for.
    assert_eq!(
        target_size(&f(1000, 563), &want(Some((333, 999)), false)),
        (332, 186)
    );
    // A size just under an exact fraction gets the fraction (the scaler's fast path): a
    // switcher's multiview tile from 1080p and 2160p; one further off keeps its own.
    assert_eq!(
        target_size(&f(1920, 1080), &want(Some((476, 268)), false)),
        (480, 270)
    );
    assert_eq!(
        target_size(&f(3840, 2160), &want(Some((476, 268)), false)),
        (480, 270)
    );
    assert_eq!(
        target_size(&f(1920, 1080), &want(Some((450, 254)), false)),
        (450, 252)
    );
}

#[test]
fn odd_heights_go_out_even_and_huge_frame_metadata_is_left_off() {
    let (w, h) = (64usize, 33usize);
    let p = |pw: usize| Plane {
        width: pw,
        height: h,
        data: vec![100; pw * h],
    };
    let f = MediaFrame {
        fourcc: crate::shq::Fourcc::Shq2,
        width: w,
        height: h,
        planes: Arc::new(vec![p(w), p(w / 2), p(w / 2)]),
        frame_rate: (30, 1),
        audio: Vec::new(),
        sample_rate: 48_000,
        timecode: 0,
        timestamp: 0,
        metadata: Some(format!("<big>{}</big>", "x".repeat(5000))),
        ..Default::default()
    };
    let wants = Wants {
        video: true,
        new_format: true,
        ..Default::default()
    };
    let header = |f: &Arc<MediaFrame>| {
        let m = super::media_frames(f, &wants, 92, &EncodeCache::default(), None);
        let (fr, _) = crate::frame::Frame::decode(&m[0].1, &Default::default())
            .unwrap()
            .unwrap();
        crate::media::VideoHeader::parse(&fr.ext).unwrap()
    };
    let f = Arc::new(f);
    let vh = header(&f);
    assert_eq!((vh.width, vh.height), (64, 32), "§2.4: even height");
    assert_eq!(vh.metadata, None, "over 4 KB of header: left off");
    let mut f = Arc::try_unwrap(f).ok().expect("the only reference");
    f.metadata = Some("<small/>".into());
    assert_eq!(header(&Arc::new(f)).metadata.as_deref(), Some("<small/>"));
}

/// A 64 × 32 4:2:2 picture whose luma is `left` on its left half and `right` on its right,
/// with 16-bit planes (as P216 has them) whose luma is `left16` and `right16`.
fn halves(left: u8, right: u8, left16: u8, right16: u8) -> Arc<MediaFrame> {
    let (w, h) = (64usize, 32usize);
    let luma = |a: u8, b: u8| (0..w * h).map(move |i| if i % w < w / 2 { a } else { b });
    let chroma = || Plane {
        width: w / 2,
        height: h,
        data: vec![128; w / 2 * h],
    };
    let chroma16 = || crate::shq::Plane16 {
        width: w / 2,
        height: h,
        data: vec![128 << 8; w / 2 * h],
    };
    Arc::new(MediaFrame {
        width: w,
        height: h,
        planes: Arc::new(vec![
            Plane {
                width: w,
                height: h,
                data: luma(left, right).collect(),
            },
            chroma(),
            chroma(),
        ]),
        precise: Some(Arc::new(vec![
            crate::shq::Plane16 {
                width: w,
                height: h,
                data: luma(left16, right16).map(|v| u16::from(v) << 8).collect(),
            },
            chroma16(),
            chroma16(),
        ])),
        content_id: Some(1),
        ..Default::default()
    })
}

/// The picture a receiver wanting `w` decodes from the first message made of `f`.
fn sent_picture(f: &Arc<MediaFrame>, w: &Wants, cache: &EncodeCache) -> crate::shq::Picture {
    let m = super::media_frames(f, w, 92, cache, None);
    let (fr, _) = crate::frame::Frame::decode(&m[0].1, &Default::default())
        .unwrap()
        .unwrap();
    let vh = crate::media::VideoHeader::parse(&fr.ext).unwrap();
    let params = crate::shq::VideoParams {
        fourcc: vh.fourcc,
        width: vh.width,
        height: vh.height,
        field_id: vh.field_id,
    };
    crate::shq::decode(&params, &fr.payload, &Default::default()).unwrap()
}

/// A 16-bit source to a receiver that asked for a smaller picture: the whole picture,
/// scaled (it was coded from the 16-bit planes at the small size: their top-left corner).
#[test]
fn a_16_bit_source_at_a_smaller_size_is_the_whole_picture() {
    let f = halves(40, 200, 40, 200);
    let wants = Wants {
        video: true,
        new_format: true,
        size: Some((32, 16)),
        ..Default::default()
    };
    let pic = sent_picture(&f, &wants, &EncodeCache::default());
    assert_eq!((pic.width, pic.height), (32, 16));
    let (left, right) = (pic.planes[0].data[4], pic.planes[0].data[28]);
    assert!(
        left < 60 && right > 180,
        "left {left}, right {right}: the picture's right half is there"
    );
}

/// A source no wider than the proxy: its proxy receiver gets the 8-bit planes coded, a
/// full receiver the 16-bit ones, at the same size: two payloads, not one shared.
#[test]
fn a_small_16_bit_source_is_coded_apart_for_the_proxy_and_the_full_receiver() {
    // 8-bit planes unlike the 16-bit ones, to tell which a payload was coded from.
    let f = halves(40, 40, 200, 200);
    let cache = EncodeCache::default();
    let full = Wants {
        video: true,
        new_format: true,
        ..Default::default()
    };
    let proxy = Wants {
        low: true,
        ..full.clone()
    };
    let p = sent_picture(&f, &proxy, &cache);
    let g = sent_picture(&f, &full, &cache);
    assert_eq!((p.width, g.width), (64, 64));
    assert!(
        p.planes[0].data[0] < 60,
        "the proxy's from the 8-bit planes"
    );
    assert!(
        g.planes[0].data[0] > 180,
        "the full receiver's from the 16-bit ones"
    );
}

/// A block's account goes to the receivers that take one and to no other, though the
/// message made for one receiver is kept for the next.
#[test]
fn a_blocks_account_goes_to_those_that_take_it() {
    use idn_sound::time::{ACCOUNT_BYTES, Account, Clock};
    let account = Account::taken(96_000, 48_000, Clock::Site(7)).after(1_000);
    let block = |account| {
        Arc::new(MediaFrame {
            audio: crate::samples::Samples::share(vec![vec![0.5; 96]]),
            sample_rate: 48_000,
            account,
            ..Default::default()
        })
    };
    let cache = EncodeCache::default();
    let header = |f: &Arc<MediaFrame>, takes: bool| {
        let wants = Wants {
            audio: true,
            account: takes,
            ..Default::default()
        };
        let m = super::media_frames(f, &wants, 92, &cache, None);
        assert_eq!(m.len(), 1);
        let (fr, _) = crate::frame::Frame::decode(&m[0].1, &Default::default())
            .unwrap()
            .unwrap();
        fr.ext
    };
    let parsed = |b: &[u8]| crate::media::AudioHeader::parse(b).unwrap().account;
    let f = block(Some(account));
    // (Twice: made, then from the cache.)
    for _ in 0..2 {
        let (with, without) = (header(&f, true), header(&f, false));
        assert_eq!(parsed(&with), Some(account));
        assert_eq!(parsed(&without), None);
        assert_eq!(with.len(), without.len() + ACCOUNT_BYTES);
    }
    // A block without one: the same for both.
    let f = block(None);
    assert_eq!(header(&f, true), header(&f, false));
}

/// A sound block goes into its ring while a picture is being written into the other one: it
/// waits for no picture's copy.
#[test]
fn sound_goes_in_while_a_picture_is_copied() {
    let cache = EncodeCache::default();
    let _user = super::RingUse::new(&cache.machine, false);
    let picture = halves(40, 200, 41, 201);
    let sound = Arc::new(MediaFrame {
        audio: crate::samples::Samples::share(vec![vec![0.5; 96]]),
        sample_rate: 48_000,
        ..Default::default()
    });
    cache.machine.number(&picture);
    cache.machine.number(&sound);
    let mut during = None;
    let mut fill = |planes: &mut [&mut [u8]]| {
        during = Some(cache.machine.sound(&sound));
        planes.iter_mut().for_each(|p| p.fill(7));
        true
    };
    let at = cache.machine.picture_by(&picture, Some(&mut fill));
    assert!(matches!(at, super::InRing::At(_)), "{at:?}");
    assert!(matches!(during, Some(super::InRing::At(_))), "{during:?}");
    // The same picture for another receiver: the one there.
    assert_eq!(cache.machine.picture(&picture), at);
}

/// The last receiver gone while a picture is copied: its rings with it, and the picture
/// isn't counted as in the next ones.
#[test]
fn a_picture_copied_as_the_last_receiver_goes_is_in_no_ring() {
    let cache = EncodeCache::default();
    let mut user = Some(super::RingUse::new(&cache.machine, false));
    let picture = halves(40, 200, 41, 201);
    cache.machine.number(&picture);
    let mut fill = |_: &mut [&mut [u8]]| {
        drop(user.take());
        true
    };
    let at = cache.machine.picture_by(&picture, Some(&mut fill));
    assert_eq!(at, super::InRing::No);
    let m = cache.machine.rings.lock_ok();
    assert!(m.pic.is_none() && m.pictures_written.is_empty());
}

/// A 16-bit source in this machine's picture ring (§E.26): its 8-bit planes alone while no
/// receiver wants more, the 16-bit ones beside them while one does.
#[test]
fn the_ring_has_16_bit_planes_while_a_receiver_wants_them() {
    let cache = EncodeCache::default();
    let send = || {
        let f = halves(40, 200, 41, 201);
        cache.machine.number(&f);
        let super::InRing::At(seq) = cache.machine.picture(&f) else {
            panic!("not in the ring");
        };
        let ring = cache.machine.rings.lock_ok().pic.clone().unwrap();
        let got = crate::machine::get_picture(&ring, seq, true).unwrap();
        assert_eq!(got.planes, *f.planes, "the 8-bit planes as they are");
        assert!(got.high_precision);
        assert_eq!(got.precise.is_some(), cache.machine.has_precise(seq));
        if let Some(p) = &got.precise {
            assert_eq!(p, &**f.precise.as_ref().unwrap());
        }
        got.precise.is_some()
    };
    let _eight = super::RingUse::new(&cache.machine, false);
    assert!(!send(), "nobody wants them");
    let sixteen = super::RingUse::new(&cache.machine, true);
    assert!(send());
    drop(sixteen);
    assert!(!send(), "the one that did is gone");
    assert_eq!(cache.shq.encodes(), 0);
}

/// Pictures above 8 bits are wanted only by a receiver that says so (§E.7).
#[test]
fn a_receiver_says_whether_it_wants_more_than_8_bits() {
    let precise =
        |xml: &str| super::parse_wants(&crate::control::parse_element(xml).unwrap(), false).precise;
    assert!(precise(
        r#"<ndi_enabled_streams video="true" x_idn_precise="1"/>"#
    ));
    assert!(!precise(
        r#"<ndi_enabled_streams video="true" x_idn_precise="0"/>"#
    ));
    assert!(!precise(r#"<ndi_enabled_streams video="true"/>"#));
}

/// An IDN receiver answers every UDP probe (§6.3.1): one whose port answers neither is
/// behind a path UDP doesn't cross, and its media goes on the control connection instead
/// (UDP was used anyway: no media at all). An NDI receiver's silence proves nothing.
#[test]
fn udp_unanswered_by_an_idn_receiver_is_not_used() {
    use crate::transport::udp::{is_probe, probe_reply};
    use std::net::UdpSocket;
    use std::sync::atomic::{AtomicBool, Ordering};
    let ip: std::net::IpAddr = "127.0.0.1".parse().unwrap();
    let silent = UdpSocket::bind("127.0.0.1:0").unwrap();
    let port = silent.local_addr().unwrap().port();
    assert!(super::open_udp(ip, (port, 7), (port, 8), true).is_err());
    assert!(super::open_udp(ip, (port, 7), (port, 8), false).is_ok());
    let answering = UdpSocket::bind("127.0.0.1:0").unwrap();
    let port = answering.local_addr().unwrap().port();
    answering
        .set_read_timeout(Some(std::time::Duration::from_millis(50)))
        .unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let replier = {
        let stop = stop.clone();
        std::thread::spawn(move || {
            let mut b = [0u8; 64];
            while !stop.load(Ordering::Relaxed) {
                if let Ok((n, from)) = answering.recv_from(&mut b)
                    && is_probe(&b[..n], &[7, 8])
                {
                    let p: [u8; 7] = b[..7].try_into().unwrap();
                    let _ = answering.send_to(&probe_reply(&p), from);
                }
            }
        })
    };
    assert!(super::open_udp(ip, (port, 7), (port, 8), true).is_ok());
    stop.store(true, Ordering::Relaxed);
    replier.join().unwrap();
}

/// A receiver far behind on a shared encoder's HX, its queue cut with no keyframe left in
/// it, asks the encoder for one: nothing asked, and its picture waited
/// for the encoder's own interval, or a file's next keyframe.
#[test]
fn an_hx_cut_asks_the_shared_encoder_for_a_keyframe() {
    use super::{CodecHub, EncKey, EncSlot};
    use std::sync::atomic::{AtomicBool, Ordering};
    let slot = EncSlot {
        key: EncKey {
            codec: crate::codec::Codec::H264,
            size: None,
            low: false,
            every: None,
            only: false,
        },
        input: Arc::default(),
        subscribers: Default::default(),
        keyframe: AtomicBool::new(false),
        passing: AtomicBool::new(false),
        #[cfg(feature = "gpu")]
        gpu: Default::default(),
    };
    let q = Arc::new(FrameQueue::default());
    slot.subscribers.lock_ok().push(q.clone());
    let hx = |n: usize| {
        Arc::new(MediaFrame {
            hx_video: Some((*b"H264", n == 0, vec![n as u8])),
            ..Default::default()
        })
    };
    for n in 0..FrameQueue::MAX {
        CodecHub::deliver(&slot, hx(n));
    }
    assert!(!slot.keyframe.load(Ordering::Relaxed));
    // Nobody reads: the next finds the queue full, its only keyframe at the front.
    CodecHub::deliver(&slot, hx(FrameQueue::MAX));
    assert!(q.needs_key());
    assert!(slot.keyframe.load(Ordering::Relaxed));
}

/// A sound block that comes twice (straight, then from a shared encoder the receiver just
/// joined, out of its input) is taken once (heard twice).
#[test]
fn a_sound_block_is_taken_once() {
    use super::session::sound_sent_before;
    let block = || {
        Arc::new(MediaFrame {
            audio: crate::samples::Samples::share(vec![vec![0.0; 128]; 2]),
            sample_rate: 48_000,
            ..Default::default()
        })
    };
    let mut sent = std::collections::VecDeque::new();
    let a = block();
    assert!(!sound_sent_before(&mut sent, &a));
    let again = Arc::clone(&a);
    assert!(sound_sent_before(&mut sent, &again));
    // Blocks nobody holds any more aren't remembered.
    for _ in 0..100 {
        assert!(!sound_sent_before(&mut sent, &block()));
    }
    assert!(sent.len() <= 2, "{}", sent.len());
    assert!(sound_sent_before(&mut sent, &again));
    // Another block, the same sound: not the same block.
    assert!(!sound_sent_before(&mut sent, &block()));
}

/// A receiver taking its sound from this machine's rings (§E.26) gets no bundling, whatever
/// `x_idn_audio_ms` it asks: every block goes into the sound ring as it was made (
/// a joined block isn't numbered, counted as there already, and was lost). One
/// over the network asking the same still gets bundles.
#[test]
fn a_receiver_on_the_rings_gets_every_sound_block_unjoined() {
    use super::bundle::Bundle;
    use super::session::bundle_ms;
    let cache = EncodeCache::default();
    let _rings = super::RingUse::new(&cache.machine, false);
    let block = |k: i64| {
        let f = Arc::new(MediaFrame {
            audio: crate::samples::Samples::share(vec![vec![0.5; 32]; 2]),
            sample_rate: 48_000,
            timestamp: k * 6667,
            ..Default::default()
        });
        cache.machine.number(&f);
        f
    };
    let (mut ring, mut net) = (Bundle::default(), Bundle::default());
    let (mut to_ring, mut to_net) = (Vec::new(), Vec::new());
    for k in 0..16 {
        let f = block(k);
        to_ring.extend(ring.take(f.clone(), bundle_ms(10, false, true)));
        to_net.extend(net.take(f, bundle_ms(10, false, false)));
    }
    assert_eq!(to_ring.len(), 16, "each block as it was made");
    for f in &to_ring {
        assert!(matches!(cache.machine.sound(f), super::InRing::At(_)));
    }
    // 10 ms is 480 samples: fifteen blocks of 32 make one packet.
    assert_eq!(to_net.len(), 1);
    assert_eq!(to_net[0].audio[0].len(), 480);
    // (Such a joined block, on the rings, would count as there already.)
    assert_eq!(cache.machine.sound(&to_net[0]), super::InRing::Stale);
}

/// A receiver on this machine that can take the rings (§E.26) gets its sound unjoined from
/// before they are offered until it answers, whatever `x_idn_audio_ms` it asks (
/// a sound-only output's blocks were all joined, none was one the rings numbered,
/// and the rings were never offered). It said no, or didn't answer in time: joined as asked.
#[test]
fn a_receiver_that_can_take_the_rings_is_offered_them_before_any_joining() {
    use super::bundle::Bundle;
    use super::session::{RINGS_ANSWER_WAIT, bundle_ms, rings_unjoined};
    use std::time::Instant;
    let cache = EncodeCache::default();
    let _rings = super::RingUse::new(&cache.machine, false);
    let block = |k: i64| {
        let f = Arc::new(MediaFrame {
            audio: crate::samples::Samples::share(vec![vec![0.5; 32]; 2]),
            sample_rate: 48_000,
            timestamp: k * 6667,
            ..Default::default()
        });
        cache.machine.number(&f);
        f
    };
    let mut b = Bundle::default();
    let mut waiting = None;
    // Not offered yet: each block as it was made, written in the sound ring (with which the
    // session offers the rings).
    let unjoined = rings_unjoined(true, false, false, &mut waiting);
    assert!(unjoined);
    let mut sent = Vec::new();
    for k in 0..4 {
        sent.extend(b.take(block(k), bundle_ms(10, false, unjoined)));
    }
    assert_eq!(sent.len(), 4);
    for f in &sent {
        assert!(matches!(cache.machine.sound(f), super::InRing::At(_)));
    }
    let (_, offer) = cache.machine.offer().expect("offered");
    assert!(offer.contains("audio_ring"), "{offer}");
    // Offered, the answer on its way: still each block as it was made.
    assert!(rings_unjoined(true, true, false, &mut waiting));
    assert!(waiting.is_some());
    // It took them: still each block as it was made.
    assert!(rings_unjoined(true, true, true, &mut waiting));
    // It said no (no candidate any more): joined as it asked, 10 ms of 32-sample blocks.
    let joined = rings_unjoined(false, true, false, &mut waiting);
    assert!(!joined);
    assert!(waiting.is_none());
    let mut sent = Vec::new();
    for k in 4..20 {
        sent.extend(b.take(block(k), bundle_ms(10, false, joined)));
    }
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].audio[0].len(), 480);
    // An offer unanswered in time: joined as asked; a yes later, unjoined again.
    let mut waiting = Instant::now().checked_sub(RINGS_ANSWER_WAIT);
    assert!(waiting.is_some());
    assert!(!rings_unjoined(true, true, false, &mut waiting));
    assert!(rings_unjoined(true, true, true, &mut waiting));
}

/// A receiver on multicast has nothing made for it: it is credited with what the stream put
/// on the wire while it was on it (a message was made for it alone, thrown
/// away, and counted), the full picture or the proxy and the sound. Its first look only
/// notes where the streams are.
#[test]
fn a_multicast_receiver_is_credited_with_what_the_stream_sent() {
    use super::McSent;
    use super::session::{GroupShare, group_share};
    let sent = McSent::default();
    // Sent before the receivers looked: not theirs.
    sent.message(0, 5_000);
    sent.frame([true, false, false]);
    let full = Wants {
        video: true,
        audio: true,
        ..Default::default()
    };
    let proxy = Wants {
        low: true,
        ..full.clone()
    };
    let (mut seen_full, mut seen_proxy) = (None, None);
    assert_eq!(
        group_share(&sent, &mut seen_full, &full),
        GroupShare::default()
    );
    assert_eq!(
        group_share(&sent, &mut seen_proxy, &proxy),
        GroupShare::default()
    );
    let mut seen_sound = seen_full;
    // An interlaced picture (two fields) with its proxy and a block of sound, then a block.
    sent.message(0, 40_000);
    sent.message(0, 39_000);
    sent.message(1, 9_000);
    sent.message(2, 800);
    sent.frame([true, true, true]);
    sent.message(2, 800);
    sent.frame([false, false, true]);
    assert_eq!(
        group_share(&sent, &mut seen_full, &full),
        GroupShare {
            video_messages: 2,
            pictures: 1,
            video_bytes: 79_000,
            audio_messages: 2,
            audio_bytes: 1_600,
        }
    );
    assert_eq!(
        group_share(&sent, &mut seen_proxy, &proxy),
        GroupShare {
            video_messages: 1,
            pictures: 1,
            video_bytes: 9_000,
            audio_messages: 2,
            audio_bytes: 1_600,
        }
    );
    // Nothing new: nothing more. Sound only: no pictures.
    assert_eq!(
        group_share(&sent, &mut seen_full, &full),
        GroupShare::default()
    );
    let sound = Wants {
        audio: true,
        ..Default::default()
    };
    assert_eq!(
        group_share(&sent, &mut seen_sound, &sound),
        GroupShare {
            audio_messages: 2,
            audio_bytes: 1_600,
            ..Default::default()
        }
    );
}

/// An encoder at one picture in N runs at the source's rate divided by N, in lowest terms
/// (§E.16.2, §E.18.3); without one, the source's rate as it is.
#[test]
fn an_encoder_at_one_picture_in_n_runs_at_the_lower_rate() {
    use super::hub::rate_every;
    assert_eq!(rate_every((60, 1), None), (60, 1));
    assert_eq!(rate_every((60, 1), Some(1)), (60, 1));
    assert_eq!(rate_every((60, 1), Some(2)), (30, 1));
    assert_eq!(rate_every((30, 1), Some(2)), (15, 1));
    assert_eq!(rate_every((25, 1), Some(2)), (25, 2));
    assert_eq!(rate_every((60000, 1001), Some(2)), (30000, 1001));
    assert_eq!(rate_every((30000, 1001), Some(2)), (15000, 1001));
    assert_eq!(rate_every((30, 1), Some(60)), (1, 2));
    // A rate without a denominator is taken as whole pictures a second.
    assert_eq!(rate_every((50, 0), Some(2)), (25, 1));
}

/// Changed regions around a 16-bit picture, which goes whole on its own path and becomes
/// the receiver's reference: the 8-bit picture after it goes whole too (it went as an
/// update against the 8-bit picture before, pasted onto the 16-bit one).
#[test]
fn a_whole_picture_follows_one_sent_outside_the_regions() {
    use super::Regions;
    let (w, h) = (128usize, 64usize);
    // Grey `v`, its first 16 lines of 16 samples `corner`.
    let picture = |v: u8, corner: u8, id: u64, precise: bool| {
        let luma = |i: usize| if i % w < 16 && i / w < 16 { corner } else { v };
        let planes = vec![
            Plane {
                width: w,
                height: h,
                data: (0..w * h).map(luma).collect(),
            },
            Plane {
                width: w / 2,
                height: h,
                data: vec![128; w / 2 * h],
            },
            Plane {
                width: w / 2,
                height: h,
                data: vec![128; w / 2 * h],
            },
        ];
        let sixteen = |p: &Plane| crate::shq::Plane16 {
            width: p.width,
            height: p.height,
            data: p.data.iter().map(|s| u16::from(*s) << 8).collect(),
        };
        Arc::new(MediaFrame {
            width: w,
            height: h,
            precise: precise.then(|| Arc::new(planes.iter().map(sixteen).collect())),
            planes: Arc::new(planes),
            content_id: Some(id),
            ..Default::default()
        })
    };
    let wants = Wants {
        video: true,
        new_format: true,
        ..Default::default()
    };
    let cache = EncodeCache::default();
    let mut regions = Regions::default();
    // Whether the picture goes as an update, sent (`true`) or skipped on its path.
    let mut update = |f: &Arc<MediaFrame>, sent: bool| {
        let m = super::media_frames(f, &wants, 92, &cache, Some(&mut regions));
        assert_eq!(m.len(), 1);
        regions.commit(sent);
        let (fr, _) = crate::frame::Frame::decode(&m[0].1, &Default::default())
            .unwrap()
            .unwrap();
        crate::media::VideoHeader::parse(&fr.ext).unwrap().fourcc == crate::regions::FOURCC
    };
    assert!(
        !update(&picture(60, 60, 1, false), true),
        "the first: whole"
    );
    assert!(update(&picture(60, 90, 2, false), true), "a small change");
    // A 16-bit picture the receiver never got changes nothing.
    assert!(!update(&picture(180, 180, 3, true), false));
    assert!(update(&picture(60, 100, 4, false), true));
    // One it got does.
    assert!(!update(&picture(180, 180, 5, true), true));
    assert!(
        !update(&picture(60, 110, 6, false), true),
        "whole after the 16-bit picture"
    );
    assert!(update(&picture(60, 120, 7, false), true), "updates again");
}

/// A sender for the tests below, sending `codec` if given.
fn sender_with(name: &str, codec: Option<crate::codec::CodecOutput>) -> super::Sender {
    super::Sender::start(
        0,
        super::SenderConfig {
            name: name.into(),
            quality: 90,
            capabilities: Vec::new(),
            multicast: false,
            hx: false,
            target_mbps: None,
            color: Default::default(),
            secure: None,
            link: None,
            frame_streams: false,
            adapt_floor: None,
            loss_pct: super::LOSS_PCT,
            regions: false,
            mc: Default::default(),
            codec,
            route: None,
            identify: false,
        },
    )
    .unwrap()
}

/// A receiver's control connection is given up on data left unacknowledged, as an input's
/// is: with the media on UDP, one that lost power stayed counted and was sent pictures for
/// about 15 minutes.
#[cfg(target_os = "linux")]
#[test]
fn a_receiver_that_vanished_is_given_up() {
    use crate::frame::{Frame, kind};
    use std::io::Write;
    use std::time::{Duration, Instant};
    let sender = sender_with("HOST (VANISH)", None);
    let mut c = std::net::TcpStream::connect(("127.0.0.1", sender.port())).unwrap();
    let hello = r#"<ndi_version text="3" video="7" audio="5"/>"#;
    c.write_all(&Frame::text(kind::CONTROL, 0, hello).encode())
        .unwrap();
    let end = Instant::now() + Duration::from_secs(5);
    let writer = loop {
        let w = sender
            .clients
            .lock_ok()
            .first()
            .and_then(|c| c.shared.writer.lock_ok().clone());
        match w {
            Some(w) => break w,
            None => assert!(Instant::now() < end, "no session"),
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let w = writer.lock_ok();
    assert_eq!(
        socket2::SockRef::from(&*w).tcp_user_timeout().unwrap(),
        Some(crate::transport::CONTROL_USER_TIMEOUT)
    );
}

/// Receivers asking for ever other sizes start no more encoders than the output may run: the
/// next joins the nearest that is no larger than it asked, or has none.
#[test]
fn an_output_runs_so_many_encoders_only() {
    use super::EncKey;
    use crate::codec::{Codec, CodecOutput};
    let mut out = CodecOutput::new(Arc::new(HevcOnly));
    out.max_encoders = 3;
    let sender = sender_with("HOST (SIZES)", Some(out));
    let hub = sender.codec_hub.as_ref().unwrap();
    let key = |size: Option<(u32, u32)>| EncKey {
        codec: Codec::Hevc,
        size,
        low: false,
        every: None,
        only: false,
    };
    let sizes = || {
        let mut s: Vec<_> = hub.slots.lock_ok().iter().map(|s| s.key.size).collect();
        s.sort();
        s
    };
    let queues: Vec<Arc<FrameQueue>> = (0..6).map(|_| Arc::default()).collect();
    let mut kept = Vec::new();
    for (q, size) in queues
        .iter()
        .zip([None, Some((640, 360)), Some((320, 180))])
    {
        kept.push(hub.subscribe(key(size), q.clone()).unwrap());
    }
    // Between two: the smaller of them; smaller than all: none.
    let joined = hub
        .subscribe(key(Some((600, 340))), queues[3].clone())
        .unwrap();
    assert_eq!(joined.key.size, Some((320, 180)));
    let joined = hub
        .subscribe(key(Some((1280, 720))), queues[4].clone())
        .unwrap();
    assert_eq!(joined.key.size, Some((640, 360)));
    assert!(
        hub.subscribe(key(Some((160, 90))), queues[5].clone())
            .is_none()
    );
    assert_eq!(sizes().len(), 3);
}

/// The smaller pictures an output makes are of a few sizes: past them a receiver gets the
/// nearest that is no larger, else the smallest.
#[test]
fn an_output_makes_so_many_sizes_only() {
    let sizes = super::Sizes::default();
    let most = super::Sizes::MOST as u32;
    for k in 1..=most {
        assert_eq!(sizes.given((k * 160, k * 90)), (k * 160, k * 90));
    }
    assert_eq!(sizes.given((330, 190)), (320, 180));
    assert_eq!(sizes.given((100, 50)), (160, 90));
    assert_eq!(sizes.given((1920, 1080)), (most * 160, most * 90));
    assert_eq!(sizes.given((320, 180)), (320, 180));
}

/// Receivers without credentials leave a part of the places to those with them, and give
/// theirs back.
#[test]
fn receivers_without_credentials_leave_places() {
    let held = Arc::default();
    let take = |counts| super::session::Unproven::take(&held, counts);
    let mut open: Vec<_> = (0..super::MAX_UNPROVEN)
        .map(|_| take(true).unwrap().unwrap())
        .collect();
    assert!(take(true).is_err());
    assert!(take(false).unwrap().is_none());
    open.pop();
    assert!(take(true).is_ok());
}

/// A hardware encoder of one codec, HEVC, that never opens.
struct HevcOnly;
impl crate::codec::EncoderFactory for HevcOnly {
    fn codecs(&self) -> Vec<crate::codec::Codec> {
        vec![crate::codec::Codec::Hevc]
    }
    fn open(
        &self,
        _: &crate::codec::EncoderConfig,
    ) -> std::io::Result<Box<dyn crate::codec::VideoEncoder>> {
        Err(std::io::Error::other("not in this test"))
    }
}

/// Once a source of compressed pictures has gone over to plain ones, its codec is no longer
/// chosen for receivers, nor joined where it still runs: this machine may have no encoder
/// for it.
#[test]
fn the_codec_of_a_source_gone_plain_is_not_chosen() {
    use super::hub::CODED_KEPT;
    use super::{EncKey, EncSlot};
    use crate::codec::{Codec, CodecOutput, CodedPicture};
    use std::sync::atomic::AtomicBool;
    let sender = sender_with("HOST (PLAIN)", Some(CodecOutput::new(Arc::new(HevcOnly))));
    let hub = sender.codec_hub.as_ref().unwrap();
    let picture = |n: u64| MediaFrame {
        width: 16,
        height: 16,
        content_id: Some(n),
        ..Default::default()
    };
    let coded = || CodedPicture {
        codec: Codec::H264,
        keyframe: true,
        data: vec![1],
        extra: Vec::new(),
    };
    let mut n = 0;
    let mut send = |compressed: bool| {
        n += 1;
        let f = picture(n);
        if compressed {
            sender.note_coded(&f, coded());
        }
        sender.send(f);
    };
    assert_eq!(hub.passing(), None);
    send(true);
    // A few plain ones between compressed ones change nothing; sound doesn't count.
    for _ in 0..3 {
        (0..CODED_KEPT - 1).for_each(|_| send(false));
        (0..2 * CODED_KEPT).for_each(|_| sender.send(MediaFrame::default()));
        assert_eq!(hub.passing(), Some(Codec::H264));
        send(true);
    }
    (0..CODED_KEPT).for_each(|_| send(false));
    assert_eq!(hub.passing(), None);

    // Its receivers' shared encoder still runs: no other receiver joins it, as one of a
    // codec encoded here is joined.
    for codec in [Codec::H264, Codec::Hevc] {
        hub.slots.lock_ok().push(Arc::new(EncSlot {
            key: EncKey {
                codec,
                size: None,
                low: false,
                every: None,
                only: false,
            },
            input: Arc::default(),
            subscribers: std::sync::Mutex::new(vec![Arc::default()]),
            keyframe: AtomicBool::new(false),
            passing: AtomicBool::new(false),
            #[cfg(feature = "gpu")]
            gpu: Default::default(),
        }));
    }
    assert_eq!(hub.running(None, false, None), [(Codec::Hevc, 1)]);
}

/// An encoder that misses the GPU's pictures asks for samples for itself; the output's
/// others go on taking theirs from the GPU.
#[cfg(feature = "gpu")]
#[test]
fn an_encoder_missing_the_gpu_leaves_the_others_on_it() {
    let (hardware, cpu) = (super::GpuUse::default(), super::GpuUse::default());
    assert!(hardware.may_try() && !hardware.ready(), "not tried yet");
    hardware.took();
    cpu.missed();
    assert!(hardware.may_try() && hardware.ready());
    assert!(!cpu.may_try() && !cpu.ready());
}

/// The frames skipped are the sender's total since it started: they stay counted when the
/// receiver goes (the total fell, and a graph of it read that as a new start). A connection
/// that never became a receiver adds none.
#[test]
fn skipped_frames_stay_counted_when_a_receiver_leaves() {
    use super::{ClientShared, ClientSlot};
    use std::sync::atomic::Ordering;
    let sender = sender_with("HOST (SKIPS)", None);
    let join = |skipped: u64, active: bool| {
        let shared = Arc::new(ClientShared {
            totals: sender.totals.clone(),
            ..Default::default()
        });
        shared.skipped.store(skipped, Ordering::Relaxed);
        shared.active.store(active, Ordering::Relaxed);
        let tx = Arc::new(FrameQueue::default());
        sender.clients.lock_ok().push(ClientSlot {
            tx: tx.clone(),
            shared,
        });
        tx
    };
    let first = join(7, true);
    let _second = join(3, true);
    let probe = join(100, false);
    assert_eq!(sender.status().skipped, 10);
    first.close();
    probe.close();
    assert_eq!(sender.status().skipped, 10, "ended, still listed");
    sender.send(MediaFrame::default());
    assert_eq!(sender.clients.lock_ok().len(), 1);
    assert_eq!(sender.status().skipped, 10, "taken off the list");
}

/// §2.4: an interlaced frame's two messages: the second field half a frame later (rounded
/// down) by its timecode, at the same timestamp, without the frame's metadata.
#[test]
fn the_second_field_is_half_a_frame_later_and_has_no_metadata() {
    let (w, h) = (64usize, 32usize);
    let p = |pw: usize| Plane {
        width: pw,
        height: h,
        data: vec![100; pw * h],
    };
    let wants = Wants {
        video: true,
        new_format: true,
        ..Default::default()
    };
    for (frame_rate, half) in [((30000, 1001), 166_833), ((25, 1), 200_000)] {
        let f = Arc::new(MediaFrame {
            fourcc: crate::shq::Fourcc::Shq2,
            width: w,
            height: h,
            planes: Arc::new(vec![p(w), p(w / 2), p(w / 2)]),
            frame_rate,
            timecode: 5_000_000,
            timestamp: 17_634_500_000_000_000,
            metadata: Some("<m/>".into()),
            interlaced: true,
            ..Default::default()
        });
        let fields: Vec<_> = super::media_frames(&f, &wants, 92, &EncodeCache::default(), None)
            .iter()
            .map(|(video, m)| {
                assert!(video);
                let (fr, _) = crate::frame::Frame::decode(m, &Default::default())
                    .unwrap()
                    .unwrap();
                let v = crate::media::VideoHeader::parse(&fr.ext).unwrap();
                (v.field_id, v.height, v.timecode, v.timestamp, v.metadata)
            })
            .collect();
        let at = 17_634_500_000_000_000;
        assert_eq!(
            fields,
            [
                (1, 16, 5_000_000, at, Some("<m/>".to_owned())),
                (2, 16, 5_000_000 + half, at, None),
            ],
            "{frame_rate:?}"
        );
    }
}
