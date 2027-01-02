use super::feed::{KEPT_OUT, feed_in, plain_colour, run_feed};
use super::http::{cross_origin_path, page_url, percent_decode, with_cors};
use super::session::{REPORT_EVERY, may_report, take_place};
use super::*;
use idn_open_protocol::codec::Codec;
use idn_web::{Request, Response};
use std::sync::mpsc::sync_channel;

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
                    own_clock: false,
                    audio: None,
                    coded: None,
                    color: None,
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
