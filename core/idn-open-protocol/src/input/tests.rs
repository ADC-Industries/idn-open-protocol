//! Tests of inputs: configuration, the event queue, fields, limits and the inbox.

use super::*;

#[test]
fn lossless_by_default_but_not_for_previews() {
    let c = InputConfig::new("HOST (Desk)");
    assert!(c.lossless_audio && c.wants_lossless());
    let tile = InputConfig {
        low_bandwidth: true,
        ..InputConfig::new("HOST (Desk)")
    };
    assert!(!tile.wants_lossless());
    let thumb = InputConfig {
        picture_every: Some(60),
        ..InputConfig::new("HOST (Desk)")
    };
    assert!(!thumb.wants_lossless());
    let off = InputConfig {
        lossless_audio: false,
        ..InputConfig::new("HOST (Desk)")
    };
    assert!(!off.wants_lossless());
}

fn hx(keyframe: bool, pts: i64) -> InputEvent {
    InputEvent::Compressed(CompressedVideo {
        header: VideoHeader {
            fourcc: *b"H264",
            width: 16,
            height: 16,
            frame_rate_n: 30,
            frame_rate_d: 1,
            aspect_ratio: 1.0,
            field_id: 0,
            stream: 1,
            timecode: pts,
            timestamp: 0,
            metadata: None,
        },
        codec: Codec::H264,
        keyframe,
        data: Vec::new(),
        extra: Vec::new(),
        pts,
        dts: pts,
        received: Instant::now(),
        present_at: None,
        present_site_us: None,
    })
}

#[test]
fn dropping_an_hx_frame_never_leaves_a_broken_sequence() {
    let q = Queue {
        q: Mutex::default(),
        ready: Condvar::new(),
        cap: 3,
        keep: false,
        stats: Default::default(),
        hx_broken: AtomicBool::new(false),
        mc_rejected: Arc::default(),
        spare_rgba: Mutex::default(),
        identify: Mutex::default(),
    };
    // Keyframe 0, then P-frames 1 and 2: the queue is full.
    for (k, n) in [(true, 0), (false, 1), (false, 2)] {
        q.push(hx(k, n));
    }
    // P-frame 3 overflows it: keyframe 0 goes, so 1 and 2 (and 3) can't be decoded.
    q.push(hx(false, 3));
    let media = q.q.lock_ok().iter().filter(|e| e.is_media()).count();
    assert_eq!(media, 0, "no orphaned P-frames are delivered");
    assert!(
        q.hx_broken.load(Ordering::Relaxed),
        "the worker waits for a keyframe"
    );
    assert_eq!(q.stats.lock_ok().dropped, 4);
    // The next keyframe is delivered.
    q.push(hx(true, 4));
    assert!(matches!(q.q.lock_ok().back(), Some(InputEvent::Compressed(c)) if c.keyframe));
}

#[test]
fn dropping_an_hx_frame_keeps_frames_from_a_queued_keyframe() {
    let q = Queue {
        q: Mutex::default(),
        ready: Condvar::new(),
        cap: 4,
        keep: false,
        stats: Default::default(),
        hx_broken: AtomicBool::new(false),
        mc_rejected: Arc::default(),
        spare_rgba: Mutex::default(),
        identify: Mutex::default(),
    };
    for (k, n) in [(true, 0), (false, 1), (true, 2), (false, 3)] {
        q.push(hx(k, n));
    }
    // Keyframe 0 goes, and P-frame 1 with it; keyframe 2 and what follows it stay whole.
    q.push(hx(false, 4));
    let kept: Vec<(bool, i64)> =
        q.q.lock_ok()
            .iter()
            .filter_map(|e| match e {
                InputEvent::Compressed(c) => Some((c.keyframe, c.pts)),
                _ => None,
            })
            .collect();
    assert_eq!(kept, [(true, 2), (false, 3), (false, 4)]);
    assert!(!q.hx_broken.load(Ordering::Relaxed), "nothing to wait for");
    assert_eq!(q.stats.lock_ok().dropped, 2);
}

/// For a file (`keep_media`): no sound and no compressed frame is dropped however far the
/// application is behind; only decoded pictures, past the cap of them (lab: a file
/// writer on one CPU lost 18–165 blocks of sound in 10 minutes).
#[test]
fn a_queue_kept_for_a_file_drops_no_sound() {
    let block = |n: i64| {
        InputEvent::Audio(AudioIn::new(
            AudioHeader {
                fourcc: crate::media::FOURCC_IDF3,
                samples: 48,
                channels: 1,
                sample_rate: 48_000,
                timecode: n * 10_000,
                timestamp: 0,
                metadata: None,
            },
            vec![vec![0.0; 48]],
            "test",
            Instant::now(),
        ))
    };
    let picture = |n: i64| {
        InputEvent::Video(VideoIn {
            color: Default::default(),
            header: VideoHeader {
                fourcc: *b"SHQ2",
                width: 16,
                height: 16,
                frame_rate_n: 30,
                frame_rate_d: 1,
                aspect_ratio: 1.0,
                field_id: 0,
                stream: 1,
                timecode: n,
                timestamp: 0,
                metadata: None,
            },
            picture: Picture {
                fourcc: crate::shq::Fourcc::Shq2,
                width: 16,
                height: 16,
                format: crate::shq::Format::New,
                quality: 90,
                short_dc: false,
                high_precision: false,
                planes: Vec::new(),
                precise: None,
                coefficients: None,
            },
            rgba: None,
            rgb: ColorConfig::default(),
            via: "test",
            received: Instant::now(),
            decode_cpu: Duration::ZERO,
            decoder: "",
            #[cfg(feature = "gpu")]
            gpu: None,
            present_at: None,
            present_site_us: None,
        })
    };
    let make = |keep| Queue {
        q: Mutex::default(),
        ready: Condvar::new(),
        cap: 2,
        keep,
        stats: Default::default(),
        hx_broken: AtomicBool::new(false),
        mc_rejected: Arc::default(),
        spare_rgba: Mutex::default(),
        identify: Mutex::default(),
    };
    let fill = |q: &Queue| {
        for n in 0..10 {
            q.push(block(n));
            q.push(picture(n));
        }
        q.push(hx(true, 0));
        q.push(hx(false, 1));
        q.push(hx(false, 2));
    };
    let kept = make(true);
    fill(&kept);
    let (mut sound, mut pictures, mut frames) = (Vec::new(), Vec::new(), 0);
    for e in kept.q.lock_ok().iter() {
        match e {
            InputEvent::Audio(a) => sound.push(a.header.timecode / 10_000),
            InputEvent::Video(v) => pictures.push(v.header.timecode),
            InputEvent::Compressed(_) => frames += 1,
            _ => {}
        }
    }
    assert_eq!(sound, (0..10).collect::<Vec<i64>>(), "every block of sound, in order");
    assert_eq!(pictures, [8, 9], "the newest pictures, up to the cap");
    assert_eq!(frames, 3);
    let st = kept.stats.lock_ok();
    assert_eq!((st.dropped, st.video_dropped), (8, 8));
    assert!(!kept.hx_broken.load(Ordering::Relaxed));
    drop(st);
    // Live (the default): the oldest media of any kind goes, sound too.
    let live = make(false);
    fill(&live);
    let media = live.q.lock_ok().iter().filter(|e| e.is_media()).count();
    assert!(media <= 2, "{media}");
    let st = live.stats.lock_ok();
    assert!(st.dropped > st.video_dropped, "sound dropped live");
}

#[test]
fn fields_weave_only_when_they_match() {
    let field = |w: usize, h: usize, v: u8| Picture {
        fourcc: crate::shq::Fourcc::Shq2,
        width: w,
        height: h,
        format: crate::shq::Format::New,
        quality: 90,
        short_dc: false,
        high_precision: false,
        planes: vec![
            Plane {
                width: w,
                height: h,
                data: vec![v; w * h],
            },
            Plane {
                width: w.div_ceil(2),
                height: h,
                data: vec![v; w.div_ceil(2) * h],
            },
            Plane {
                width: w.div_ceil(2),
                height: h,
                data: vec![v; w.div_ceil(2) * h],
            },
        ],
        precise: None,
        coefficients: None,
    };
    let f = weave_fields(&field(4, 3, 1), &field(4, 2, 2)).expect("odd height: 3 + 2");
    assert_eq!((f.width, f.height), (4, 5));
    let rows: Vec<u8> = f.planes[0].data.chunks(4).map(|r| r[0]).collect();
    assert_eq!(rows, [1, 2, 1, 2, 1]);
    assert!(
        weave_fields(&field(4, 2, 1), &field(6, 2, 2)).is_none(),
        "widths differ"
    );
    assert!(
        weave_fields(&field(4, 2, 1), &field(4, 4, 2)).is_none(),
        "heights differ"
    );
    let mut bad = field(4, 2, 2);
    bad.planes[1].data.pop();
    assert!(
        weave_fields(&field(4, 2, 1), &bad).is_none(),
        "plane data short"
    );
}

#[test]
fn inputs_refuse_pictures_beyond_4k_by_default() {
    let limits = InputConfig::new("X").max_picture;
    let try_size = |width, height| {
        let p = shq::VideoParams {
            fourcc: *b"SHQ2",
            width,
            height,
            field_id: 0,
        };
        // A tiny payload: only the size check matters here.
        shq::decode(&p, &[150, 0, 0, 0], &limits)
    };
    for (w, h) in [
        (8192, 4320),
        (7680, 4320),
        (4097, 2160),
        (4096, 2161),
        (16, 8192),
    ] {
        assert!(
            matches!(try_size(w, h), Err(shq::DecodeError::TooLarge)),
            "{w}x{h}"
        );
    }
    for (w, h) in [(1920, 1080), (3840, 2160), (4096, 2160), (2160, 3840)] {
        assert!(
            !matches!(try_size(w, h), Err(shq::DecodeError::TooLarge)),
            "{w}x{h}"
        );
    }
}

fn queue() -> Arc<Queue> {
    Arc::new(Queue {
        q: Mutex::new(VecDeque::new()),
        ready: Condvar::new(),
        cap: 8,
        keep: false,
        stats: Default::default(),
        hx_broken: AtomicBool::new(false),
        mc_rejected: Arc::default(),
        spare_rgba: Mutex::default(),
        identify: Mutex::default(),
    })
}

#[test]
fn unread_text_events_are_bounded_and_states_kept() {
    let q = queue();
    q.push(InputEvent::State(ConnectionState::Connecting));
    for i in 0..1000 {
        q.push(InputEvent::Log(format!("line {i}")));
    }
    let big = "x".repeat(1 << 20);
    for _ in 0..10 {
        q.push(InputEvent::Metadata {
            kind: 3,
            xml: big.clone(),
        });
    }
    let ev = q.q.lock_ok();
    let texts: Vec<_> = ev.iter().filter_map(InputEvent::text_len).collect();
    assert!(texts.len() <= OTHER_KEPT);
    assert!(texts.iter().sum::<usize>() <= OTHER_BYTES_KEPT);
    assert!(matches!(ev[0], InputEvent::State(_)), "state events stay");
    assert!(
        matches!(ev.back(), Some(InputEvent::Metadata { .. })),
        "the newest stay"
    );
    assert_eq!(q.stats.lock_ok().events_dropped, 1010 - texts.len());
}

#[test]
fn sealed_multicast_messages_count_against_the_inbox_caps() {
    let q = queue();
    let (tx, rx) = mpsc::channel();
    let inbox = Inbox {
        tx,
        video_waiting: Arc::default(),
        audio_waiting: Arc::default(),
        video_lost: Arc::default(),
        queue: q.clone(),
    };
    let sealed = |stream: u8| Frame {
        kind: crate::mcast::MESSAGE_KIND,
        scrambled: false,
        version: 0,
        ext: Vec::new(),
        payload: vec![stream, 0, 0],
    };
    for i in 0..MAX_VIDEO_WAITING + 10 {
        inbox
            .send(Incoming::Media(
                MediaKind::Video,
                "multicast",
                Ok(sealed((i % 2) as u8)),
                0,
            ))
            .unwrap();
    }
    assert_eq!(
        inbox.video_waiting.load(Ordering::Relaxed),
        MAX_VIDEO_WAITING
    );
    for _ in 0..MAX_AUDIO_WAITING + 5 {
        inbox
            .send(Incoming::Media(
                MediaKind::Audio,
                "repair",
                Ok(sealed(2)),
                0,
            ))
            .unwrap();
    }
    assert_eq!(
        inbox.audio_waiting.load(Ordering::Relaxed),
        MAX_AUDIO_WAITING
    );
    assert_eq!(rx.try_iter().count(), MAX_VIDEO_WAITING + MAX_AUDIO_WAITING);
    assert_eq!(q.stats.lock_ok().late, 15);
}

#[test]
fn the_worker_inbox_holds_a_bounded_number_of_pictures() {
    let q = queue();
    let (tx, rx) = mpsc::channel();
    let inbox = Inbox {
        tx,
        video_waiting: Arc::default(),
        audio_waiting: Arc::default(),
        video_lost: Arc::default(),
        queue: q.clone(),
    };
    let picture = || Frame {
        kind: kind::VIDEO,
        scrambled: false,
        version: 0,
        ext: Vec::new(),
        payload: Vec::new(),
    };
    for _ in 0..MAX_VIDEO_WAITING + 10 {
        inbox
            .send(Incoming::Media(MediaKind::Video, "udp", Ok(picture()), 0))
            .unwrap();
    }
    inbox
        .send(Incoming::Media(
            MediaKind::Audio,
            "udp",
            Ok(Frame {
                kind: kind::AUDIO,
                ..picture()
            }),
            0,
        ))
        .unwrap();
    assert_eq!(
        rx.try_iter().count(),
        MAX_VIDEO_WAITING + 1,
        "audio still gets in"
    );
    assert_eq!(q.stats.lock_ok().late, 10);
}

/// A worker taking `transports`, driven directly by the tests below.
fn worker_with(transports: Vec<Transport>) -> Worker {
    let cfg = InputConfig {
        transports,
        ..InputConfig::new("HOST (Test)")
    };
    Worker::new(cfg, queue(), Arc::new(AtomicBool::new(false))).unwrap()
}

fn worker() -> Worker {
    worker_with(Vec::new())
}

/// Both ends of a TCP connection on this machine.
fn tcp_pair() -> (TcpStream, TcpStream) {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let ours = TcpStream::connect(l.local_addr().unwrap()).unwrap();
    let (theirs, _) = l.accept().unwrap();
    (ours, theirs)
}

fn errors(w: &Worker) -> Vec<String> {
    w.queue
        .q
        .lock_ok()
        .iter()
        .filter_map(|e| match e {
            InputEvent::Error(m) => Some(m.clone()),
            _ => None,
        })
        .collect()
}

/// A link probe that completes while a route is followed leaves the routing source's
/// connection alone (bug run 2026-12): moved to the link, it was closed a second later and
/// later routes were never heard.
#[test]
fn a_link_probe_never_moves_the_routing_sources_session() {
    let mut w = worker();
    let server =
        crate::link::LinkServer::bind(0, crate::link::LinkConfig::ephemeral(), None, |_| {})
            .unwrap();
    let router = SocketAddr::from(([127, 0, 0, 1], server.port()));
    let sink: Sink = Arc::new(|_, _, _| {});
    let link = crate::link::connect(
        router,
        &crate::link::LinkConfig::ephemeral(),
        None,
        Limits::default(),
        sink,
        Duration::from_secs(3),
    )
    .unwrap();
    // The router's connection is the active one, and routes this input now (§1.8).
    let (c, _peer) = tcp_pair();
    w.conns.insert(1, c);
    w.active = 1;
    w.routing = Some(1);
    w.last_addr = Some(router);
    w.on_upgrade(router, Ok(link));
    assert_eq!(w.active, 1);
    assert!(w.retiring.is_none(), "the routing connection is not retired");
    assert!(w.link.is_none());
    // A routed target's session may still move (here its attempt timed out, and counts).
    let target = SocketAddr::from(([127, 0, 0, 1], 9));
    let (t, _peer2) = tcp_pair();
    w.conns.insert(2, t);
    w.active = 2;
    w.last_addr = Some(target);
    let timed_out = io::Error::new(io::ErrorKind::TimedOut, "no answer");
    w.on_upgrade(target, Err(timed_out));
    assert!(w.link_suspect.contains_key(&target));
}

/// The control connection gives up on data left unacknowledged (bug run 2026-12): the
/// input's own reports kept keepalive from probing a source that vanished.
#[cfg(target_os = "linux")]
#[test]
fn the_control_connection_gives_up_on_unacknowledged_data() {
    let mut w = worker();
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let sock = TcpStream::connect(addr).unwrap();
    let (_peer, _) = l.accept().unwrap();
    w.start_session(addr, sock, None).unwrap();
    let s = socket2::SockRef::from(&w.conns[&w.active]);
    assert_eq!(s.tcp_user_timeout().unwrap(), Some(CONTROL_USER_TIMEOUT));
}

/// An announcement of groups that can't be joined on the interface the tests set.
const UNJOINABLE: &str = concat!(
    r#"<ndi_multicast_v2><stream type="vmchq" address="239.255.0.1:0" id="1"/>"#,
    r#"<stream type="vmclq" address="239.255.0.2:0" id="2"/>"#,
    r#"<stream type="amc" address="239.255.0.3:0" id="3"/></ndi_multicast_v2>"#
);

/// A worker taking multicast on an interface this machine doesn't have, in a session.
fn unjoinable_worker() -> (Worker, TcpStream) {
    let mut w = worker_with(vec![Transport::Multicast]);
    w.cfg.interface = Some(Ipv4Addr::new(192, 0, 2, 1)); // TEST-NET-1
    let (c, peer) = tcp_pair();
    w.conns.insert(1, c);
    w.active = 1;
    (w, peer)
}

/// The `ndi_enabled_streams` a new session of `w` asks for.
fn enabled_streams(w: &mut Worker) -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let sock = TcpStream::connect(addr).unwrap();
    let (peer, _) = l.accept().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    w.start_session(addr, sock, None).unwrap();
    let mut r = io::BufReader::new(peer);
    std::iter::from_fn(|| read_frame(&mut r, &Limits::default()).ok().flatten())
        .map(|f| String::from_utf8_lossy(&f.payload).into_owned())
        .find(|x| x.starts_with("<ndi_enabled_streams"))
        .expect("the stream request")
}

/// A multicast join that fails ends the session with an error, and the next sessions ask
/// for unicast (bug run 2026-12): the sender sent to the groups only, and the input stayed
/// connected with nothing.
#[test]
fn a_failed_multicast_join_ends_the_session_and_the_next_asks_for_unicast() {
    let (mut w, _peer) = unjoinable_worker();
    let first = enabled_streams(&mut w);
    assert!(first.contains("video_multicast_v2"), "{first}");
    w.join_multicast(UNJOINABLE);
    assert!(w.pending_lost.is_some(), "the session is lost");
    assert!(w.conns.is_empty(), "and ended, so the reconnect starts");
    let errors = errors(&w);
    assert!(
        errors.iter().any(|e| e.contains("multicast join failed")),
        "{errors:?}"
    );
    let next = enabled_streams(&mut w);
    assert!(!next.contains("multicast"), "{next}");
}

/// A rejoin for another quality that fails keeps the groups joined (bug run 2026-12).
#[test]
fn a_failed_rejoin_for_another_quality_keeps_the_groups_joined() {
    let (mut w, _peer) = unjoinable_worker();
    // An endpoint standing for the groups joined at full quality.
    let u = trx::UdpUnicast::start(
        0,
        0,
        Limits::default(),
        trx::Allowed::default(),
        w.sink.clone(),
    )
    .unwrap();
    w.multicast = Some(u.endpoint);
    w.mc_announcement = Some(UNJOINABLE.to_owned());
    w.quality = "low";
    w.join_multicast(UNJOINABLE);
    assert!(w.multicast.is_some(), "the groups joined stay");
    assert!(w.pending_lost.is_none());
    assert_eq!(w.conns.len(), 1);
}

/// With a decoder that reorders pictures (B-frames), each picture finds its own header
/// (bug run 2026-12): the later access units' headers were thrown away, and with them one
/// picture in three.
#[test]
fn reordered_pictures_find_their_own_headers() {
    let mut w = worker();
    let header = |pts: i64| VideoHeader {
        fourcc: *b"H264",
        width: 2,
        height: 2,
        frame_rate_n: 30,
        frame_rate_d: 1,
        aspect_ratio: 1.0,
        field_id: 0,
        stream: 1,
        timecode: pts,
        timestamp: pts,
        metadata: None,
    };
    // Decoded as I0 P3 B1 B2 P6 ...
    for pts in [0, 3, 1, 2, 6] {
        w.codec_meta.push_back((pts, header(pts), "quic", Instant::now()));
    }
    let plane = |n: usize| Plane {
        width: n,
        height: n,
        data: vec![128; n * n],
    };
    // ... shown as I0 B1 B2 P3.
    for pts in [0, 1, 2, 3] {
        let p = crate::codec::Decoded {
            width: 2,
            height: 2,
            planes: vec![plane(2), plane(1), plane(1)],
            full_range: None,
            matrix: None,
            pts: Some(pts),
        };
        w.decoded(Codec::H264, Ok(Ok(Some(p))), None);
    }
    let shown: Vec<i64> = w
        .queue
        .q
        .lock_ok()
        .iter()
        .filter_map(|e| match e {
            InputEvent::Video(v) => Some(v.header.timecode),
            _ => None,
        })
        .collect();
    assert_eq!(shown, [0, 1, 2, 3]);
    let left: Vec<i64> = w.codec_meta.iter().map(|m| m.0).collect();
    assert_eq!(left, [6], "P6's header waits for its picture");
}

/// A secure QUIC stream with a wrong media token ends the session (bug run 2026-12): only
/// reported, the session ran on and the reconnect never started.
#[test]
fn a_wrong_secure_quic_token_ends_the_session() {
    let mut w = worker();
    let (c, _peer) = tcp_pair();
    w.conns.insert(1, c);
    w.active = 1;
    let epoch = w.media_epoch.load(Ordering::Relaxed);
    let lost = w.handle(Incoming::Media(
        MediaKind::Video,
        crate::squic::WRONG_TOKEN,
        Err(FrameError::BadText),
        epoch,
    ));
    assert!(lost.is_some());
    assert!(
        w.conns.is_empty(),
        "the reconnect waits for no open connections"
    );
    assert_eq!(w.active, 0);
}

/// Only the session's sender's QUIC connection is watched for going silent (bug run
/// 2026-12): any host's idle connection ended the session.
#[test]
fn only_the_senders_quic_connection_ends_the_session_when_idle() {
    let mut w = worker();
    let epoch = w.media_epoch.load(Ordering::Relaxed);
    *w.sender_ip.lock_ok() = Some(([10, 0, 0, 1].into(), epoch));
    let (c, _peer) = tcp_pair();
    w.conns.insert(1, c);
    w.active = 1;
    let idle = |a| Incoming::Quic(QEvent::Closed(a, "idle timeout".into()));
    let stranger = SocketAddr::from(([10, 0, 0, 2], 5000));
    assert!(w.handle(Incoming::Quic(QEvent::Connected(stranger))).is_none());
    assert_eq!(w.quic_peer, None);
    assert!(w.handle(idle(stranger)).is_none(), "a stranger's idle connection");
    assert_eq!(w.conns.len(), 1);
    let sender = SocketAddr::from(([10, 0, 0, 1], 6000));
    assert!(w.handle(Incoming::Quic(QEvent::Connected(sender))).is_none());
    assert_eq!(w.quic_peer, Some(sender));
    assert!(w.handle(idle(sender)).is_some(), "the sender's went silent");
    assert!(w.conns.is_empty());
}

/// Multicast messages held for a lost one go with their session (bug run 2026-12): they
/// were released into the next source's session as its first pictures.
#[test]
fn held_multicast_messages_go_with_their_session() {
    let mut w = worker();
    let held = |w: &Worker| w.mc_seq.iter().filter_map(|q| q.next_deadline()).count();
    let hold = |w: &mut Worker| {
        let msg = || Frame {
            kind: kind::VIDEO,
            scrambled: false,
            version: 0,
            ext: Vec::new(),
            payload: Vec::new(),
        };
        let wait = Duration::from_secs(1);
        w.mc_seq[0].push(1, msg(), wait);
        // 2 lost: 3 waits for it.
        w.mc_seq[0].push(3, msg(), wait);
        assert_eq!(held(&*w), 1);
    };
    hold(&mut w);
    w.end_session();
    assert_eq!(held(&w), 0, "dropped as the session ends");
    hold(&mut w);
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let sock = TcpStream::connect(addr).unwrap();
    let (_peer, _) = l.accept().unwrap();
    w.start_session(addr, sock, None).unwrap();
    assert_eq!(held(&w), 0, "dropped as the next session starts");
}

/// A picture of an ended session still decoding on the side isn't handed over (bug run
/// 2026-12): it set the never-back-in-time mark from the last sender's clock, and the
/// next sender's pictures were dropped for up to 2 s.
#[test]
fn a_picture_decoded_for_an_ended_session_is_not_handed_over() {
    let mut w = worker();
    let plane = |n: usize| Plane {
        width: n,
        height: 2,
        data: vec![16; n * 2],
    };
    let picture = Picture {
        fourcc: crate::shq::Fourcc::Shq2,
        width: 2,
        height: 2,
        format: crate::shq::Format::New,
        quality: 90,
        short_dc: false,
        high_precision: false,
        planes: vec![plane(2), plane(1), plane(1)],
        precise: None,
        coefficients: None,
    };
    let vh = VideoHeader {
        fourcc: *b"SHQ2",
        width: 2,
        height: 2,
        frame_rate_n: 30,
        frame_rate_d: 1,
        aspect_ratio: 1.0,
        field_id: 0,
        stream: 1,
        timecode: 0,
        timestamp: 50_000_000,
        metadata: None,
    };
    let epoch = w.media_epoch.load(Ordering::Relaxed);
    w.ahead.in_flight.push_back((
        0,
        AheadPicture {
            vh,
            color: Default::default(),
            rgb: Default::default(),
            via: "quic",
            received: Instant::now(),
            bytes: 0,
            b0: None,
            epoch,
        },
    ));
    w.ahead.done.insert(
        0,
        AheadDone {
            picture: Ok(Ok(picture)),
            rgba: None,
            secs: 0.0,
            cpu: Duration::ZERO,
        },
    );
    w.end_session();
    w.hand_over_ahead();
    assert!(w.ahead.in_flight.is_empty());
    assert_eq!(w.delivered, None);
}
