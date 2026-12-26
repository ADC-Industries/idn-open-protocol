use super::*;

const PEER: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 1));

/// One address has so many viewers, fewer that aren't connected, and starts so many
/// sources; others have theirs, and this machine is held to none of it.
#[test]
fn one_address_leaves_places_for_others() {
    let sessions: Mutex<HashMap<String, Session>> = Mutex::default();
    let places = ViewerConfig::default().places();
    let mut n = 0;
    let mut take = |ip: IpAddr| {
        n += 1;
        take_place(&sessions, places, &format!("s{n}"), &Arc::default(), ip)
    };
    let four: Vec<_> = (0..4).map(|_| take(PEER).expect("a place")).collect();
    assert!(take(PEER).is_none(), "a fifth that isn't connected");
    for c in &four {
        c.store(true, Ordering::Relaxed);
    }
    for _ in 0..4 {
        take(PEER).expect("a place").store(true, Ordering::Relaxed);
    }
    assert!(take(PEER).is_none(), "a ninth");
    assert!(take(IpAddr::from([10, 0, 0, 2])).is_some());
    for _ in 0..20 {
        assert!(take(IpAddr::from([127, 0, 0, 1])).is_some());
    }

    let mut feeds = HashMap::new();
    let (tx, _rx) = sync_channel::<Wake>(1);
    let mut start = |ip: IpAddr, k: usize| {
        feed_in(
            &mut feeds,
            &format!("CAM ({k})"),
            tx.clone(),
            ip,
            |_| Ok(()),
        )
    };
    for k in 0..MAX_FEEDS_EACH {
        assert!(start(PEER, k).is_ok());
    }
    assert!(start(PEER, 90).is_err());
    assert!(start(PEER, 0).is_ok(), "one that runs is joined");
    assert!(start(IpAddr::from([10, 0, 0, 2]), 91).is_ok());
}

/// Without a password: this machine only, no identity to receive encrypted sources with,
/// and no answers for other origins, each unless it is asked for.
#[test]
fn an_open_viewer_shares_nothing_unasked() {
    let origin = "http://player.example:8080";
    let secure = Some(idn_open_protocol::secure::SecureConfig::new("a passphrase").unwrap());
    let open = ViewerConfig {
        secure,
        ..Default::default()
    };
    assert!(open.listens_on().is_loopback());
    assert!(open.identity().is_none());
    assert!(!open.answers_origin(origin));
    let asked = ViewerConfig {
        share_secured: true,
        bind: Some(IpAddr::from([0, 0, 0, 0])),
        origins: vec![format!("{origin}/")],
        ..open.clone()
    };
    assert!(asked.listens_on().is_unspecified());
    assert!(asked.identity().is_some());
    assert!(asked.answers_origin(origin) && !asked.answers_origin("http://other.example"));
    let locked = ViewerConfig {
        password: Some("a password".into()),
        ..open.clone()
    };
    assert!(locked.listens_on().is_unspecified());
    assert!(locked.identity().is_some());
    assert!(!locked.answers_origin(origin));
    let listening = ViewerConfig {
        listen: ListenChannel::parse("English=BOOTH (Mixer)")
            .into_iter()
            .collect(),
        ..open
    };
    assert!(listening.listens_on().is_unspecified());
    assert!(listening.identity().is_some());
    assert!(listening.answers_origin(origin));
}

/// A source that refused the viewer for want of encryption is left out for a while, others
/// aren't.
#[test]
fn a_source_that_requires_encryption_is_left_out() {
    let st = State {
        cfg: ViewerConfig::default(),
        ff: Arc::new(Ffmpeg::probe()),
        feeds: Default::default(),
        sessions: Default::default(),
        browser: None,
        kept_out: Mutex::default(),
        gate: None,
        drops: Mutex::default(),
        stop: Arc::default(),
        udp: Mutex::default(),
    };
    assert!(!st.keeps_out("BOX (Cam)"));
    st.kept_out
        .lock_ok()
        .insert("BOX (Cam)".into(), Instant::now());
    assert!(st.keeps_out("BOX (Cam)") && !st.keeps_out("BOX (Other)"));
    let long_ago = Instant::now().checked_sub(KEPT_OUT + Duration::from_secs(1));
    if let Some(t) = long_ago {
        st.kept_out.lock_ok().insert("BOX (Cam)".into(), t);
        assert!(!st.keeps_out("BOX (Cam)"), "asked again after a while");
    }
}

/// An open viewer takes the names of sources only, not an address.
#[test]
fn an_open_viewer_refuses_an_address() {
    let st = Arc::new(State {
        cfg: ViewerConfig::default(),
        ff: Arc::new(Ffmpeg::probe()),
        feeds: Default::default(),
        sessions: Default::default(),
        browser: None,
        kept_out: Mutex::default(),
        gate: None,
        drops: Mutex::default(),
        stop: Arc::default(),
        udp: Mutex::default(),
    });
    let mut r = request("127.0.0.1");
    r.method = "POST".into();
    r.path = "/whep/127.0.0.1%3A5961".into();
    r.headers
        .insert("origin".to_owned(), "http://player.example".to_owned());
    let a = handle(&st, r);
    assert_eq!(a.status, "404 Not Found");
    assert!(
        !a.headers
            .iter()
            .any(|(n, _)| n.starts_with("Access-Control"))
    );
    assert!(st.sessions.lock_ok().is_empty());
}

/// Offers that come together never take more places than the most allowed (
/// each counted, then added later, and all passed).
#[test]
fn sessions_together_stay_under_the_most() {
    let sessions: Arc<Mutex<HashMap<String, Session>>> = Arc::default();
    let peer = IpAddr::from([10, 0, 0, 1]);
    let taken: usize = std::thread::scope(|sc| {
        let all: Vec<_> = (0..4 * MAX_SESSIONS)
            .map(|n| {
                let sessions = &sessions;
                let places = ViewerConfig {
                    per_address: Some(usize::MAX),
                    ..Default::default()
                }
                .places();
                sc.spawn(move || {
                    let stop = Arc::new(AtomicBool::new(false));
                    take_place(sessions, places, &format!("s{n}"), &stop, peer).is_some()
                })
            })
            .collect();
        all.into_iter().map(|t| t.join().unwrap() as usize).sum()
    });
    assert_eq!(taken, MAX_SESSIONS);
    assert_eq!(sessions.lock_ok().len(), MAX_SESSIONS);
}

/// Playback reports are taken from an address with a session that runs, one each
/// [`REPORT_EVERY`] a session.
#[test]
fn reports_are_a_sessions_and_so_often() {
    let (a, b) = (IpAddr::from([10, 0, 0, 1]), IpAddr::from([10, 0, 0, 2]));
    let sessions: Mutex<HashMap<String, Session>> = Mutex::default();
    let stop: Arc<AtomicBool> = Arc::default();
    let places = ViewerConfig::default().places();
    assert!(take_place(&sessions, places, "one", &stop, a).is_some());
    let mut s = sessions.lock_ok();
    let t0 = Instant::now();
    assert_eq!(may_report(&mut s, b, t0), None);
    assert_eq!(may_report(&mut s, a, t0), Some(true));
    assert_eq!(may_report(&mut s, a, t0), Some(false));
    assert_eq!(may_report(&mut s, a, t0 + REPORT_EVERY), Some(true));
    // Two watching from one address: each has its own.
    drop(s);
    assert!(take_place(&sessions, places, "two", &Arc::default(), a).is_some());
    let mut s = sessions.lock_ok();
    assert_eq!(may_report(&mut s, a, t0 + REPORT_EVERY), Some(true));
    assert_eq!(may_report(&mut s, a, t0 + REPORT_EVERY), Some(false));
    // Ended: none.
    s.remove("two");
    stop.store(true, Ordering::Relaxed);
    assert_eq!(may_report(&mut s, a, t0 + 3 * REPORT_EVERY), None);
}

/// A feed whose thread can't be started is an error for its viewer, and leaves nothing
/// behind: the next viewer starts it, the one after joins it.
#[test]
fn a_feed_that_cant_start_is_an_error_and_not_kept() {
    let mut feeds: HashMap<String, Arc<Feed>> = HashMap::new();
    let (tx, rx) = sync_channel::<Wake>(1);
    let refused = feed_in(&mut feeds, "CAM (1)", tx, PEER, |_| {
        Err(io::Error::other("no more threads"))
    });
    assert!(refused.is_err_and(|e| e.to_string() == "no more threads"));
    assert!(feeds.is_empty());
    // Its viewer's queue is let go with it.
    assert!(matches!(
        rx.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Disconnected)
    ));
    let (tx, _rx) = sync_channel::<Wake>(1);
    let first = feed_in(&mut feeds, "CAM (1)", tx.clone(), PEER, |_| Ok(())).unwrap();
    let again = feed_in(&mut feeds, "CAM (1)", tx, PEER, |_| {
        panic!("a feed that runs isn't started again")
    })
    .unwrap();
    assert!(Arc::ptr_eq(&first, &again));
    assert_eq!(first.viewers.lock_ok().len(), 2);
    assert_eq!(feeds.len(), 1);
}

fn request(host: &str) -> Request {
    Request {
        method: "GET".into(),
        path: "/api/v1/state".into(),
        query: String::new(),
        headers: [("host".to_owned(), host.to_owned())].into(),
        body: Vec::new(),
        peer: "127.0.0.1".parse().unwrap(),
        tls: false,
    }
}

#[test]
fn listening_page_address_and_channels() {
    assert_eq!(
        page_url(&request("192.168.1.20:29216")),
        "http://192.168.1.20:29216/"
    );
    assert_eq!(page_url(&request("church.local")), "http://church.local/");
    assert_eq!(
        page_url(&request("church.local:80")),
        "http://church.local/"
    );
    assert_eq!(
        page_url(&request("[fd00::5]:29216")),
        "http://[fd00::5]:29216/"
    );
    // Opened on this machine: its network address, which a phone can reach.
    for own in ["127.0.0.1:29216", "localhost:29216", "[::1]:29216"] {
        let u = page_url(&request(own));
        assert!(
            u.ends_with(":29216/") && !u.contains("127.0.0.1") && !u.contains("localhost"),
            "{own}: {u}"
        );
    }
    assert_eq!(
        ListenChannel::parse(" Español = MIXER (Matrix 2) "),
        Some(ListenChannel {
            name: "Español".into(),
            source: "MIXER (Matrix 2)".into()
        })
    );
    assert_eq!(ListenChannel::parse("English"), None);
    assert_eq!(ListenChannel::parse("=X (1)"), None);
}

#[test]
fn cross_origin_paths_and_headers() {
    for p in [
        "/api/v1/state",
        "/api/v1/report",
        "/whep/CAM",
        "/whep/session/1",
    ] {
        assert!(cross_origin_path(p), "{p}");
    }
    for p in ["/", "/login", "/api/v1/other"] {
        assert!(!cross_origin_path(p), "{p}");
    }
    let r = with_cors(Response::json("{}"), "http://player.local:8080");
    let h = |k: &str| {
        r.headers
            .iter()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.as_str())
    };
    assert_eq!(
        h("Access-Control-Allow-Origin"),
        Some("http://player.local:8080")
    );
    assert_eq!(h("Access-Control-Expose-Headers"), Some("Location"));
    assert!(h("Access-Control-Allow-Methods").is_some_and(|m| m.contains("DELETE")));
}

#[test]
fn names_in_paths() {
    assert_eq!(
        percent_decode("CAM-1%20(Pulpit%20%2B%20wide)").as_deref(),
        Some("CAM-1 (Pulpit + wide)")
    );
    // A path: a plus stays one; a bad escape is refused.
    assert_eq!(percent_decode("a+b").as_deref(), Some("a+b"));
    assert_eq!(percent_decode("CAM%2"), None);
}

/// A STUN binding request as a browser sends it, with `attrs`.
fn binding_request(attrs: &[(u16, &[u8])]) -> Vec<u8> {
    let mut body = Vec::new();
    for (t, v) in attrs {
        body.extend_from_slice(&t.to_be_bytes());
        body.extend_from_slice(&(v.len() as u16).to_be_bytes());
        body.extend_from_slice(v);
        body.resize(body.len().next_multiple_of(4), 0);
    }
    let mut m = vec![0, 1];
    m.extend_from_slice(&(body.len() as u16).to_be_bytes());
    m.extend_from_slice(&[0x21, 0x12, 0xa4, 0x42]);
    m.extend_from_slice(&[7; 12]);
    m.extend_from_slice(&body);
    m
}

/// A STUN binding request with `attrs`, signed with ICE password `pwd`: its
/// MESSAGE-INTEGRITY last, as a browser signs it.
fn signed_request(attrs: &[(u16, &[u8])], pwd: &str) -> Vec<u8> {
    signed_request_with_id(attrs, pwd, [7; 12])
}

/// [`signed_request`] with transaction id `id` (each check a browser makes has its own).
fn signed_request_with_id(attrs: &[(u16, &[u8])], pwd: &str, id: [u8; 12]) -> Vec<u8> {
    let blank = [0u8; 20];
    let mut all = attrs.to_vec();
    all.push((STUN_MESSAGE_INTEGRITY, &blank[..]));
    let mut m = binding_request(&all);
    m[8..20].copy_from_slice(&id);
    let at = m.len() - 20;
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, pwd.as_bytes());
    let tag = ring::hmac::sign(&key, &m[..at - 4]);
    m[at..].copy_from_slice(tag.as_ref());
    m
}

/// The sample request of RFC 5769 §2.1 (USERNAME `evtj:h6vY`, password
/// `VOkJxbRl1RmTxUk/WvJxBt`), up to its MESSAGE-INTEGRITY.
const RFC5769_REQUEST: [u8; 100] = [
    0x00, 0x01, 0x00, 0x58, 0x21, 0x12, 0xa4, 0x42, 0xb7, 0xe7, 0xa7, 0x01, 0xbc, 0x34, 0xd6, 0x86,
    0xfa, 0x87, 0xdf, 0xae, 0x80, 0x22, 0x00, 0x10, 0x53, 0x54, 0x55, 0x4e, 0x20, 0x74, 0x65, 0x73,
    0x74, 0x20, 0x63, 0x6c, 0x69, 0x65, 0x6e, 0x74, 0x00, 0x24, 0x00, 0x04, 0x6e, 0x00, 0x01, 0xff,
    0x80, 0x29, 0x00, 0x08, 0x93, 0x2f, 0xf9, 0xb1, 0x51, 0x26, 0x3b, 0x36, 0x00, 0x06, 0x00, 0x09,
    0x65, 0x76, 0x74, 0x6a, 0x3a, 0x68, 0x36, 0x76, 0x59, 0x20, 0x20, 0x20, 0x00, 0x08, 0x00, 0x14,
    0x9a, 0xea, 0xa7, 0x0c, 0xbf, 0xd8, 0xcb, 0x56, 0x78, 0x1e, 0xf2, 0xb5, 0xb2, 0xd3, 0xf2, 0x49,
    0xc1, 0xb5, 0x71, 0xa2,
];

/// MESSAGE-INTEGRITY as RFC 8489 has it: the RFC 5769 sample passes with its password
/// (with its FINGERPRINT after, and without it), not with another password, nor with
/// a byte changed, its MESSAGE-INTEGRITY missing or its USERNAME only after it.
#[test]
fn stun_message_integrity() {
    let key =
        |p: &str| ring::hmac::Key::new(ring::hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, p.as_bytes());
    let right = key("VOkJxbRl1RmTxUk/WvJxBt");
    // With its FINGERPRINT (the header's length counts it: 0x58).
    let mut m = RFC5769_REQUEST.to_vec();
    m.extend_from_slice(&[0x80, 0x28, 0x00, 0x04, 0x90, 0xd3, 0xc7, 0xc9]);
    assert_eq!(stun_request_ufrag(&m), Some("evtj"));
    assert!(stun_signed(&m, &right));
    // Without it (the length 0x50).
    let mut short = RFC5769_REQUEST.to_vec();
    short[3] = 0x50;
    assert!(stun_signed(&short, &right));
    assert!(!stun_signed(&m, &key("VOkJxbRl1RmTxUk/WvJxBu")));
    // A byte of the signed part changed (the priority).
    let mut changed = m.clone();
    changed[47] ^= 1;
    assert!(!stun_signed(&changed, &right));
    // The HMAC's last byte changed.
    let mut changed = m.clone();
    changed[99] ^= 1;
    assert!(!stun_signed(&changed, &right));
    // No MESSAGE-INTEGRITY; a USERNAME only after it.
    let user = (STUN_USERNAME, &b"evtj:h6vY"[..]);
    assert!(!stun_signed(&binding_request(&[user]), &right));
    let pwd = "VOkJxbRl1RmTxUk/WvJxBt";
    assert!(stun_signed(&signed_request(&[user], pwd), &right));
    let mut late = signed_request(&[], pwd);
    assert!(!stun_signed(&late, &right));
    late.extend_from_slice(&[0x00, 0x06, 0x00, 0x09]);
    late.extend_from_slice(b"evtj:h6vY\0\0\0");
    late[3] += 16;
    assert_eq!(stun_request_ufrag(&late), Some("evtj"));
    assert!(!stun_signed(&late, &right));
}

/// A STUN request without its session's MESSAGE-INTEGRITY (none, or made with another
/// password) adds no address and takes over none; a signed one does both.
#[test]
fn only_signed_requests_route() {
    let mut routes = Routes::default();
    let (tx1, _rx1) = sync_channel(16);
    let (tx2, _rx2) = sync_channel(16);
    assert!(routes.add("one", "password-one", tx1));
    assert!(routes.add("two", "password-two", tx2));
    let a: SocketAddr = "192.168.1.50:50000".parse().unwrap();
    let to_one = (STUN_USERNAME, &b"one:a"[..]);
    let to_two = (STUN_USERNAME, &b"two:a"[..]);
    let peers = |r: &Routes, u: &str| r.sessions[u].peers.clone();
    // Unsigned, or signed with another session's password: nothing.
    assert!(routes.session_for(a, &binding_request(&[to_one])).is_none());
    let forged = signed_request(&[to_one], "password-two");
    assert!(routes.session_for(a, &forged).is_none());
    assert!(peers(&routes, "one").is_empty() && routes.by_peer.is_empty());
    // Signed: the address noted.
    let signed = signed_request(&[to_one], "password-one");
    assert!(routes.session_for(a, &signed).is_some());
    assert_eq!(peers(&routes, "one"), [a]);
    assert_eq!(routes.by_peer.get(&a).map(String::as_str), Some("one"));
    // Its datagrams go to it by its address.
    assert!(routes.session_for(a, b"\x16one").is_some());
    // Another session's ufrag from that address, unsigned or forged: not taken over.
    assert!(routes.session_for(a, &binding_request(&[to_two])).is_none());
    let forged = signed_request(&[to_two], "password-one");
    assert!(routes.session_for(a, &forged).is_none());
    assert_eq!(routes.by_peer.get(&a).map(String::as_str), Some("one"));
    assert!(peers(&routes, "two").is_empty());
    // Forged requests from many addresses fill nothing.
    for port in 1..=2 * MAX_PEER_ADDRS as u16 {
        let from = SocketAddr::new(a.ip(), port);
        assert!(
            routes
                .session_for(from, &binding_request(&[to_one]))
                .is_none()
        );
    }
    assert_eq!(peers(&routes, "one"), [a]);
    // Signed by session two (a port used again): the address is two's now.
    let signed = signed_request(&[to_two], "password-two");
    assert!(routes.session_for(a, &signed).is_some());
    assert_eq!(routes.by_peer.get(&a).map(String::as_str), Some("two"));
    assert!(peers(&routes, "one").is_empty());
    assert_eq!(peers(&routes, "two"), [a]);
}

/// A signed request sent again (captured: the same transaction id) from other addresses
/// adds none and takes over none; sent again from its own address (a retransmission) it
/// still goes to its session, and the viewer's new check from a new address is noted.
#[test]
fn a_signed_request_sent_again_from_elsewhere_goes_nowhere() {
    let mut routes = Routes::default();
    let (tx1, _rx1) = sync_channel(16);
    let (tx2, _rx2) = sync_channel(16);
    assert!(routes.add("one", "password-one", tx1));
    assert!(routes.add("two", "password-two", tx2));
    let a: SocketAddr = "192.168.1.50:50000".parse().unwrap();
    let b: SocketAddr = "192.168.1.60:50000".parse().unwrap();
    let to_one = (STUN_USERNAME, &b"one:a"[..]);
    let to_two = (STUN_USERNAME, &b"two:b"[..]);
    let peers = |r: &Routes, u: &str| r.sessions[u].peers.clone();
    let first = signed_request_with_id(&[to_one], "password-one", [1; 12]);
    assert!(routes.session_for(a, &first).is_some());
    let theirs = signed_request_with_id(&[to_two], "password-two", [2; 12]);
    assert!(routes.session_for(b, &theirs).is_some());
    // Again from its own address: still its session's.
    assert!(routes.session_for(a, &first).is_some());
    // From many other addresses, and from session two's viewer's: nothing.
    let other: IpAddr = "192.168.1.99".parse().unwrap();
    for port in 1..=2 * MAX_PEER_ADDRS as u16 {
        let from = SocketAddr::new(other, port);
        assert!(routes.session_for(from, &first).is_none());
    }
    assert!(routes.session_for(b, &first).is_none());
    assert_eq!(peers(&routes, "one"), [a]);
    assert_eq!(peers(&routes, "two"), [b]);
    assert_eq!(routes.by_peer.get(&b).map(String::as_str), Some("two"));
    // The viewer's own new check from a new address (its network changed): noted.
    let c: SocketAddr = "10.0.0.7:40000".parse().unwrap();
    let moved = signed_request_with_id(&[to_one], "password-one", [3; 12]);
    assert!(routes.session_for(c, &moved).is_some());
    assert_eq!(peers(&routes, "one"), [a, c]);
    // What is remembered stays bounded.
    for n in 0..MAX_SEEN_REQUESTS as u32 + 10 {
        let mut id = [0u8; 12];
        id[..4].copy_from_slice(&n.to_be_bytes());
        let m = signed_request_with_id(&[to_one], "password-one", id);
        assert!(routes.session_for(a, &m).is_some());
    }
    assert_eq!(routes.sessions["one"].seen.len(), MAX_SEEN_REQUESTS);
}

/// A viewer whose address changes more than [`MAX_PEER_ADDRS`] times is still routed
/// at its newest: the oldest address is forgotten (and goes nowhere any more), not the
/// new one refused; an address it keeps using stays. An unsigned request from a new
/// address still adds none and pushes none out.
#[test]
fn a_full_address_list_forgets_its_oldest() {
    let mut routes = Routes::default();
    let (tx, _rx) = sync_channel(64);
    assert!(routes.add("one", "password-one", tx));
    let to_one = (STUN_USERNAME, &b"one:a"[..]);
    let at = |n: u16| -> SocketAddr { SocketAddr::new("10.1.0.1".parse().unwrap(), n) };
    let mut id = 0u32;
    let mut signed = || {
        id += 1;
        let mut t = [0u8; 12];
        t[..4].copy_from_slice(&id.to_be_bytes());
        signed_request_with_id(&[to_one], "password-one", t)
    };
    let n = MAX_PEER_ADDRS as u16;
    for p in 1..=n {
        assert!(routes.session_for(at(p), &signed()).is_some());
    }
    // The first one keeps being used: the newest now.
    assert!(routes.session_for(at(1), &signed()).is_some());
    // Unsigned from a new address: nothing added, nothing forgotten.
    assert!(
        routes
            .session_for(at(99), &binding_request(&[to_one]))
            .is_none()
    );
    assert_eq!(routes.sessions["one"].peers.len(), MAX_PEER_ADDRS);
    assert!(routes.by_peer.contains_key(&at(2)));
    // The ninth: routed, and the one longest unused (2) forgotten.
    assert!(routes.session_for(at(n + 1), &signed()).is_some());
    let peers = routes.sessions["one"].peers.clone();
    assert_eq!(peers.len(), MAX_PEER_ADDRS);
    assert!(peers.contains(&at(n + 1)) && peers.contains(&at(1)));
    assert!(!peers.contains(&at(2)));
    assert!(!routes.by_peer.contains_key(&at(2)));
    assert!(routes.session_for(at(2), b"\x16one").is_none(), "forgotten");
    // Its datagrams from the new address go to it.
    assert!(routes.session_for(at(n + 1), b"\x16one").is_some());
    // More: still bounded, each newest routed.
    for p in n + 2..n + 20 {
        assert!(routes.session_for(at(p), &signed()).is_some());
        assert!(routes.session_for(at(p), b"\x16one").is_some());
    }
    assert_eq!(routes.sessions["one"].peers.len(), MAX_PEER_ADDRS);
    assert_eq!(routes.by_peer.len(), MAX_PEER_ADDRS);
}

/// A STUN binding request names its session by the ufrag its username starts with
/// (found past other attributes and their padding); nothing else does.
#[test]
fn stun_requests_name_their_session() {
    let m = binding_request(&[
        (0x0024, &b"\x6e\x00\x1e\xff"[..]),
        (0x8029, &b"abc"[..]),
        (STUN_USERNAME, &b"Ab3x:browser1"[..]),
    ]);
    assert_eq!(stun_request_ufrag(&m), Some("Ab3x"));
    // A response (type 0x0101), DTLS, a request cut short: none.
    let mut response = m.clone();
    response[1] = 0x01;
    response[0] = 0x01;
    assert_eq!(stun_request_ufrag(&response), None);
    assert_eq!(stun_request_ufrag(&[22, 254, 253, 0, 0]), None);
    assert_eq!(stun_request_ufrag(&m[..m.len() - 4]), None);
    let sdp = "v=0\r\na=ice-ufrag:Ab3x\r\na=ice-pwd:secret\r\n";
    assert_eq!(sdp_ufrag(sdp), Some("Ab3x"));
}

/// Sessions share one socket (one media port, however many listen): each gets its
/// viewer's STUN request by its ufrag, then that viewer's other datagrams by its
/// address; a viewer's datagram before its STUN request, or after its session ended,
/// goes nowhere, and the other session goes on.
#[test]
fn sessions_share_one_socket() {
    let all = Mutex::default();
    let stop = Arc::new(AtomicBool::new(false));
    let ip: IpAddr = "127.0.0.1".parse().unwrap();
    let udp = shared_udp(&all, &stop, ip).unwrap();
    let again = shared_udp(&all, &stop, ip).unwrap();
    assert!(Arc::ptr_eq(&udp, &again), "one socket");
    let to = udp.socket.local_addr().unwrap();
    let (tx1, rx1) = sync_channel(16);
    let (tx2, rx2) = sync_channel(16);
    assert!(udp.routes.lock_ok().add("one", "pwd-one", tx1));
    assert!(udp.routes.lock_ok().add("two", "pwd-two", tx2.clone()));
    assert!(
        !udp.routes.lock_ok().add("two", "pwd-two", tx2),
        "a ufrag once"
    );
    let a = UdpSocket::bind("127.0.0.1:0").unwrap();
    let b = UdpSocket::bind("127.0.0.1:0").unwrap();
    let got = |rx: &Receiver<Wake>| match rx.recv_timeout(Duration::from_secs(2)) {
        Ok(Wake::Datagram { source, data }) => Some((source, data)),
        _ => None,
    };
    a.send_to(b"\x16early", to).unwrap();
    let one = signed_request(&[(STUN_USERNAME, &b"one:a"[..])], "pwd-one");
    let two = signed_request(&[(STUN_USERNAME, &b"two:b"[..])], "pwd-two");
    a.send_to(&one, to).unwrap();
    b.send_to(&two, to).unwrap();
    let (from, d) = got(&rx1).expect("the STUN request");
    assert_eq!(
        (from, stun_request_ufrag(&d)),
        (a.local_addr().unwrap(), Some("one"))
    );
    let (from, d) = got(&rx2).expect("the STUN request");
    assert_eq!(
        (from, stun_request_ufrag(&d)),
        (b.local_addr().unwrap(), Some("two"))
    );
    a.send_to(b"\x16one", to).unwrap();
    b.send_to(b"\x16two", to).unwrap();
    assert_eq!(got(&rx1).expect("a's datagram").1, b"\x16one");
    assert_eq!(got(&rx2).expect("b's datagram").1, b"\x16two");
    // Session one ends: its viewer's datagrams go nowhere; two's still go to two.
    udp.routes.lock_ok().remove("one");
    a.send_to(b"\x16one", to).unwrap();
    b.send_to(b"\x16two", to).unwrap();
    assert_eq!(got(&rx2).expect("b's datagram").1, b"\x16two");
    assert!(rx1.try_recv().is_err());
    stop.store(true, Ordering::Relaxed);
}

/// One datagram larger than the reader takes, from anyone, ends nothing: the session still
/// gets its viewer's. (On Windows it is a receive error, which ended every session.)
#[test]
fn an_oversized_datagram_ends_no_session() {
    let all = Mutex::default();
    let stop = Arc::new(AtomicBool::new(false));
    let udp = shared_udp(&all, &stop, "127.0.0.1".parse().unwrap()).unwrap();
    let to = udp.socket.local_addr().unwrap();
    let (tx, rx) = sync_channel(16);
    assert!(udp.routes.lock_ok().add("one", "pwd-one", tx));
    let stranger = UdpSocket::bind("127.0.0.1:0").unwrap();
    stranger.send_to(&[0x16; 3000], to).unwrap();
    let viewer = UdpSocket::bind("127.0.0.1:0").unwrap();
    let hello = signed_request(&[(STUN_USERNAME, &b"one:a"[..])], "pwd-one");
    viewer.send_to(&hello, to).unwrap();
    match rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Wake::Datagram { source, .. }) => assert_eq!(source, viewer.local_addr().unwrap()),
        Ok(Wake::Failed(e)) => panic!("the session ended: {e}"),
        _ => panic!("nothing came"),
    }
    assert!(!udp.failed.load(Ordering::Relaxed));
    stop.store(true, Ordering::Relaxed);
}

/// What browsers are sent of a BT.601 source is BT.709's picture, as its video says: from
/// pictures, and from a source whose own H.264 would have been passed on.
#[test]
fn a_bt601_source_is_shown_as_bt709() {
    use idn_open_protocol::api::{Output, OutputConfig, PlanarFrame, Publisher, PublisherConfig};
    use idn_open_protocol::codec::{CodecOutput, CodecPolicy, DecoderFactory as _};
    use idn_open_protocol::color::{ColorConfig, Matrix};
    use idn_open_protocol::shq::{Fourcc, Plane};
    let ff = Arc::new(Ffmpeg::probe());
    if !ff.encoders().iter().any(|e| e.0 == Codec::H264) && ff.cpu_h264().is_none() {
        idn_common::testing::skip("ffmpeg", "no H.264 encoder here");
        return;
    }
    // BT.601's red.
    let (w, h) = (320, 180);
    let plane = |width: usize, v: u8| Plane {
        width,
        height: h,
        data: vec![v; width * h],
    };
    let planes = Arc::new(vec![plane(w, 81), plane(w / 2, 90), plane(w / 2, 240)]);
    let p = Publisher::new(PublisherConfig {
        mdns: Some(false),
        link: Some(idn_open_protocol::link::LinkConfig::ephemeral()),
        ..Default::default()
    })
    .unwrap();
    for own_video in [false, true] {
        let out = Output::new(
            &p,
            OutputConfig {
                frame_rate: (25, 1),
                color: ColorConfig {
                    matrix: Matrix::Bt601,
                    ..Default::default()
                },
                codec: own_video.then(|| CodecOutput {
                    policy: CodecPolicy::Force,
                    ..CodecOutput::new(ff.clone())
                }),
                ..OutputConfig::new("Red")
            },
        )
        .unwrap();
        let st = State {
            cfg: ViewerConfig::default(),
            ff: ff.clone(),
            feeds: Default::default(),
            sessions: Default::default(),
            browser: None,
            kept_out: Mutex::default(),
            gate: None,
            drops: Mutex::default(),
            stop: Arc::default(),
            udp: Mutex::default(),
        };
        let (tx, rx) = sync_channel(64);
        let f = Feed {
            viewers: Mutex::new(vec![tx]),
            keyframe: AtomicBool::new(true),
            stop: AtomicBool::new(false),
            last_viewer: Mutex::new(Instant::now()),
            by: PEER,
        };
        let mut lumas = Vec::new();
        std::thread::scope(|s| {
            let name = format!("127.0.0.1:{}", out.port());
            let (st, f) = (&st, &f);
            let feed = s.spawn(move || run_feed(st, &name, f));
            let mut d = ff.open(Codec::H264).unwrap();
            let end = Instant::now() + Duration::from_secs(10);
            let mut n = 0;
            while lumas.len() < 10 && Instant::now() < end {
                let _ = out.send_planes(PlanarFrame {
                    layout: Fourcc::Shq2,
                    width: w,
                    height: h,
                    planes: planes.clone(),
                    timestamp: None,
                    timecode: None,
                    audio: None,
                    coded: None,
                });
                std::thread::sleep(Duration::from_millis(40));
                while let Ok(m) = rx.try_recv() {
                    let Wake::Media(Media::Video { data, .. }) = m else {
                        continue;
                    };
                    // (The first is a keyframe: a decoder skips what comes before one.)
                    n += 1;
                    for got in [d.decode(&data, n == 1, n), d.poll()] {
                        if let Ok(Some(got)) = got {
                            let y = &got.planes[0];
                            lumas.push(y.data[y.height / 2 * y.width + y.width / 2]);
                        }
                    }
                }
            }
            f.stop.store(true, Ordering::Relaxed);
            feed.join().unwrap().unwrap();
        });
        assert!(lumas.len() >= 10, "own video {own_video}: {lumas:?}");
        assert!(
            lumas.iter().all(|y| y.abs_diff(63) <= 4),
            "own video {own_video}: BT.601's red is 81: {lumas:?}"
        );
    }
}

/// Which of a source's own H.264 goes on to browsers as it came: BT.709 SDR's, said or
/// not said.
#[test]
fn only_plain_colours_pass_through() {
    assert!(plain_colour(None));
    assert!(plain_colour(Some("<idn_clock id=\"x\"/>")));
    for m in [
        r#"<ndi_color_info primaries="bt_709" transfer="bt_709" matrix="bt_601"/>"#,
        r#"<ndi_color_info primaries="bt_2020" transfer="bt_2100_pq" matrix="bt_2020"/>"#,
    ] {
        assert!(!plain_colour(Some(m)), "{m}");
    }
}
