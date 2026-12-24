use super::*;

#[test]
fn configs_from_json() {
    let c = Config::from_json(
        &json!({"desk": "10.0.0.2", "token": "t", "transport": "multicast",
            "ca_sha256": "AB:CD", "buffer_ms": 20, "udp_port": 29224}),
    )
    .unwrap();
    assert_eq!(c.transport, Transport::Multicast);
    assert_eq!(c.trust, Some(Trust::Sha256("AB:CD".into())));
    assert_eq!((c.buffer_ms, c.udp_port), (20.0, Some(29224)));
    assert!(Config::from_json(&json!({"desk": "x", "transport": "radio"})).is_err());
    assert!(Config::from_json(&json!({})).is_err());
}

/// The desk's `iem_meters` (idn-iem.md §I.7.1): its channels by id, a bad entry
/// skipped; another message is not one.
#[test]
fn the_desks_meters_are_read() {
    let v = json!({"type": "iem_meters", "seq": 42,
            "ch": {"1": [-12.0, -15.1], "3": [-144.0, -144.0], "x": [0, 0], "4": "loud"}});
    let (seq, ch) = Meters::parse_desk(&v).unwrap();
    assert_eq!(seq, 42);
    assert_eq!(ch.keys().copied().collect::<Vec<_>>(), [1, 3]);
    assert_eq!(
        ch[&1],
        Level {
            peak_db: -12.0,
            rms_db: -15.1
        }
    );
    assert_eq!(ch[&3].peak_db, -144.0);
    assert!(Meters::parse_desk(&json!({"type": "meters", "seq": 1, "ch": {}})).is_none());
    assert!(Meters::parse_desk(&json!({"type": "iem_meters", "ch": {}})).is_none());
    // Linear to dB, one decimal; nothing is −144.
    let l = Level::of(0.25, 0.25 * 0.25 / 2.0);
    assert_eq!((l.peak_db, l.rms_db), (-12.0, -15.1));
    assert_eq!(Level::of(0.0, 0.0), Level::default());
    let m = Meters {
        on: true,
        channels: ch,
        seq,
        ..Default::default()
    };
    let j = m.to_json();
    assert_eq!(j["channels"]["1"], json!([-12.0, -15.1]));
    assert_eq!((j["seq"].as_u64(), j["age_ms"].is_null()), (Some(42), true));
    assert_eq!(j["output"][0], json!([-144.0, -144.0]));
    assert!(j["refused"].is_null());
}

/// The desk's reply to the meters' subscription: one refusing them (named, or an
/// older desk's naming none) leaves them off, saying why; one refusing another topic
/// only, or taking them, doesn't; taken again, the refusal is over.
#[test]
fn a_refusal_of_the_meters_is_kept() {
    let no = json!({"type": "subscribe", "ok": false, "refused": ["iem_meters"],
            "error": "no meters for you"});
    assert_eq!(meters_refusal(&no).as_deref(), Some("no meters for you"));
    let old = json!({"type": "subscribe", "ok": false, "error": "outside"});
    assert_eq!(meters_refusal(&old).as_deref(), Some("outside"));
    let other = json!({"type": "subscribe", "ok": false, "refused": ["audit"], "error": "x"});
    assert_eq!(meters_refusal(&other), None);
    assert_eq!(
        meters_refusal(&json!({"type": "subscribe", "ok": true})),
        None
    );
    assert_eq!(meters_refusal(&json!({"type": "reply", "ok": false})), None);
    let mut d = DeskMeters {
        seq: 3,
        channels: BTreeMap::from([(1, Level::default())]),
        received: Some(Instant::now()),
        refused: None,
    };
    d.subscribe_reply(&no);
    assert!(d.channels.is_empty() && d.received.is_none());
    assert_eq!(d.refused.as_deref(), Some("no meters for you"));
    d.subscribe_reply(&other);
    assert!(d.refused.is_some());
    d.subscribe_reply(&json!({"type": "subscribe", "ok": true}));
    assert!(d.refused.is_none());
    let m = Meters {
        refused: Some("no".into()),
        ..Default::default()
    };
    assert_eq!(m.to_json()["refused"], "no");
}

/// The output meter as `render` left it while it is called; not called for a while,
/// it falls, and is silent after 2 s.
#[test]
fn the_output_meter_falls_without_render() {
    let loud = [0.5, 0.125, 0.25, 0.03125];
    let ms = Duration::from_millis;
    let now = output_levels(loud, Some(ms(10)));
    assert_eq!(now[0], Level::of(0.5, 0.125));
    assert_eq!(
        output_levels(loud, Some(ms(300)))[1],
        Level::of(0.25, 0.03125)
    );
    assert_eq!(output_levels(loud, None)[0], Level::of(0.5, 0.125));
    let later = output_levels(loud, Some(ms(900)));
    assert!(later[0].peak_db < now[0].peak_db - 10.0, "{later:?}");
    assert!(later[0].peak_db > -144.0, "{later:?}");
    let gone = output_levels(loud, Some(ms(2100)));
    assert_eq!(gone, [Level::default(), Level::default()]);
}

#[test]
fn the_merge_keeps_changes_on_their_way() {
    let mut desk = Mix {
        id: "d".into(),
        master_db: -3.0,
        ..Default::default()
    };
    desk.channels.insert(1, ChannelMix::default());
    desk.channels.insert(2, ChannelMix::default());
    let mut local = desk.clone();
    local.master_db = -10.0;
    local.channels.get_mut(&1).unwrap().level_db = -6.0;
    local.channels.insert(
        5,
        ChannelMix {
            pan: 0.5,
            ..Default::default()
        },
    );
    let mut c = Ctl {
        mix_id: Some("d".into()),
        channels: Vec::new(),
        mix: Some(local),
        desk_mix: Some(desk.clone()),
        pending: BTreeMap::new(),
        next_id: 1,
        next_seq: 1,
        no_mix_said: false,
        offered: Vec::new(),
        token_mixes: false,
    };
    for k in ["master_db", "c1.level_db", "c5.pan"] {
        c.pending.insert(
            k.into(),
            Pending {
                dirty: true,
                inflight: None,
            },
        );
    }
    // The sound person moved channel 2 meanwhile, and channel 1's pan.
    let mut d = desk;
    d.channels.get_mut(&2).unwrap().level_db = -20.0;
    d.channels.get_mut(&1).unwrap().pan = -1.0;
    c.desk_mix = Some(d);
    let m = c.merged().unwrap();
    assert_eq!(m.master_db, -10.0);
    assert_eq!((m.channels[&1].level_db, m.channels[&1].pan), (-6.0, -1.0));
    assert_eq!(m.channels[&2].level_db, -20.0);
    assert_eq!(m.channels[&5].pan, 0.5);
    let (id, msg) = c.command("c1.level_db").unwrap();
    assert_eq!(id, 1);
    assert_eq!(
        msg["body"],
        json!({"id": "d", "channels": {"1": {"level_db": -6.0}}})
    );
    assert_eq!(
        (msg["control"].as_str(), msg["seq"].as_u64()),
        (Some("iem.d.c1.level_db"), Some(1))
    );
    assert_eq!(c.command("master_db").unwrap().1["seq"], 2);
}

/// A receiver whose UDP session goes to `desk`, without its threads: the test drives
/// `tick` and `reply`. A KEEPALIVE goes at each tick while subscribed.
fn bare(desk: &UdpSocket) -> Receiver {
    let addr = desk.local_addr().unwrap();
    let now = Instant::now();
    let cfg = Config::default();
    let core = Arc::new(Core {
        token: Mutex::new("old".into()),
        endpoint: http::Endpoint {
            host: "127.0.0.1".into(),
            port: addr.port(),
            addr,
            tls: None,
        },
        client: 42,
        socket: Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap()),
        net: Mutex::new(Net {
            session: Session::Connecting,
            asked: Transport::Unicast,
            transport: Transport::Unicast,
            desk_udp: Some(addr),
            group: None,
            flow: 7,
            layout: 1,
            keepalive: Duration::ZERO,
            timeout: Duration::from_secs(5),
            last_reply: None,
            next_subscribe: now,
            subscribed_at: None,
            last_keepalive: now,
            keepalive_sent: None,
            subscribe_sent: false,
            rtt_ms: None,
            audio_at: None,
            mcast_audio_at: None,
            mcast_gap: false,
            mcast: None,
            subscribes: 0,
            error: None,
        }),
        net_cv: Condvar::new(),
        ctl: Mutex::new(Ctl {
            mix_id: None,
            channels: Vec::new(),
            mix: None,
            desk_mix: None,
            pending: BTreeMap::new(),
            next_id: 1,
            next_seq: 1,
            no_mix_said: false,
            offered: Vec::new(),
            token_mixes: false,
        }),
        desc: Mutex::new(Description {
            desk: "test".into(),
            flow: 7,
            layout: 1,
            channels: Vec::new(),
            multicast: None,
            unicast: Some(addr.port()),
            desk_ms: 10.0,
        }),
        compiled: Mutex::default(),
        compiled_version: AtomicU64::new(0),
        handover: Mutex::default(),
        jitter: Mutex::new(Jitter::new(
            5.0,
            cfg.buffer_ms,
            cfg.min_buffer_ms,
            cfg.max_buffer_ms,
        )),
        engine: Mutex::new(Engine::new()),
        events: Mutex::default(),
        events_cv: Condvar::new(),
        callback: Mutex::default(),
        callback_cv: Condvar::new(),
        stop: AtomicBool::new(false),
        refetch: AtomicBool::new(false),
        push_up: AtomicBool::new(false),
        output_us: AtomicU64::new(0),
        meters_on: AtomicBool::new(false),
        desk_meters: Mutex::default(),
        output_level: Default::default(),
        rendered_us: AtomicU64::new(0),
        born: now,
        meters_retry: AtomicBool::new(false),
        cfg,
    });
    Receiver {
        core: core.clone(),
        _life: Arc::new(Life {
            core,
            threads: Mutex::default(),
        }),
    }
}

/// A wait too long to add to now waits for good, not a panic.
#[test]
fn a_wait_without_end_does_not_panic() {
    let desk = UdpSocket::bind("127.0.0.1:0").unwrap();
    let rx = bare(&desk);
    rx.core.event(Event::MixChanged);
    assert!(matches!(
        rx.next_event(Duration::MAX),
        Some(Event::MixChanged)
    ));
    assert_eq!(time_left(None), Duration::MAX);
    rx.core.stop.store(true, Ordering::SeqCst);
    assert!(rx.next_event(Duration::MAX).is_none(), "stopped: none");
}

/// A REPLY names no request: the OK of a KEEPALIVE sent before a change (a new
/// token, new flags) doesn't stand for the SUBSCRIBE the change needs, whether it
/// comes before that SUBSCRIBE went or after (that one lost, it goes again).
#[test]
fn a_late_keepalive_ok_does_not_stand_for_the_new_subscribe() {
    let desk = UdpSocket::bind("127.0.0.1:0").unwrap();
    desk.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let rx = bare(&desk);
    let core = &rx.core;
    let next = || {
        let mut b = vec![0u8; wire::MAX_PACKET + 1];
        let (len, _) = desk.recv_from(&mut b).unwrap();
        wire::parse(&b[..len]).unwrap()
    };
    let ok = || wire::Reply {
        flow: 7,
        client: 42,
        status: Reply::Ok,
        layout: 1,
        keepalive_ms: 0,
        timeout_ms: 0,
        message: String::new(),
    };
    let session = || core.net.lock_ok().session.clone();
    let subscribed = |token: &str| match next() {
        Packet::Subscribe(s) => s.token == token,
        _ => false,
    };
    core.tick();
    assert!(subscribed("old"));
    core.reply(ok());
    assert_eq!(session(), Session::Ok);
    // A KEEPALIVE goes; the token changes before its OK comes back.
    core.tick();
    assert!(matches!(next(), Packet::Keepalive { .. }));
    rx.set_token("new");
    core.reply(ok());
    assert_eq!(session(), Session::Connecting, "the KEEPALIVE's OK");
    core.tick();
    assert!(subscribed("new"), "the new token sent");
    core.reply(ok());
    assert_eq!(session(), Session::Ok);
    // The KEEPALIVE's OK after the SUBSCRIBE went: still not that one's.
    core.tick();
    assert!(matches!(next(), Packet::Keepalive { .. }));
    rx.set_token("newer");
    core.tick();
    assert!(subscribed("newer"));
    core.reply(ok());
    assert_eq!(session(), Session::Connecting, "the KEEPALIVE's OK");
    core.net.lock_ok().next_subscribe = Instant::now();
    core.tick();
    assert!(subscribed("newer"), "sent again");
    core.reply(ok());
    assert_eq!(session(), Session::Ok);
}

/// A KEEPALIVE whose OK was lost before a change (a new token): the next SUBSCRIBE's
/// OK, taken as that KEEPALIVE's, makes no round trip from the KEEPALIVE's time (one
/// sample far too long).
#[test]
fn a_lost_keepalive_ok_makes_no_round_trip() {
    let desk = UdpSocket::bind("127.0.0.1:0").unwrap();
    desk.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let rx = bare(&desk);
    let core = &rx.core;
    let next = || {
        let mut b = vec![0u8; wire::MAX_PACKET + 1];
        let (len, _) = desk.recv_from(&mut b).unwrap();
        wire::parse(&b[..len]).unwrap()
    };
    let ok = || wire::Reply {
        flow: 7,
        client: 42,
        status: Reply::Ok,
        layout: 1,
        keepalive_ms: 0,
        timeout_ms: 0,
        message: String::new(),
    };
    core.tick();
    assert!(matches!(next(), Packet::Subscribe(_)));
    core.reply(ok());
    // A KEEPALIVE goes; the token changes, and its OK never comes.
    core.tick();
    assert!(matches!(next(), Packet::Keepalive { .. }));
    std::thread::sleep(Duration::from_millis(300));
    rx.set_token("new");
    core.tick();
    assert!(matches!(next(), Packet::Subscribe(_)));
    core.reply(ok());
    assert_eq!(core.net.lock_ok().rtt_ms, None);
}

/// Auto, fallen back to unicast when multicast audio stopped, and the desk has no room
/// for another unicast phone: back to the group, not refused for good.
#[test]
fn auto_goes_back_to_multicast_when_unicast_is_full() {
    let desk = UdpSocket::bind("127.0.0.1:0").unwrap();
    desk.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let rx = bare(&desk);
    let core = &rx.core;
    let flags = || {
        let mut b = vec![0u8; wire::MAX_PACKET + 1];
        let (len, _) = desk.recv_from(&mut b).unwrap();
        match wire::parse(&b[..len]).unwrap() {
            Packet::Subscribe(s) => s.flags,
            p => panic!("not a SUBSCRIBE: {p:?}"),
        }
    };
    {
        let now = Instant::now();
        let mut n = core.net.lock_ok();
        n.asked = Transport::Auto;
        n.transport = Transport::Multicast;
        n.group = Some((Ipv4Addr::new(239, 1, 2, 3), 29_400));
        n.session = Session::Ok;
        n.last_reply = Some(now);
        n.subscribed_at = Some(now - Duration::from_secs(10));
        n.mcast_audio_at = Some(now - Duration::from_secs(5));
    }
    // Multicast audio stopped: unicast asked for.
    core.tick();
    assert_eq!(core.net.lock_ok().transport, Transport::Unicast);
    assert_eq!(flags(), wire::WANT_UNICAST);
    // The desk is full for unicast: back to the group, asked for again later.
    core.reply(wire::Reply {
        flow: 7,
        client: 42,
        status: Reply::Full,
        layout: 1,
        keepalive_ms: 0,
        timeout_ms: 0,
        message: "the desk sends to 1 phones already".into(),
    });
    assert_eq!(core.net.lock_ok().transport, Transport::Multicast);
    core.net.lock_ok().next_subscribe = Instant::now();
    core.tick();
    assert_eq!(flags(), wire::WANT_MULTICAST);
}

/// Auto, on multicast: a gap (the desk started again, the Wi-Fi away) and a session made
/// again wait for the group's audio afresh. What was heard before the gap is no reason to
/// go to unicast; a group that then stays silent is.
#[test]
fn auto_stays_on_multicast_after_a_gap() {
    let desk = UdpSocket::bind("127.0.0.1:0").unwrap();
    desk.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let rx = bare(&desk);
    let core = &rx.core;
    let flags = || {
        let mut b = vec![0u8; wire::MAX_PACKET + 1];
        let (len, _) = desk.recv_from(&mut b).unwrap();
        match wire::parse(&b[..len]).unwrap() {
            Packet::Subscribe(s) => s.flags,
            p => panic!("not a SUBSCRIBE: {p:?}"),
        }
    };
    {
        // Audio came, then nothing for 10 s: the desk stopped answering too.
        let now = Instant::now();
        let mut n = core.net.lock_ok();
        n.asked = Transport::Auto;
        n.transport = Transport::Multicast;
        n.group = Some((Ipv4Addr::new(239, 1, 2, 3), 29_400));
        n.keepalive = Duration::from_secs(60);
        n.session = Session::Ok;
        n.last_reply = Some(now - Duration::from_secs(10));
        n.subscribed_at = Some(now - Duration::from_secs(60));
        n.mcast_audio_at = Some(now - Duration::from_secs(10));
    }
    core.tick();
    assert_eq!(flags(), wire::WANT_MULTICAST);
    core.reply(wire::Reply {
        flow: 7,
        client: 42,
        status: Reply::Ok,
        layout: 1,
        keepalive_ms: 0,
        timeout_ms: 0,
        message: String::new(),
    });
    assert_eq!(core.net.lock_ok().session, Session::Ok);
    core.tick();
    assert_eq!(core.net.lock_ok().transport, Transport::Multicast);
    // No audio from the group since the new session, past the wait for it.
    core.net.lock_ok().subscribed_at = Some(Instant::now() - Duration::from_secs(10));
    core.tick();
    assert_eq!(core.net.lock_ok().transport, Transport::Unicast);
}

/// Auto, fallen back to unicast as the desk went away: the desk back with another flow and
/// group, the phone goes to multicast again, its audio waited for afresh. Only then: the
/// same desk described again (a new layout) leaves it on unicast, and so does a phone
/// asked to stay there.
#[test]
fn auto_goes_back_to_multicast_when_the_desk_starts_again() {
    let desk = UdpSocket::bind("127.0.0.1:0").unwrap();
    desk.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let rx = bare(&desk);
    let core = &rx.core;
    let flags = || {
        let mut b = vec![0u8; wire::MAX_PACKET + 1];
        let (len, _) = desk.recv_from(&mut b).unwrap();
        match wire::parse(&b[..len]).unwrap() {
            Packet::Subscribe(s) => s.flags,
            p => panic!("not a SUBSCRIBE: {p:?}"),
        }
    };
    let ok = |flow| wire::Reply {
        flow,
        client: 42,
        status: Reply::Ok,
        layout: 1,
        keepalive_ms: 0,
        timeout_ms: 0,
        message: String::new(),
    };
    let old = (Ipv4Addr::new(239, 1, 2, 3), 29_400);
    let new = (Ipv4Addr::new(239, 4, 5, 6), 29_400);
    core.desc.lock_ok().multicast = Some(old);
    {
        let now = Instant::now();
        let mut n = core.net.lock_ok();
        n.asked = Transport::Auto;
        n.transport = Transport::Multicast;
        n.group = Some(old);
        n.keepalive = Duration::from_secs(60);
        n.session = Session::Ok;
        n.last_reply = Some(now);
        n.subscribed_at = Some(now - Duration::from_secs(60));
        n.mcast_audio_at = Some(now - Duration::from_secs(3));
    }
    // The desk away: its audio stopped, unicast asked for.
    core.tick();
    assert_eq!(core.net.lock_ok().transport, Transport::Unicast);
    assert_eq!(flags(), wire::WANT_UNICAST);
    // Another layout of the same flow and group: unicast stays.
    let mut d = core.desc.lock_ok().clone();
    d.layout = 2;
    core.described(d.clone());
    assert_eq!(core.net.lock_ok().transport, Transport::Unicast);
    // The desk back: its OK names the new flow, whose description is fetched.
    core.reply(ok(8));
    assert_eq!(core.net.lock_ok().session, Session::Ok);
    assert!(core.refetch.load(Ordering::Relaxed));
    d.flow = 8;
    d.multicast = Some(new);
    core.described(d.clone());
    {
        let n = core.net.lock_ok();
        assert_eq!((n.transport, n.group), (Transport::Multicast, Some(new)));
        assert_eq!(n.session, Session::Connecting);
    }
    core.tick();
    assert_eq!(flags(), wire::WANT_MULTICAST);
    core.reply(ok(8));
    core.tick();
    {
        let n = core.net.lock_ok();
        assert_eq!(
            (&n.session, n.transport),
            (&Session::Ok, Transport::Multicast)
        );
    }
    // Started again once more, seen before its audio was missed: still multicast, and
    // subscribed again (the new desk has no session of this phone's).
    core.net.lock_ok().mcast_audio_at = Some(Instant::now() - Duration::from_secs(3));
    d.flow = 9;
    d.multicast = Some(old);
    core.described(d.clone());
    core.tick();
    assert_eq!(core.net.lock_ok().transport, Transport::Multicast);
    assert_eq!(flags(), wire::WANT_MULTICAST);
    core.reply(ok(9));
    // The new group silent past the wait for it: unicast.
    core.net.lock_ok().subscribed_at = Some(Instant::now() - Duration::from_secs(10));
    core.tick();
    assert_eq!(core.net.lock_ok().transport, Transport::Unicast);
    assert_eq!(flags(), wire::WANT_UNICAST);
    // Asked for unicast: a desk started again changes nothing.
    core.net.lock_ok().asked = Transport::Unicast;
    d.flow = 10;
    d.multicast = Some(new);
    core.described(d);
    assert_eq!(core.net.lock_ok().transport, Transport::Unicast);
}

/// A desk that answers it is busy until the time to connect is over: the error is the
/// desk's answer, not that none came; also when the last try got none.
#[test]
fn a_busy_desk_is_told_from_a_silent_one() {
    let desk = UdpSocket::bind("127.0.0.1:0").unwrap();
    let rx = bare(&desk);
    let core = rx.core.clone();
    let soon = || Instant::now().checked_add(Duration::from_millis(300));
    assert_eq!(core.answered(soon()), Err(Error::Timeout));
    let busy = Error::Busy("too many at once".into());
    core.net.lock_ok().session = Session::Refused(busy.clone());
    let later = core.clone();
    let t = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        later.net.lock_ok().session = Session::Connecting;
        later.net_cv.notify_all();
    });
    assert_eq!(core.answered(soon()), Err(busy));
    t.join().unwrap();
    core.net.lock_ok().session = Session::Ok;
    assert_eq!(core.answered(soon()), Ok(()));
}
