//! A session's frame loop, turn by turn, without its threads: what ends it and what doesn't.

use super::*;

/// What a session reads, on a control connection of its own, its receiver saying nothing.
struct Session {
    cfg: SenderConfig,
    client: Arc<ClientShared>,
    cache: EncodeCache,
    w: Arc<Mutex<TcpStream>>,
    _receiver: TcpStream,
    frames: FrameRx,
    side: SoundMember,
    link_conn: Option<crate::link::LinkConn>,
    multicast: Option<Arc<McOffer>>,
    creds: Option<crate::secure::Creds>,
    keyframe_requests: std::sync::atomic::AtomicUsize,
    sync_member: Arc<SyncMember>,
    trouble_fp: Option<String>,
}

/// The two ends of a connection.
fn connection() -> (TcpStream, TcpStream) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let near = TcpStream::connect(l.local_addr().unwrap()).unwrap();
    (near, l.accept().unwrap().0)
}

impl Session {
    fn new() -> Session {
        let (near, receiver) = connection();
        let client: Arc<ClientShared> = Arc::default();
        let frames = FrameRx(Arc::default());
        let sink: Sink = Box::new(|_: &[u8]| Ok(()));
        let side = SoundSide::new(
            client.clone(),
            Arc::default(),
            frames.0.clone(),
            sink,
            Whereabouts::default(),
        );
        Session {
            cfg: crate::sender::tests::config("HOST (Paths)", None),
            client,
            cache: EncodeCache::default(),
            w: Arc::new(Mutex::new(near)),
            _receiver: receiver,
            frames,
            side: Arc::new(SoundOut::default()).join(Arc::new(side)),
            link_conn: None,
            multicast: None,
            creds: None,
            keyframe_requests: Default::default(),
            sync_member: Arc::new(SyncMember(crate::sync::member_id())),
            trouble_fp: None,
        }
    }

    fn cx(&self) -> Ctx<'_> {
        Ctx {
            cfg: &self.cfg,
            client: &self.client,
            cache: &self.cache,
            w: &self.w,
            peer: SocketAddr::from(([127, 0, 0, 1], 9)),
            frames: &self.frames,
            side: &self.side,
            link_conn: &self.link_conn,
            multicast_announcement: &self.multicast,
            session_creds: &self.creds,
            keyframe_requests: &self.keyframe_requests,
            secure: false,
            this_machine: false,
            sync_member: &self.sync_member,
            trouble_fp: &self.trouble_fp,
        }
    }
}

/// What fails.
#[derive(Debug, Clone, Copy)]
enum Fault {
    /// The path's connection, as QUIC's driver finds it closed.
    Connection,
    /// The sound's half of the path.
    Sound,
    /// A picture's write, on multi-TCP.
    Picture,
    /// The control connection, as the sound's writer there finds it.
    Control,
}

/// A receiver that offered QUIC.
fn on_quic() -> Wants {
    Wants {
        quic: Some((1, 1, 2)),
        ..Default::default()
    }
}

/// QUIC's half for the pictures, without a driver; it has failed once `failed` says why.
fn quic_path(failed: &Arc<Mutex<Option<String>>>) -> Path {
    Path::Quic {
        tx: QuicQueue::new().0,
        failed: failed.clone(),
        stop: Arc::default(),
        broken: Arc::default(),
    }
}

/// `fl`'s path is multi-TCP from here on, and the write of picture `f` fails there.
fn lose_picture(cx: &Ctx, fl: &mut FrameLoop, f: &MediaFrame) {
    let ((a, _a), (b, _b)) = (connection(), connection());
    a.shutdown(std::net::Shutdown::Both).unwrap();
    let mut path = Path::Tcp { video: ([a, b], 0) };
    let sent = send_on_path(
        cx,
        &mut path,
        f,
        vec![vec![0; 64]],
        None,
        &mut fl.counters,
        &mut fl.hx_started,
    );
    assert!(!sent.expect("the path's fault, not the session's"));
    fl.path = Some(path);
}

/// The turn after `faults` on a path opened for [`on_quic`], the receiver wanting `wn` by then:
/// why it ended the session, if it did, and whether the media is on the control connection now.
fn turn_after(faults: &[Fault], wn: &Wants) -> (Result<(), String>, bool) {
    let s = Session::new();
    let cx = s.cx();
    let mut fl = FrameLoop::new(&s.cfg, None);
    let failed: Arc<Mutex<Option<String>>> = Arc::default();
    fl.current = Some(on_quic());
    fl.path = Some(quic_path(&failed));
    s.side
        .give(SoundWay::Test(Box::new(|_| true)), false)
        .unwrap();
    for fault in faults {
        match fault {
            Fault::Connection => *failed.lock_ok() = Some("connection".into()),
            Fault::Sound => s.side.fails(true, "sound"),
            Fault::Picture => lose_picture(&cx, &mut fl, &MediaFrame::default()),
            Fault::Control => s.side.fails(false, "control"),
        }
    }
    let mut turn = || {
        let r = fl.between(&cx, wn, &mut |_| {});
        r.map_err(|e| e.to_string())
    };
    let mut ended = turn();
    if ended.is_ok() {
        // (Nothing of the old path is left to end it later.)
        ended = turn();
    }
    (ended, matches!(fl.path, Some(Path::Inline)))
}

/// A path that fails as the receiver asks for other transports (it closed the old ports) ends
/// nothing: the session moves to the next path. It does end the session of a receiver that
/// still wants it, and the control connection's fault ends it whatever the receiver wants.
#[test]
fn a_path_the_receiver_left_may_fail() {
    // (No transport of its own: the control connection, there at once.)
    let other = Wants::default();
    for fault in [Fault::Connection, Fault::Sound, Fault::Picture] {
        assert_eq!(turn_after(&[fault], &other), (Ok(()), true), "{fault:?}");
        let (ended, moved) = turn_after(&[fault], &on_quic());
        assert!(ended.is_err() && !moved, "{fault:?}: {ended:?}");
        assert_eq!(
            turn_after(&[fault, Fault::Control], &other),
            (Err("control".into()), false),
            "{fault:?}"
        );
    }
}

/// A compressed picture, a keyframe or not.
fn compressed(key: bool) -> MediaFrame {
    MediaFrame {
        hx_video: Some((*b"H264", key, vec![1])),
        ..Default::default()
    }
}

impl Session {
    /// The receiver's video comes from a shared encoder from here on.
    fn on_an_encoder(&self) -> Arc<EncSlot> {
        let slot = Arc::new(crate::sender::tests::h264_slot());
        *self.client.slot.lock_ok() = Some(slot.clone());
        slot
    }
}

/// A compressed picture whose write fails leaves the receiver without what the next ones build
/// on: its video starts again on a keyframe, asked for at once. An uncompressed one is only
/// counted.
#[test]
fn compressed_video_starts_again_after_a_failed_write() {
    let s = Session::new();
    let cx = s.cx();
    let slot = s.on_an_encoder();
    let asked = || slot.keyframe.swap(false, Ordering::Relaxed);
    let skipped = || s.client.skipped.load(Ordering::Relaxed);
    let mut fl = FrameLoop::new(&s.cfg, None);
    fl.hx_started = true;
    lose_picture(&cx, &mut fl, &MediaFrame::default());
    assert_eq!((fl.hx_started, asked(), skipped()), (true, false, 1));
    let picture = compressed(false);
    lose_picture(&cx, &mut fl, &picture);
    assert_eq!((fl.hx_started, asked(), skipped()), (false, true, 2));
    // Not started yet: it waits for its keyframe already.
    lose_picture(&cx, &mut fl, &picture);
    assert_eq!((fl.hx_started, asked(), skipped()), (false, false, 3));
}

/// On the link and on secure QUIC too, a compressed picture not taken (the receiver is behind)
/// starts the video again; one that is taken, or an uncompressed one, doesn't.
#[test]
fn compressed_video_starts_again_after_a_skipped_picture() {
    let s = Session::new();
    let slot = s.on_an_encoder();
    let mut started = true;
    let mut send = |f: &MediaFrame, taken: bool| {
        let msgs = vec![vec![0; 64]];
        let through = send_counted(msgs, &s.client, None, f, &mut started, |_| taken);
        assert_eq!(through, taken);
        (started, slot.keyframe.swap(false, Ordering::Relaxed))
    };
    assert_eq!(send(&compressed(false), true), (true, false));
    assert_eq!(send(&MediaFrame::default(), false), (true, false));
    assert_eq!(send(&compressed(false), false), (false, true));
    assert_eq!(s.client.skipped.load(Ordering::Relaxed), 2);
}

/// Every move to another path starts compressed video again, whether the old one failed or not:
/// what was written there last may never have been read. A session's first path asks nothing.
#[test]
fn compressed_video_starts_again_on_another_path() {
    let s = Session::new();
    let cx = s.cx();
    let slot = s.on_an_encoder();
    let asked = || slot.keyframe.swap(false, Ordering::Relaxed);
    let wants = Wants::default();
    let mut first = FrameLoop::new(&s.cfg, None);
    first.keep_path(&cx, &wants, true, &mut |_| {}).unwrap();
    assert!(matches!(first.path, Some(Path::Inline)));
    assert!(!asked(), "nothing had started");
    // (Nor does a turn on the path there is.)
    first.hx_started = true;
    first.between(&cx, &wants, &mut |_| {}).unwrap();
    assert_eq!((first.hx_started, asked()), (true, false));
    for failed in [None, Some("closed".to_owned())] {
        let mut fl = FrameLoop::new(&s.cfg, None);
        fl.hx_started = true;
        fl.current = Some(on_quic());
        fl.path = Some(quic_path(&Arc::new(Mutex::new(failed.clone()))));
        fl.between(&cx, &wants, &mut |_| {}).unwrap();
        assert!(matches!(fl.path, Some(Path::Inline)));
        assert_eq!((fl.hx_started, asked()), (false, true), "{failed:?}");
    }
}

/// After a path that took long to open only the newest picture goes: the keyframe the move
/// asked for may be among those dropped, so it is asked for again.
#[test]
fn a_keyframe_dropped_for_the_newest_picture_is_asked_for_again() {
    let s = Session::new();
    let cx = s.cx();
    let slot = s.on_an_encoder();
    let wants = Wants::default();
    let mut fl = FrameLoop::new(&s.cfg, None);
    fl.current = Some(wants.clone());
    fl.path = Some(Path::Inline);
    fl.late = true;
    s.frames.0.push(Arc::new(compressed(false))).unwrap();
    let key = Arc::new(compressed(true));
    fl.serve_frame(&cx, key, wants, &mut |_| {}).unwrap();
    assert!(!fl.hx_started, "the newest builds on one that was dropped");
    assert!(slot.keyframe.load(Ordering::Relaxed));
}

/// A picture's write that fails on the control connection is an error at once.
#[test]
fn a_failed_write_on_the_control_connection_ends_the_session() {
    let s = Session::new();
    (s.w.lock_ok().shutdown(std::net::Shutdown::Both)).unwrap();
    let mut counters = PathCounters::default();
    let sent = send_on_path(
        &s.cx(),
        &mut Path::Inline,
        &MediaFrame::default(),
        vec![vec![0; 64]],
        None,
        &mut counters,
        &mut false,
    );
    assert!(sent.is_err());
    assert!(counters.fault.is_none());
}

/// UDP's short form (§E.33) is for a receiver that listed it, and for no other.
#[test]
fn short_packets_are_for_receivers_that_listed_them() {
    let s = Session::new();
    let heard = Heard {
        wants: Arc::new(Mutex::new(Some(Wants::default()))),
        ..Default::default()
    };
    for (list, short) in [
        (Some("resume/1 udp-short/1"), true),
        (Some("resume/1"), false),
        (Some("udp-short/2"), false),
        (None, false),
    ] {
        *s.client.ext.lock_ok() = crate::ext::Active::negotiate(list);
        let wants = wants_now(&s.cx(), &heard).expect("asked");
        assert_eq!(wants.udp_short, short, "{list:?}");
    }
}

/// The report to a receiver on the multicast stream says how much sound the stream sent since
/// it came to it, with no picture sent at all.
#[test]
fn a_report_counts_the_multicast_streams_sound() {
    let mut s = Session::new();
    *s.client.ext.lock_ok() = crate::ext::Active::negotiate(Some("stats/1"));
    let sent = Arc::new(McSent::default());
    s.multicast = Some(Arc::new(McOffer {
        xml: String::new(),
        mode: crate::mcast::Mode::Plain,
        group: None,
        sent: sent.clone(),
        quality: 92,
    }));
    let cx = s.cx();
    let wn = Wants {
        video: true,
        audio: true,
        multicast: true,
        ..Default::default()
    };
    let mut fl = FrameLoop::new(&s.cfg, None);
    fl.path = Some(Path::Multicast);
    // (Sent before this receiver was on it: not counted.)
    sent.message(2, 800);
    fl.look_at_group(&cx, &wn);
    sent.message(2, 800);
    sent.message(2, 800);
    let group_quality = fl.look_at_group(&cx, &wn);
    let Some(a_while_ago) = Instant::now().checked_sub(Duration::from_secs(2)) else {
        return;
    };
    fl.health.since = a_while_ago;
    fl.health.report(&cx, 70, group_quality);
    let mut r = &s._receiver;
    r.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let f = read_frame(&mut r, &CONTROL_LIMITS).unwrap().unwrap();
    let e = crate::control::parse_element(&String::from_utf8_lossy(&f.payload)).unwrap();
    let report = crate::ext::SenderReport::parse(&e);
    assert_eq!((report.v_tx, report.group_a_tx), (0, Some(2)));
    assert_eq!(report.group_q, Some(92));
}
