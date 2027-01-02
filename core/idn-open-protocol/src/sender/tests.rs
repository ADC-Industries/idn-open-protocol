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
            networks: Default::default(),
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
            networks: Default::default(),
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

/// A picture of 16 x 16 with this timecode.
fn small_picture(timecode: i64) -> MediaFrame {
    MediaFrame {
        fourcc: crate::shq::Fourcc::Shq2,
        width: 16,
        height: 16,
        planes: Arc::new(vec![Plane {
            width: 16,
            height: 16,
            data: vec![0; 256],
        }])
        .into(),
        frame_rate: (30, 1),
        timecode,
        timestamp: timecode,
        ..Default::default()
    }
}

/// The multicast stream's queue, like a receiver's: a slow encode gets the newest pictures,
/// and the ones dropped for them are told.
#[test]
fn a_busy_encoder_gets_the_newest_pictures() {
    let q = FrameQueue::default();
    let dropped: u64 = (0..10)
        .map(|i| q.push(Arc::new(small_picture(i))).unwrap())
        .sum();
    let left: Vec<i64> = std::iter::from_fn(|| q.recv_timeout(std::time::Duration::ZERO))
        .map(|f| f.timecode)
        .collect();
    assert_eq!((dropped, left), (8, vec![8, 9]));
}

/// A receiver whose pictures take longer to read than they come goes on with the newest one
/// that waits, the others passed over and counted; messages between them still go, in order. On
/// pretend time: pictures 10 ms apart, each read for 25 ms; taken oldest first, one is 20 ms old
/// or more as its reading begins.
#[test]
fn a_slow_reader_takes_the_newest_picture() {
    use super::session::reads_slowly;
    use std::time::Duration;
    let message = |timecode: i64| {
        Arc::new(MediaFrame {
            timecode,
            ..Default::default()
        })
    };
    let next = |q: &FrameQueue| q.recv_timeout(Duration::ZERO);
    let q = FrameQueue::default();
    let (mut now, mut came) = (0, 0);
    let (mut slow, mut dropped, mut read) = (false, 0, 0);
    for turn in 0..20 {
        while came * 10 <= now {
            dropped += q.push(Arc::new(small_picture(came * 10))).unwrap();
            came += 1;
        }
        let mut f = next(&q).expect("one waits");
        if slow {
            let (newest, passed) = q.newest_picture(f);
            dropped += passed;
            f = newest;
        }
        assert!(turn == 0 || now - f.timecode < 10, "{now}: {}", f.timecode);
        read += 1;
        now += 25;
        slow = reads_slowly(slow, Duration::from_millis(25), (100, 1), false);
    }
    assert_eq!(read + dropped as i64, came, "every one read or counted");

    let q = FrameQueue::default();
    q.push(message(1)).unwrap();
    q.push(Arc::new(small_picture(2))).unwrap();
    q.push(message(3)).unwrap();
    let (f, passed) = q.newest_picture(Arc::new(small_picture(0)));
    assert_eq!((f.timecode, passed), (2, 1));
    let (f, passed) = q.newest_picture(f);
    assert_eq!((f.timecode, passed), (2, 0), "none newer");
    assert_eq!(q.newest_picture(message(0)).1, 0);
    let left: Vec<i64> = std::iter::from_fn(|| next(&q))
        .map(|f| f.timecode)
        .collect();
    assert_eq!(left, [1, 3]);
}

/// Slow is a picture that took longer than one lasts; one taken back before it was read changes
/// nothing, and no rate says nothing.
#[test]
fn a_read_longer_than_a_frame_is_slow() {
    use super::session::reads_slowly;
    let ms = std::time::Duration::from_millis;
    assert!(reads_slowly(false, ms(17), (60, 1), false));
    assert!(!reads_slowly(true, ms(16), (60, 1), false), "quick again");
    assert!(reads_slowly(true, ms(0), (60, 1), true), "taken back");
    assert!(!reads_slowly(false, ms(0), (60, 1), true));
    assert!(!reads_slowly(false, ms(17), (0, 1), false));
}

/// Messages on their own are bounded: a full queue drops a picture among them first, then
/// the oldest of them, which is no skipped picture.
#[test]
fn a_full_queue_drops_a_picture_before_a_message() {
    let message = |timecode: i64| {
        Arc::new(MediaFrame {
            timecode,
            ..Default::default()
        })
    };
    let q = FrameQueue::default();
    let most = FrameQueue::MAX as i64;
    q.push(message(0)).unwrap();
    q.push(Arc::new(small_picture(1))).unwrap();
    for n in 2..most {
        assert_eq!(q.push(message(n)), Some(0));
    }
    assert_eq!(q.push(message(most)), Some(1), "the picture");
    assert_eq!(q.push(message(most + 1)), Some(0), "a message");
    let left: Vec<i64> = std::iter::from_fn(|| q.recv_timeout(std::time::Duration::ZERO))
        .map(|f| f.timecode)
        .collect();
    assert_eq!(left, (2..=most + 1).collect::<Vec<_>>());
}

/// A receiver's thread that is wanted for something else than a picture comes back at once,
/// without one; the pictures stay.
#[test]
fn a_poked_queue_gives_nothing_once() {
    let q = FrameQueue::default();
    q.push(Arc::new(small_picture(1))).unwrap();
    q.poke();
    let long = std::time::Duration::from_secs(60);
    assert!(q.recv_timeout(long).is_none());
    assert_eq!(q.recv_timeout(long).map(|f| f.timecode), Some(1));
}

/// Sound and a picture handed over in one frame part at once (§2.4, §2.5): the sound first,
/// with its account and what the metadata says of the clock, then the picture with the rest.
/// Neither waits in a queue with the other.
#[test]
fn sound_and_picture_part_at_the_hand_over() {
    use idn_sound::time::{Account, Clock};
    let sender = sender_with("HOST (APART)", None);
    let taken: Arc<std::sync::Mutex<Vec<Arc<MediaFrame>>>> = Arc::default();
    let into = taken.clone();
    sender.tap(Arc::new(move |f: &Arc<MediaFrame>| {
        into.lock_ok().push(f.clone());
    }));
    let mark = crate::ext::clock_metadata("ab12");
    let account = Account::taken(96_000, 48_000, Clock::Own(7));
    let both = |metadata: String| MediaFrame {
        audio: crate::samples::Samples::share(vec![vec![0.5; 1600]; 2]),
        sample_rate: 48_000,
        account: Some(account),
        metadata: Some(metadata),
        content_id: Some(5),
        ..small_picture(40)
    };
    let marked = crate::ext::join_metadata(Some(mark.clone()), Some("<app/>"));
    sender.send(both(marked.unwrap()));
    sender.send(both("<app/>".into()));
    let taken = taken.lock_ok();
    let [sound, picture, unmarked, _] = &taken[..] else {
        panic!("{} frames", taken.len());
    };
    assert!(sound.planes.is_empty() && sound.width == 0);
    assert_eq!((sound.audio.len(), sound.timecode), (2, 40));
    assert_eq!(sound.account, Some(account));
    assert_eq!(sound.metadata.as_deref(), Some(mark.as_str()));
    assert_eq!(sound.content_id, None, "it can be joined to others");
    assert_eq!(unmarked.metadata, None);
    assert!(picture.audio.is_empty() && picture.account.is_none());
    assert_eq!((picture.width, picture.content_id), (16, Some(5)));
    assert!(picture.metadata.as_deref().unwrap().contains("<app/>"));
}

/// A picture handed to the sender too long ago goes when another comes, though there is room
/// for both, and the state says how old what waits is. The newest stays however old it gets.
#[test]
fn a_picture_that_waited_too_long_goes_for_the_next() {
    use std::time::{Duration, Instant};
    let now = Instant::now();
    let frame = |tc: i64, handed: Instant| {
        Arc::new(MediaFrame {
            handed: Some(handed),
            ..small_picture(tc)
        })
    };
    let old = now.checked_sub(Duration::from_secs(10)).unwrap();
    let q = FrameQueue::default();
    assert_eq!(q.push(frame(1, old)), Some(0));
    let w = q.waited(now);
    assert_eq!((w.waiting, w.oldest), (1, Duration::from_secs(10)));
    assert_eq!(q.push(frame(2, now)), Some(1));
    assert_eq!(q.waited(now).waiting, 1);
    let left: Vec<i64> = std::iter::from_fn(|| q.recv_timeout(Duration::ZERO))
        .map(|f| f.timecode)
        .collect();
    assert_eq!(left, [2]);
}

/// On the way to the QUIC driver, pictures have room by their number, and one that isn't
/// taken is told.
#[test]
fn pictures_for_the_quic_driver_are_bounded() {
    use super::{QuicFrame, QuicQueue};
    use std::sync::atomic::Ordering;
    let picture = || QuicFrame {
        msgs: vec![vec![1]],
        hx_key: Some(false),
        regions_whole: None,
    };
    let (q, rx) = QuicQueue::new();
    for _ in 0..QuicQueue::PICTURES {
        assert!(q.send(picture()));
    }
    assert!(!q.send(picture()));
    // (The driver takes one.)
    assert!(rx.try_recv().is_ok());
    q.waiting.fetch_sub(1, Ordering::Relaxed);
    assert!(q.send(picture()));
    assert_eq!(rx.try_iter().count(), QuicQueue::PICTURES);
    // The driver gone: nothing is taken.
    q.waiting.store(0, Ordering::Relaxed);
    drop(rx);
    assert!(!q.send(picture()));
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

/// After a path took long to open, the newest picture goes, not a message queued after it;
/// HX dropped so is told.
#[test]
fn a_late_path_goes_on_from_the_newest_picture() {
    let frame = |tc: i64, hx: bool| {
        Arc::new(MediaFrame {
            timecode: tc,
            hx_video: hx.then(|| (*b"H264", false, vec![1])),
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
    let (hx, message) = (|tc| frame(tc, true), |tc| frame(tc, false));
    assert_eq!(newest(message(0), vec![]), (0, false), "nothing waited");
    assert_eq!(newest(message(0), vec![message(1), message(2)]), (2, false));
    assert_eq!(newest(message(0), vec![hx(1), message(2)]), (1, false));
    assert_eq!(
        newest(hx(0), vec![message(1), hx(2), message(3)]),
        (2, true)
    );
}

#[test]
fn a_receiver_far_behind_on_hx_restarts_on_a_keyframe() {
    let hx = |n: usize, key: bool| MediaFrame {
        fourcc: crate::shq::Fourcc::Shq2,
        width: 64,
        height: 36,
        frame_rate: (30, 1),
        timecode: n as i64,
        timestamp: n as i64,
        hx_video: Some((*b"H264", key, vec![n as u8])),
        ..Default::default()
    };
    let q = FrameQueue::default();
    // Nobody reads: the 65th frame finds the queue full.
    let dropped: u64 = (0..70)
        .map(|n| q.push(Arc::new(hx(n, n % 30 == 0))).unwrap())
        .sum();
    // The HX pictures left start on the newest queued keyframe (60) and run on.
    let pictures: Vec<_> = std::iter::from_fn(|| q.recv_timeout(std::time::Duration::ZERO))
        .map(|f| (f.timecode, f.hx_video.as_ref().map(|h| h.1)))
        .collect();
    assert_eq!(pictures.first(), Some(&(60, Some(true))), "{pictures:?}");
    assert_eq!(pictures.len(), 10);
    assert!(pictures.windows(2).all(|w| w[1].0 == w[0].0 + 1));
    assert_eq!(dropped, 60);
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
        planes: Arc::new(vec![p(w), p(w / 2), p(w / 2)]).into(),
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
        let m = super::picture_messages(f, &wants, 92, &EncodeCache::default(), None);
        let (fr, _) = crate::frame::Frame::decode(&m[0], &Default::default())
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
        ])
        .into(),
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
    let m = super::picture_messages(f, w, 92, cache, None);
    let (fr, _) = crate::frame::Frame::decode(&m[0], &Default::default())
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
        let m = super::sound_message(f, &wants, &cache).expect("sound");
        let (fr, _) = crate::frame::Frame::decode(&m, &Default::default())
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

/// A file's AAC has its block's account too, for those that take one: some of a file's blocks go
/// as samples, and the numbers go on over both. Not where the AAC has another rate than the
/// block.
#[test]
fn a_file_s_aac_has_its_block_s_account() {
    use idn_sound::time::{Account, Clock};
    let account = Account::taken(96_000, 48_000, Clock::Site(7));
    let f = Arc::new(MediaFrame {
        audio: crate::samples::Samples::share(vec![vec![0.5; 1024]]),
        sample_rate: 48_000,
        account: Some(account),
        content_id: Some(7),
        ..Default::default()
    });
    for (rate, takes, want) in [
        (48_000, true, Some(account)),
        (48_000, false, None),
        (44_100, true, None),
    ] {
        let cache = EncodeCache::default();
        let coded = crate::codec::CodedAudio {
            data: vec![1; 16],
            config: vec![0x11, 0x88],
            samples: 1024,
            channels: 1,
            sample_rate: rate,
        };
        cache.sound.keep_coded(7, coded);
        let wants = Wants {
            audio: true,
            aac: true,
            account: takes,
            ..Default::default()
        };
        let m = super::sound_message(&f, &wants, &cache).expect("sound");
        let (fr, _) = crate::frame::Frame::decode(&m, &Default::default())
            .unwrap()
            .unwrap();
        let h = crate::media::AudioHeader::parse(&fr.ext).unwrap();
        assert_eq!(h.fourcc, crate::hx::FOURCC_AAC);
        assert_eq!(h.account, want, "{rate}, {takes}");
    }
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
    // (Its ring is made on a receiver's thread, never on the sound's.)
    assert!(cache.machine.sound(&sound).is_none());
    cache.machine.ready_sound();
    let mut during = None;
    let mut fill = |planes: &mut [&mut [u8]]| {
        during = Some(cache.machine.sound(&sound));
        planes.iter_mut().for_each(|p| p.fill(7));
        true
    };
    let at = cache.machine.picture_by(&picture, Some(&mut fill));
    assert!(matches!(at, super::InRing::At(_)), "{at:?}");
    assert!(matches!(during, Some(Some(_))), "{during:?}");
    // The same picture for another receiver: the one there.
    assert_eq!(cache.machine.picture(&picture), at);
}

/// The sound ring has slots for half a second of the blocks it is made for. Where they become
/// much shorter, one with more is made and offered, once the ring is full of them, and the
/// blocks go into the old one until then; a single short block changes nothing. Longer ones
/// that don't fit get another too, which still holds the short ones within the most memory a
/// ring takes, else only half a second of themselves.
#[test]
fn the_sound_ring_holds_half_a_second_of_any_blocks() {
    let cache = EncodeCache::default();
    let rings = &cache.machine;
    let _user = super::RingUse::new(rings, false);
    let put = |samples: usize| {
        let sound = MediaFrame {
            audio: crate::samples::Samples::share(vec![vec![0.5; samples]]),
            sample_rate: 48_000,
            ..Default::default()
        };
        rings.sound(&sound)
    };
    let offered = || {
        let offer = rings.offer().expect("shared memory").1;
        let offer = crate::control::parse_element(&offer).unwrap();
        let n = |k: &str| offer.attr(k).unwrap().parse::<usize>().unwrap();
        (n("audio_slot_bytes"), n("audio_slots"))
    };
    assert!(put(480).is_none(), "asked for");
    rings.ready_sound();
    let (_, first) = put(480).expect("in the ring");
    assert_eq!(offered(), (4096, 64));
    for _ in 0..3 {
        (0..63).for_each(|_| assert!(put(32).is_some()));
        assert!(put(480).is_some() && !rings.sound_wanted());
    }
    (0..64).for_each(|_| assert!(put(32).is_some()));
    assert!(rings.sound_wanted());
    assert_eq!(put(32).map(|at| at.1), Some(first), "still the old one");
    rings.ready_sound();
    assert_eq!(offered(), (4096, 1024));
    let (_, second) = put(32).expect("in the ring");
    assert!(second > first, "a new generation");
    // Longer ones again, as far as they fit: the same ring.
    (0..200).for_each(|_| assert_eq!(put(480).map(|at| at.1), Some(second)));
    assert!(!rings.sound_wanted());
    // Too long for its slots: one that holds both.
    assert!(put(1024).is_none());
    rings.ready_sound();
    assert_eq!(offered(), (8192, 1024));
    (0..1100).for_each(|_| assert!(put(32).is_some()));
    assert!(put(1024).is_some() && !rings.sound_wanted());
    // No room for 1024 of these.
    assert!(put(9600).is_none());
    rings.ready_sound();
    assert_eq!(offered(), (45_056, 64));
    assert!(put(9600).is_some());
    // Larger than any ring's slots: over the connection, and nothing is made for it.
    assert!(put(4 << 20).is_none() && !rings.sound_wanted());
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

/// Samples in memory the GPU wrote, for the tests: all `value`; how often they were read.
struct Elsewhere {
    value: u8,
    reads: std::sync::atomic::AtomicUsize,
    gone: std::sync::atomic::AtomicBool,
}

impl crate::picture::SamplesLater for Elsewhere {
    fn read(&self, planes: &mut [&mut [u8]]) -> bool {
        self.reads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        planes.iter_mut().for_each(|p| p.fill(self.value));
        self.there()
    }
    fn there(&self) -> bool {
        !self.gone.load(std::sync::atomic::Ordering::Relaxed)
    }
    fn done(&self) {
        self.gone.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// A 64x32 picture whose samples (all `value`) are to be read later, and what reads them.
fn left_there(value: u8, straight: bool) -> (Arc<MediaFrame>, Arc<Elsewhere>) {
    let from = Arc::new(Elsewhere {
        value,
        reads: Default::default(),
        gone: Default::default(),
    });
    let sizes = crate::shq::Fourcc::Shq2.plane_sizes(64, 32);
    let f = MediaFrame {
        width: 64,
        height: 32,
        planes: crate::picture::Planes8::later(sizes, from.clone(), straight),
        ..Default::default()
    };
    (Arc::new(f), from)
}

/// A picture left where the GPU wrote it is read by the first receiver's thread that takes it,
/// not as it is sent: straight into the ring while only receivers there want it, else once into
/// this memory for the ring and all others.
#[test]
fn a_picture_left_on_the_gpu_is_read_by_the_thread_that_takes_it() {
    use std::sync::atomic::Ordering::Relaxed;
    for straight in [true, false] {
        let cache = EncodeCache::default();
        let _user = super::RingUse::new(&cache.machine, false);
        let (f, from) = left_there(77, straight);
        cache.machine.number(&f);
        assert!(!f.samples_missing());
        assert_eq!(from.reads.load(Relaxed), 0, "sent, not read");
        let at = cache.machine.picture(&f);
        let super::InRing::At(seq) = at else {
            panic!("{at:?}");
        };
        // Another receiver of the ring finds it there.
        assert_eq!(cache.machine.picture(&f), at);
        assert_eq!(f.planes.is_made(), !straight, "copied here on the way");
        assert!(f.planes.bring());
        assert_eq!(from.reads.load(Relaxed), if straight { 2 } else { 1 });
        let ring = cache.machine.rings.lock_ok().pic.clone().unwrap();
        let got = crate::machine::get_picture(&ring, seq, false).unwrap();
        assert!(got.planes.iter().all(|p| !p.data.is_empty()));
        assert!(got.planes.iter().flat_map(|p| &p.data).all(|&v| v == 77));
    }
}

/// One taken back for a newer picture before anyone read it is passed over, not sent over the
/// connection in its place; the next goes into the ring, and nothing is encoded of the first.
#[test]
fn a_picture_taken_back_is_passed_over() {
    use crate::picture::SamplesLater as _;
    let cache = EncodeCache::default();
    let _user = super::RingUse::new(&cache.machine, false);
    for straight in [true, false] {
        let (gone, from) = left_there(1, straight);
        let (next, _) = left_there(2, straight);
        cache.machine.number(&gone);
        cache.machine.number(&next);
        from.done();
        assert_eq!(cache.machine.picture(&gone), super::InRing::Stale);
        let wants = Wants {
            video: true,
            ..Default::default()
        };
        assert!(super::picture_messages(&gone, &wants, 92, &cache, None).is_empty());
        let at = cache.machine.picture(&next);
        assert!(matches!(at, super::InRing::At(_)), "{at:?}");
    }
}

/// Pictures passed over are counted by how the receiver takes them then, and stay counted so
/// when it goes.
#[test]
fn passed_over_pictures_are_counted_by_the_receivers_kind() {
    use super::{ClientShared, ClientSlot, SkippedBy};
    use std::sync::atomic::Ordering::Relaxed;
    let sender = sender_with("HOST (KINDS)", None);
    let shared = Arc::new(ClientShared {
        totals: sender.totals.clone(),
        ..Default::default()
    });
    shared.active.store(true, Relaxed);
    let tx = Arc::new(FrameQueue::default());
    sender.clients.lock_ok().push(ClientSlot {
        tx: tx.clone(),
        shared: shared.clone(),
    });
    shared.passed_over(1);
    shared.machine_ok.store(5, Relaxed);
    shared.passed_over(1); // (the rings taken, its pictures not from there yet)
    shared.ring_pictures.store(true, Relaxed);
    shared.passed_over(3);
    shared.machine_gpu.store(true, Relaxed);
    shared.passed_over(4);
    let by = SkippedBy {
        connection: 2,
        memory: 3,
        gpu: 4,
    };
    let st = sender.status();
    assert_eq!((st.skipped, st.skipped_by), (9, by));
    tx.close();
    sender.send(MediaFrame::default());
    assert!(sender.clients.lock_ok().is_empty());
    let st = sender.status();
    assert_eq!((st.skipped, st.skipped_by), (9, by), "gone");
}

/// A picture on its way into the GPU ring (§E.27), its copy done when `done` says so.
#[cfg(feature = "gpu")]
fn a_copy(
    cache: &EncodeCache,
    f: &Arc<MediaFrame>,
    gseq: u64,
    depth: crate::picture::Depth,
    done: impl FnMut() -> bool + Send + 'static,
) -> Arc<crate::machine::Control> {
    use std::sync::atomic::Ordering;
    let control = cache.machine.rings.lock_ok().control().expect("a page");
    let slot = (gseq % crate::gpu::GPU_SLOTS as u64) as usize;
    let stamp = control.gpu_stamp(slot).expect("a stamp");
    stamp.store(gseq * 2 + 1, Ordering::Release);
    cache.machine.copying(super::GpuCopy {
        at: super::InGpuRing {
            number: cache.machine.number_of(f).expect("numbered"),
            slot: slot as u32,
            gseq,
            depth,
            deep: depth == crate::picture::Depth::Sixteen,
        },
        control: control.clone(),
        work: crate::gpu::GpuWork::looked_at(done),
        ring: None,
    });
    control
}

/// A picture whose copy on the GPU isn't done when the application's thread has put its
/// samples in the ring: that thread waits for nothing and rings no bell; the first
/// receiver's thread waits for the copy, stamps its slot, then rings it.
#[cfg(feature = "gpu")]
#[test]
fn a_copy_on_the_gpu_is_waited_for_on_a_receivers_thread() {
    use crate::picture::Depth::Eight;
    use std::sync::atomic::{AtomicBool, Ordering};
    let cache = EncodeCache::default();
    let _user = super::RingUse::new(&cache.machine, false);
    let picture = halves(40, 200, 41, 201);
    cache.machine.number(&picture);
    let looked = Arc::new(AtomicBool::new(false));
    let l = looked.clone();
    let control = a_copy(&cache, &picture, 1, Eight, move || {
        l.store(true, Ordering::Relaxed);
        true
    });
    let stamp = || control.gpu_stamp(1).unwrap().load(Ordering::Acquire);
    let mut fill = |planes: &mut [&mut [u8]]| {
        planes.iter_mut().for_each(|p| p.fill(7));
        true
    };
    let at = cache.machine.picture_by(&picture, Some(&mut fill));
    let super::InRing::At(seq) = at else {
        panic!("{at:?}");
    };
    assert!(!looked.load(Ordering::Relaxed), "not even looked at");
    assert_eq!(
        (stamp(), control.heads().0),
        (3, 0),
        "being written, not told"
    );
    assert_eq!(cache.machine.picture(&picture), at);
    assert_eq!((stamp(), control.heads().0), (2, seq));
    let m = cache.machine.rings.lock_ok();
    assert!(m.gpu_pending.is_empty() && m.unrung.is_empty());
    assert_eq!(m.gpu_written.len(), 1);
}

/// A slot given to a later picture before the earlier one's copy was looked at: its stamp
/// stays the later one's until that is done, and only the copies up to the picture asked
/// for are waited for.
#[cfg(feature = "gpu")]
#[test]
fn an_earlier_copy_never_stamps_a_later_pictures_slot() {
    use crate::picture::Depth::Eight;
    use std::sync::atomic::Ordering;
    let cache = EncodeCache::default();
    let _user = super::RingUse::new(&cache.machine, false);
    let (first, second) = (halves(40, 200, 41, 201), halves(40, 200, 41, 201));
    cache.machine.number(&first);
    cache.machine.number(&second);
    // (The same slot: as many numbers apart as there are slots.)
    let (a, b) = (1, 1 + crate::gpu::GPU_SLOTS as u64);
    a_copy(&cache, &first, a, Eight, || true);
    let control = a_copy(&cache, &second, b, Eight, || true);
    let stamp = || control.gpu_stamp(1).unwrap().load(Ordering::Acquire);
    cache.machine.picture(&first);
    assert_eq!(stamp(), b * 2 + 1, "the later one's, being written");
    assert_eq!(cache.machine.rings.lock_ok().gpu_pending.len(), 1);
    cache.machine.picture(&second);
    assert_eq!(stamp(), b * 2);
}

/// A picture in the GPU ring in 16 bits: with every receiver reading there, none of its
/// samples are copied into memory and no 8 bits made of them; with one reading memory
/// beside them, all are there. One rounded in its slot has its 16 bits in memory.
#[cfg(feature = "gpu")]
#[test]
fn a_picture_on_the_gpu_in_16_bits_leaves_its_samples_out() {
    use crate::picture::{
        Depth::{Eight, Sixteen},
        Planes8,
    };
    let cache = EncodeCache::default();
    let _user = super::RingUse::new(&cache.machine, true);
    let send = |depth| {
        let mut f = halves(40, 200, 41, 201);
        let sixteen = f.precise.clone().expect("a 16-bit picture");
        Arc::get_mut(&mut f).expect("not sent yet").planes = Planes8::from_sixteen(sixteen);
        cache.machine.number(&f);
        let number = cache.machine.number_of(&f).expect("numbered");
        a_copy(&cache, &f, number, depth, || true);
        let super::InRing::At(seq) = cache.machine.picture(&f) else {
            panic!("not in the ring");
        };
        let ring = cache.machine.rings.lock_ok().pic.clone().unwrap();
        let got = crate::machine::get_picture(&ring, seq, true).unwrap();
        assert!(got.high_precision && got.gpu.is_some());
        assert_eq!(got.gpu_depth, depth);
        assert_eq!(cache.machine.has_sixteen_on_gpu(seq), depth == Sixteen);
        assert_eq!(
            got.gpu_only,
            !f.planes.is_made(),
            "8 bits made to be written"
        );
        (got.gpu_only, got.precise.is_some())
    };
    let _deep = super::Take::new(&cache.machine, Some(Sixteen));
    assert_eq!(send(Sixteen), (true, false));
    let memory = super::Take::new(&cache.machine, None);
    assert_eq!(send(Sixteen), (false, true));
    drop(memory);
    assert_eq!(send(Sixteen), (true, false));
    assert_eq!(send(Eight), (false, true));
}

/// A receiver that takes 8 bits on the GPU, counted when 16-bit pictures were put there, is
/// told to read only from a later picture on.
#[cfg(feature = "gpu")]
#[test]
fn nobody_is_told_to_read_16_bits_as_8() {
    let cache = EncodeCache::default();
    let _user = super::RingUse::new(&cache.machine, false);
    let pictures = [1, 2, 3].map(|v| halves(v, v, v, v));
    pictures.iter().for_each(|f| cache.machine.number(f));
    let told = || pictures.each_ref().map(|f| !cache.machine.sixteen_from(f));
    assert_eq!(told(), [true; 3], "none in 16 bits");
    let second = cache.machine.number_of(&pictures[1]).expect("numbered");
    cache.machine.rings.lock_ok().gpu_sixteen = second;
    assert_eq!(told(), [false, false, true]);
}

/// A slot of the GPU ring has 16 bits a sample only while every receiver reading there
/// takes them; the ring is offered so for such a picture alone, never a smaller size's.
#[cfg(feature = "gpu")]
#[test]
fn a_slot_has_16_bits_while_every_reader_there_takes_them() {
    use crate::picture::Depth::{self, Eight, Sixteen};
    let Some(hand) = crate::gpu::open_device("test", true) else {
        idn_common::testing::skip("gpu", "no GPU here");
        return;
    };
    let sizes = [(64, 32), (32, 32), (32, 32)];
    let buffer = hand.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("test"),
        size: crate::gpu::slot_layout(&sizes, Sixteen).1,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    // What the picture is in its slot as, if it was put there.
    let put = |set: &super::MachineRings, number: u64, src: Depth, most: Depth| {
        let (from, _) = crate::gpu::slot_layout(&sizes, src);
        let there = set.put_gpu(number, &hand, (&buffer, src), &from, most);
        set.settle(number);
        let last = set.rings.lock_ok().gpu_written.back().map(|e| e.depth);
        last.filter(|_| there)
    };
    let offered = |set: &super::MachineRings| {
        let (_, offer) = set.offer().expect("shared memory");
        assert!(offer.contains(r#" gpu=""#), "{offer}");
        offer.contains(r#" gpu_bits="16""#)
    };
    let set = super::MachineRings::default();
    let _user = super::RingUse::new(&set, true);
    assert_eq!(put(&set, 1, Eight, Sixteen), None, "nobody reads there");
    if set.rings.lock_ok().gpu_failed {
        idn_common::testing::skip("gpu-feature", "this GPU can't share memory");
        return;
    }
    assert!(!offered(&set), "an 8-bit picture's ring");
    let before = set.offer().map(|o| o.0);
    let deep = super::Take::new(&set, Some(Sixteen));
    assert_eq!(put(&set, 2, Eight, Sixteen), Some(Eight));
    assert_eq!(set.offer().map(|o| o.0), before, "the same ring");
    assert_eq!(put(&set, 3, Sixteen, Sixteen), Some(Sixteen));
    assert!(offered(&set) && set.offer().map(|o| o.0) != before);
    let bytes = super::Take::new(&set, Some(Eight));
    assert_eq!(put(&set, 4, Sixteen, Sixteen), Some(Eight));
    assert_eq!(set.rings.lock_ok().gpu_sixteen, 3);
    drop(bytes);
    let memory = super::Take::new(&set, None);
    assert_eq!(put(&set, 5, Sixteen, Sixteen), Some(Sixteen));
    drop(memory);
    assert_eq!(put(&set, 6, Eight, Sixteen), Some(Eight));
    drop(deep);
    assert_eq!(put(&set, 7, Sixteen, Sixteen), None);
    // A smaller size's rings.
    let small = super::MachineRings::default();
    let _user = super::RingUse::new(&small, false);
    let _reader = super::Take::new(&small, Some(Sixteen));
    assert_eq!(put(&small, 1, Sixteen, Eight), Some(Eight));
    assert!(!offered(&small));
}

/// Whenever the GPU ring is replaced, the picture ring is: a receiver that still has the old
/// ones finds no picture there that is in the new GPU ring, whose slots' stamps it sees. When
/// the application gives another GPU or none, both go, and what it couldn't do is forgotten.
#[cfg(feature = "gpu")]
#[test]
fn old_rings_never_lead_to_a_new_gpu_ring() {
    use crate::picture::Depth::{self, Eight, Sixteen};
    let Some(hand) = crate::gpu::open_device("test", true) else {
        idn_common::testing::skip("gpu", "no GPU here");
        return;
    };
    let cache = EncodeCache::default();
    let set = &cache.machine;
    let _user = super::RingUse::new(set, false);
    let _reader = super::Take::new(set, Some(Eight));
    let f = halves(40, 200, 41, 201);
    let sizes: Vec<(u32, u32)> = (f.planes.sizes().iter())
        .map(|&(w, h)| (w as u32, h as u32))
        .collect();
    let buffer = hand.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("test"),
        size: crate::gpu::slot_layout(&sizes, Sixteen).1,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    // A picture sent from `src`: whether it is in the GPU ring, and its place in the other.
    let send = |src: Depth| {
        let f = halves(40, 200, 41, 201);
        set.number(&f);
        let number = set.number_of(&f).expect("numbered");
        let (from, _) = crate::gpu::slot_layout(&sizes, src);
        let there = set.put_gpu(number, &hand, (&buffer, src), &from, Sixteen);
        let super::InRing::At(seq) = set.picture(&f) else {
            panic!("not in the ring");
        };
        (there, seq)
    };
    let ring = || set.rings.lock_ok().pic.clone().expect("a picture ring");
    let (there, seq) = send(Eight);
    if set.rings.lock_ok().gpu_failed {
        idn_common::testing::skip("gpu-feature", "this GPU can't share memory");
        return;
    }
    let old = ring();
    let on_gpu = |ring: &crate::machine::Ring, seq| {
        crate::machine::get_picture(ring, seq, false).map(|p| p.gpu.is_some())
    };
    assert!(there && on_gpu(&old, seq) == Some(true));
    assert_eq!(on_gpu(&old, send(Eight).1), Some(true), "the same rings");
    // A 16-bit one of the same size: another GPU ring.
    let (there, seq) = send(Sixteen);
    assert!(there && on_gpu(&ring(), seq) == Some(true));
    assert_eq!(on_gpu(&old, seq), None, "not by the old one");
    // Another GPU, or none.
    let old = ring();
    let before = set.offer().map(|o| o.0);
    set.rings.lock_ok().gpu_failed = true;
    let turn = set.rings.lock_ok().gpu_turn;
    set.let_go_gpu().done();
    {
        let m = set.rings.lock_ok();
        assert!(m.gpu.is_none() && m.pic.is_none() && !m.gpu_failed);
    }
    assert_ne!(set.offer().map(|o| o.0), before, "offered again");
    set.gpu_fails(turn);
    assert!(!set.rings.lock_ok().gpu_failed, "that was the one before");
    let (there, seq) = send(Eight);
    assert!(there && on_gpu(&ring(), seq) == Some(true));
    assert_eq!(on_gpu(&old, seq), None);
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
        assert_eq!(got.planes, **f.planes, "the 8-bit planes as they are");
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

/// 10-bit video is for a receiver that says it decodes it (`x_idn_codec_bits`); one that
/// says nothing, or no number of bits there is, gets 8.
#[test]
fn a_receiver_says_whether_it_decodes_10_bits() {
    use crate::picture::Depth;
    let depth = |word: &str| {
        let xml = format!(r#"<ndi_enabled_streams video="true" x_idn_codec="hevc"{word}/>"#);
        super::parse_wants(&crate::control::parse_element(&xml).unwrap(), false).codec_depth
    };
    for word in ["10", "12", "16"] {
        let said = format!(r#" x_idn_codec_bits="{word}""#);
        assert_eq!(depth(&said), Depth::Sixteen, "{word}");
    }
    for word in ["", "8", "0", "-10", "17", "1000", "ten", "true"] {
        let said = format!(r#" x_idn_codec_bits="{word}""#);
        assert_eq!(depth(&said), Depth::Eight, "{word}");
    }
    assert_eq!(depth(""), Depth::Eight, "not said");
}

/// An encoder is given 16 bits only when the source has them, the receiver decodes 10-bit
/// video and the encoder makes it, and never for H.264; what it makes then doesn't stand in
/// for 8 bits, though 8 bits do for it.
#[test]
fn a_shared_encoder_is_deep_only_where_both_ends_can() {
    use super::EncKey;
    use crate::codec::{Codec, EncoderConfig, EncoderFactory, VideoEncoder};
    use crate::picture::Depth;
    /// Encodes all three codecs, in 10 bits if so.
    struct Encoders(bool);
    impl EncoderFactory for Encoders {
        fn codecs(&self) -> Vec<Codec> {
            vec![Codec::H264, Codec::Hevc, Codec::Av1]
        }
        fn open(&self, _: &EncoderConfig) -> std::io::Result<Box<dyn VideoEncoder>> {
            Err(std::io::Error::other("not in this test"))
        }
        fn encodes_ten_bits(&self, _: Codec) -> bool {
            self.0
        }
    }
    let depth = |takes: Depth, codec, deep, makes| {
        let wn = Wants {
            codec_depth: takes,
            ..Default::default()
        };
        EncKey::depth_for(&wn, codec, deep, &Encoders(makes))
    };
    let (eight, sixteen) = (Depth::Eight, Depth::Sixteen);
    assert_eq!(depth(sixteen, Codec::Hevc, true, true), sixteen);
    assert_eq!(depth(sixteen, Codec::Av1, true, true), sixteen);
    assert_eq!(depth(sixteen, Codec::H264, true, true), eight);
    assert_eq!(depth(eight, Codec::Hevc, true, true), eight, "receiver");
    assert_eq!(depth(sixteen, Codec::Hevc, false, true), eight, "source");
    assert_eq!(depth(sixteen, Codec::Hevc, true, false), eight, "encoder");
    // An encoder that says nothing of 10 bits makes none.
    assert!(!HevcOnly.encodes_ten_bits(Codec::Hevc));

    let key = |depth| EncKey {
        codec: Codec::Hevc,
        size: None,
        low: false,
        every: None,
        only: false,
        depth,
    };
    assert_ne!(key(eight), key(sixteen));
    assert!(key(eight).stands_in(&key(eight)));
    assert!(key(eight).stands_in(&key(sixteen)));
    assert!(key(sixteen).stands_in(&key(sixteen)));
    assert!(!key(sixteen).stands_in(&key(eight)));
}

/// An IDN receiver answers every UDP probe (§6.3.1): one whose port answers neither is
/// behind a path UDP doesn't cross, and its media goes on the control connection instead
/// (UDP was used anyway: no media at all). An NDI receiver's silence proves nothing.
#[test]
fn udp_unanswered_by_an_idn_receiver_is_not_used() {
    use crate::transport::udp::{Form, is_probe, probe_reply};
    use std::net::UdpSocket;
    use std::sync::atomic::{AtomicBool, Ordering};
    let ip: std::net::IpAddr = "127.0.0.1".parse().unwrap();
    let form = Form::Ndi;
    let silent = UdpSocket::bind("127.0.0.1:0").unwrap();
    let port = silent.local_addr().unwrap().port();
    assert!(super::open_udp(ip, (port, 7), (port, 8), true, form).is_err());
    assert!(super::open_udp(ip, (port, 7), (port, 8), false, form).is_ok());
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
    assert!(super::open_udp(ip, (port, 7), (port, 8), true, form).is_ok());
    stop.store(true, Ordering::Relaxed);
    replier.join().unwrap();
}

/// A shared encoder's place, with no encoder behind it.
pub(super) fn h264_slot() -> super::EncSlot {
    super::EncSlot {
        key: super::EncKey {
            codec: crate::codec::Codec::H264,
            size: None,
            low: false,
            every: None,
            only: false,
            depth: Default::default(),
        },
        input: Arc::default(),
        subscribers: Default::default(),
        keyframe: Default::default(),
        passing: Default::default(),
        #[cfg(feature = "gpu")]
        gpu: Default::default(),
    }
}

/// A receiver far behind on a shared encoder's HX, its queue cut with no keyframe left in
/// it, asks the encoder for one: nothing asked, and its picture waited
/// for the encoder's own interval, or a file's next keyframe.
#[test]
fn an_hx_cut_asks_the_shared_encoder_for_a_keyframe() {
    use super::CodecHub;
    use std::sync::atomic::Ordering;
    let slot = h264_slot();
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
            planes: Arc::new(planes).into(),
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
        let m = super::picture_messages(f, &wants, 92, &cache, Some(&mut regions));
        assert_eq!(m.len(), 1);
        regions.commit(sent);
        let (fr, _) = crate::frame::Frame::decode(&m[0], &Default::default())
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

/// The settings of a sender for a test, sending `codec` if given.
pub(super) fn config(name: &str, codec: Option<crate::codec::CodecOutput>) -> super::SenderConfig {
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
        networks: Default::default(),
    }
}

/// A sender for the tests below, sending `codec` if given.
fn sender_with(name: &str, codec: Option<crate::codec::CodecOutput>) -> super::Sender {
    super::Sender::start(0, config(name, codec)).unwrap()
}

/// Whether a tap on the GPU wants pictures is asked with none of the output's locks held: what
/// answers is the application's own, and may ask the output something itself.
#[cfg(feature = "gpu")]
#[test]
fn a_gpu_tap_is_asked_with_no_lock_held() {
    use std::sync::Mutex;
    let sender = Arc::new(sender_with("HOST (ASKED)", None));
    let (weak, free) = (Arc::downgrade(&sender), Arc::new(Mutex::new(Vec::new())));
    let seen = free.clone();
    let tap = || -> super::FrameTap { Arc::new(|_: &Arc<MediaFrame>| {}) };
    let id = sender.tap_gpu_while(
        Arc::new(move || {
            let s = weak.upgrade().expect("there");
            let free = [
                s.taps.try_lock().is_ok(),
                s.tap_wanted.try_lock().is_ok(),
                s.gpu_taps.try_lock().is_ok(),
            ];
            seen.lock_ok().push(free);
            false
        }),
        tap(),
    );
    assert!(!sender.gpu_taps_wanting());
    assert_eq!(*free.lock_ok(), [[true; 3]]);
    // One that doesn't say always wants them; a tap that isn't on the GPU isn't asked about.
    sender.tap(tap());
    assert!(!sender.gpu_taps_wanting());
    let always = sender.tap_gpu(tap());
    assert!(sender.gpu_taps_wanting());
    sender.untap(always);
    sender.untap(id);
    assert!(!sender.gpu_taps_wanting());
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
        depth: Default::default(),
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
                depth: Default::default(),
            },
            input: Arc::default(),
            subscribers: std::sync::Mutex::new(vec![Arc::default()]),
            keyframe: AtomicBool::new(false),
            passing: AtomicBool::new(false),
            #[cfg(feature = "gpu")]
            gpu: Default::default(),
        }));
    }
    assert_eq!(
        hub.running(None, false, None, |_| Default::default()),
        [(Codec::Hevc, 1)]
    );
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

/// A receiver that takes the output over two networks has a session on each, with the same
/// word (`x_idn_road`): one receiver in every count, still one when either session goes.
/// Receivers that said none, or another, are others.
#[test]
fn a_receiver_on_two_networks_counts_once() {
    use super::{ClientShared, ClientSlot};
    use std::sync::Mutex;
    use std::sync::atomic::Ordering;
    let sender = sender_with("HOST (ROADS)", None);
    // (Counted while its connection is up: a socket stands for it.)
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let at = listener.local_addr().unwrap();
    let join = |name: &str, road: &str| {
        let shared = Arc::new(ClientShared {
            totals: sender.totals.clone(),
            ..Default::default()
        });
        let sock = std::net::TcpStream::connect(at).unwrap();
        *shared.name.lock_ok() = name.into();
        *shared.road.lock_ok() = road.into();
        *shared.writer.lock_ok() = Some(Arc::new(Mutex::new(sock)));
        shared.active.store(true, Ordering::Relaxed);
        sender.clients.lock_ok().push(ClientSlot {
            tx: Arc::new(FrameQueue::default()),
            shared: shared.clone(),
        });
        shared
    };
    let first = join("DESK (A)", "00aa");
    let _second = join("DESK (A)", "00aa");
    join("WALL (B)", "00bb");
    join("OTHER (C)", "");
    join("OTHER (D)", "");
    assert_eq!(sender.receivers(), 4);
    assert_eq!(sender.status().receivers, 4);
    let names: Vec<String> = sender.listeners().into_iter().map(|l| l.0).collect();
    assert_eq!(names, ["DESK (A)", "WALL (B)", "OTHER (C)", "OTHER (D)"]);
    *first.writer.lock_ok() = None;
    assert_eq!(sender.receivers(), 4, "on the other network");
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
            planes: Arc::new(vec![p(w), p(w / 2), p(w / 2)]).into(),
            frame_rate,
            timecode: 5_000_000,
            timestamp: 17_634_500_000_000_000,
            metadata: Some("<m/>".into()),
            interlaced: true,
            ..Default::default()
        });
        let fields: Vec<_> = super::picture_messages(&f, &wants, 92, &EncodeCache::default(), None)
            .iter()
            .map(|m| {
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

/// A smaller size for receivers on this machine (§E.26): scaled and put in its own rings
/// once however many ask, not in the full picture's, and nothing is encoded. An older
/// picture is not put in after a newer one.
#[test]
fn a_smaller_picture_is_put_in_its_own_rings_once() {
    let cache = EncodeCache::default();
    let _full = super::RingUse::new(&cache.machine, false);
    let key = super::SmallKey {
        size: (32, 16),
        every: 1,
    };
    let set = cache.small.get(key);
    let _user = super::RingUse::new(set.clone(), false);
    let pictures = [halves(40, 200, 41, 201), halves(60, 180, 61, 181)];
    pictures.iter().for_each(|f| cache.machine.number(f));
    let [older, f] = &pictures;
    let at = cache.small_picture(&set, f, key);
    let super::InRing::At(seq) = at else {
        panic!("{at:?}");
    };
    assert_eq!(cache.small_picture(&set, f, key), at, "the one there");
    assert_eq!(
        cache.small_picture(&set, older, key),
        super::InRing::Stale,
        "never back in time"
    );
    let ring = set.rings.lock_ok().pic.clone().unwrap();
    let got = crate::machine::get_picture(&ring, seq, false).unwrap();
    assert_eq!((got.width, got.height), (32, 16));
    assert_eq!(got.planes, *cache.scaled.planes_for(f, 32, 16));
    assert!(cache.machine.rings.lock_ok().pic.is_none());
    assert_eq!(cache.shq.encodes(), 0);
}

/// Receivers of one size share its rings, which go with the last of them; no two sets of
/// rings have the same generation (a receiver answers an offer with that alone).
#[test]
fn rings_of_a_smaller_size_are_shared_and_told_apart() {
    let cache = EncodeCache::default();
    let key = |w, every| super::SmallKey {
        size: (w, 16),
        every,
    };
    let a = cache.small.get(key(32, 1));
    assert!(Arc::ptr_eq(&a, &cache.small.get(key(32, 1))));
    let others = [cache.small.get(key(48, 1)), cache.small.get(key(32, 2))];
    assert!(others.iter().all(|o| !Arc::ptr_eq(&a, o)));
    let users = [&a, &others[0], &others[1]].map(|s| super::RingUse::new(s.clone(), false));
    let _full = super::RingUse::new(&cache.machine, false);
    let sets = [&*a, &*others[0], &*others[1], &cache.machine];
    let mut generations: Vec<u64> = sets
        .iter()
        .map(|s| s.offer().expect("shared memory").0)
        .collect();
    generations.sort_unstable();
    generations.dedup();
    assert_eq!(generations.len(), 4);
    let gone = Arc::downgrade(&a);
    drop((users, a));
    assert!(gone.upgrade().is_none());
}

/// One picture in N for the rings of receivers that asked for that (§E.16.2): counted by
/// the pictures, whatever the numbers in between, the same for each
/// receiver's thread.
#[test]
fn one_picture_in_n_goes_in_a_smaller_sizes_rings() {
    let mut m = super::Making::default();
    let kept: Vec<bool> = [3, 5, 6, 9, 20, 21, 22]
        .into_iter()
        .map(|n| {
            let first = m.look(n, 3);
            assert_eq!(m.look(n, 3), first, "asked again");
            first
        })
        .collect();
    assert_eq!(kept, [true, false, false, true, false, false, true]);
    assert!(!m.look(20, 3), "older than the newest");
    let mut all = super::Making::default();
    assert!((1..10).all(|n| all.look(n, 1)));
}

/// Receivers whose quality follows them (`adapt/1`) meet at a few qualities, so they share
/// encodes: never above what one may have, never below the floor, each a whole number of
/// steps from the output's own.
#[test]
fn followed_qualities_are_a_few_in_common() {
    use super::quality::{quality_step_from, shared_quality};
    let all: std::collections::BTreeSet<u8> =
        (50..=92).map(|q| shared_quality(q, 92, 50, 4)).collect();
    assert_eq!(all.len(), 12, "{all:?}");
    for q in 50..=92 {
        let s = shared_quality(q, 92, 50, 4);
        assert!(s <= q && s >= 50 && q - s < 4, "{q}: {s}");
        assert_eq!(shared_quality(q, 92, 50, 1), q, "a step of 1: as it is");
    }
    assert_eq!(
        shared_quality(88, 92, 50, 4),
        88,
        "after a second of trouble"
    );
    assert_eq!(shared_quality(40, 40, 40, 4), 40);
    assert_eq!(shared_quality(3, 4, 0, 20), 0);
    assert_eq!(quality_step_from(None), 4);
    assert_eq!(quality_step_from(Some("0")), 1);
    assert_eq!(quality_step_from(Some(" 8 ")), 8);
    assert_eq!(quality_step_from(Some("x")), 4);
}
