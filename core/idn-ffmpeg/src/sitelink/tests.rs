use super::*;

/// An AAC frame crosses as it came (`C`): config, frame and its counts back as sent; a
/// message cut short is no frame.
#[test]
fn aac_crosses_as_it_came() {
    let c = idn_open_protocol::codec::CodedAudio {
        data: vec![0x21, 0x10, 0x05, 0xff],
        config: vec![0x11, 0x90],
        samples: 1024,
        channels: 2,
        sample_rate: 48_000,
    };
    let m = aac_message(&c);
    let back = parse_aac(&m).unwrap();
    assert_eq!(
        (
            back.data,
            back.config,
            back.samples,
            back.channels,
            back.sample_rate
        ),
        (c.data.clone(), c.config.clone(), 1024, 2, 48_000)
    );
    assert!(parse_aac(&m[..16]).is_none() || m.len() <= 16);
    assert!(parse_aac(&m[..10]).is_none());
}

#[test]
fn messages_round_trip() {
    let m = video_message(
        Codec::Hevc,
        true,
        (1920, 1080),
        (30000, 1001),
        1234,
        b"sps",
        b"frame",
    );
    let v = parse_video(&m).unwrap();
    assert_eq!(
        (v.codec, v.keyframe, v.fps, v.pts, v.extra, v.data),
        (
            Codec::Hevc,
            true,
            (30000, 1001),
            1234,
            &b"sps"[..],
            &b"frame"[..]
        )
    );
    let a = parse_audio(&audio_message(
        48000,
        &[vec![0.5, -1.0, 0.0], vec![0.25, 1.0, -0.125]],
    ))
    .unwrap();
    assert_eq!(a.sample_rate, 48000);
    for (got, want) in a
        .channels
        .iter()
        .flat_map(|c| c.to_vec())
        .collect::<Vec<f32>>()
        .iter()
        .zip([0.5, -1.0, 0.0, 0.25, 1.0, -0.125])
    {
        assert!((got - want).abs() < 1e-6, "{got} vs {want}");
    }
}

fn no_site() -> SecureConfig {
    SecureConfig {
        key: None,
        site: None,
        require: false,
        sticky: Default::default(),
        input_scope: None,
    }
}

fn found(name: &str, port: u16, groups: &[&str]) -> idn_open_protocol::discovery::Source {
    idn_open_protocol::discovery::Source {
        name: name.into(),
        addr: Some("192.168.1.20".parse().unwrap()),
        port,
        host: String::new(),
        groups: groups.iter().map(|g| (*g).to_owned()).collect(),
        routing: false,
        listing_port: None,
        idn_ext: Vec::new(),
    }
}

/// A remote end on its own campus server looks on mDNS too, where its machine's programs
/// announce (a lab check: a sender there was never offered); with a server of the machine's
/// own, or none, one place only.
#[test]
fn a_remote_end_on_its_campus_server_looks_on_mdns_too() {
    let mut s = LinkSettings::new(no_site());
    assert_eq!(s.browser_configs().len(), 1);
    s.mdns_too = true;
    assert_eq!(s.browser_configs().len(), 1, "no server: mDNS once");
    s.discovery_server = Some("127.0.0.1:5959".into());
    let c = s.browser_configs();
    assert_eq!(c.len(), 2);
    assert_eq!(c[0].discovery_server.as_deref(), Some("127.0.0.1:5959"));
    assert_eq!(c[1].discovery_server, None);
    s.mdns_too = false;
    assert_eq!(s.browser_configs().len(), 1);
}

/// The catalogue takes a source found in both places once (where it was found first),
/// leaves out the far side's (whatever the case of its name), routing sources and other
/// groups.
#[test]
fn the_catalogue_takes_each_source_once() {
    let mut routing = found("RR (router)", 5003, &["public"]);
    routing.routing = true;
    let offered: HashSet<String> = ["NODEF (camf)".to_owned()].into();
    let ds = Some("127.0.0.1:5959".to_owned());
    let c = super::offers::catalogue_of(
        [
            (ds.clone(), found("RR (camr)", 5001, &["public"])),
            (None, found("rr (camr)", 5001, &["public"])),
            (ds.clone(), found("NodeF (camf)", 5002, &["public"])),
            (ds.clone(), routing),
            (None, found("RR (private)", 5004, &["crew"])),
        ],
        &offered,
        &["public".to_owned()],
    );
    assert_eq!(c.len(), 1, "{c:?}");
    let l = &c["RR (camr)"];
    assert_eq!(l.groups, vec!["public".to_owned()]);
    assert_eq!(l.at.as_deref(), Some("192.168.1.20:5001"));
    assert_eq!(l.server, ds);
}

/// A source found on mDNS alone is received from mDNS, one on the Discovery Server from
/// it: a remote end on its campus server looked for its machine's own sender (on mDNS)
/// on the campus server, and the far end got no pictures (a lab check).
#[test]
fn a_source_is_received_from_where_the_catalogue_found_it() {
    let ds = Some("127.0.0.1:5959".to_owned());
    let c = super::offers::catalogue_of(
        [
            (ds.clone(), found("RR (slides)", 5002, &["public"])),
            (None, found("RR (camr)", 5001, &["public"])),
        ],
        &HashSet::new(),
        &["public".to_owned()],
    );
    assert_eq!(
        c["RR (camr)"].server, None,
        "found on mDNS: looked for on mDNS"
    );
    assert_eq!(c["RR (slides)"].server, ds);
}

/// A remote end reaches the gateway through a hand-off (§N.14.2), both sides see the link,
/// and a hand-off with another token is refused.
#[test]
fn a_remote_end_reaches_the_gateway_through_a_hand_off() {
    let ff = Arc::new(Ffmpeg::probe());
    let mut s = LinkSettings::new(SecureConfig {
        key: None,
        site: None,
        require: false,
        sticky: Default::default(),
        input_scope: None,
    });
    s.campus_server = None;
    let g = Gateway::serve_local(
        "127.0.0.1:0".parse().unwrap(),
        "secret".into(),
        s.clone(),
        ff.clone(),
    )
    .unwrap();
    let at: SocketAddr = format!("127.0.0.1:{}", g.port()).parse().unwrap();
    let wrong = RemoteLink::connect_via(at, "guess".into(), s.clone(), ff.clone());
    let r = RemoteLink::connect_via(at, "secret".into(), s, ff);
    let until = Instant::now() + Duration::from_secs(10);
    while !(r.status().connected && g.status().len() == 1) {
        assert!(
            Instant::now() < until,
            "{:?} / {:?}",
            r.status(),
            g.status()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(g.status().len(), 1, "the wrong token's link was refused");
    assert!(!wrong.status().connected);
    r.close();
    let until = Instant::now() + Duration::from_secs(5);
    while !g.status().is_empty() {
        assert!(Instant::now() < until, "the gateway saw the link end");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A source that never opens the link's encoder (sound alone, NDI|HX as it came)
/// reserves what it sends, a quarter more, not the first 8 Mbit/s for good: five
/// sound-only sources leave room for a camera on a 40 Mbit/s link.
#[test]
fn a_source_without_the_encoder_reserves_what_it_sends() {
    let two_s = Duration::from_secs(2);
    // PCM, stereo 48 kHz: about 2.3 Mbit/s.
    let pcm = rate::carried_reserve(2_304_000 * 2 / 8, two_s);
    assert_eq!(pcm, 2_880_000);
    assert!(5 * pcm + FIRST_RESERVE.min(MIN_VIDEO * 2) <= 40_000_000);
    // An NDI|HX source at 20 Mbit/s counts as 25, not 8.
    assert_eq!(rate::carried_reserve(20_000_000 * 2 / 8, two_s), 25_000_000);
    // Nothing sent: the floor.
    assert_eq!(rate::carried_reserve(0, two_s), MIN_CARRIED);
}

/// A camera's reservation counts its sound beside its pictures: the pictures get what is
/// left after it (the sound was left out once the encoder opened).
#[test]
fn a_video_source_reserves_its_sound_too() {
    let two_s = Duration::from_secs(2);
    let pcm = rate::beside_reserve(2_304_000 * 2 / 8, two_s);
    assert_eq!(pcm, 2_880_000);
    // Nothing beside the pictures: no floor added.
    assert_eq!(rate::beside_reserve(0, two_s), 0);
    // 40 Mbit/s, 30 taken by others: 10 left, the sound's share not the pictures'.
    let video = rate::video_share(20_000_000, 40_000_000, 30_000_000, pcm);
    assert_eq!(video, 10_000_000 - pcm);
    // At least the floor, however full.
    assert_eq!(
        rate::video_share(20_000_000, 40_000_000, 39_000_000, pcm),
        MIN_VIDEO
    );
}

/// A `want` is read as the viewer writes it, its answer written as the viewer reads it,
/// and a thinned source says the lower picture rate.
#[test]
fn a_want_is_taken_and_answered() {
    use idn_open_protocol::link::site_media::Control;
    let said = serde_json::to_value(Control::Want {
        source: "A (b)".into(),
        size: Some((1920, 1080)),
        every: Some(2),
    })
    .unwrap();
    assert_eq!(want_of(&said), (Some((1920, 1080)), Some(2)));
    // Nothing in it: the source as it is. Half a size, or one in one: not taken.
    assert_eq!(
        want_of(&json!({"t": "want", "source": "A (b)"})),
        (None, None)
    );
    assert_eq!(
        want_of(&json!({"t": "want", "size": [1280], "every": 1})),
        (None, None)
    );
    assert_eq!(
        want_of(&json!({"t": "want", "size": [2, 2], "every": 100000})),
        (Some((16, 16)), Some(600))
    );
    let read = |v: Value| serde_json::from_value::<Control>(v).unwrap();
    assert_eq!(
        read(media::serving("A (b)", (Some((1280, 720)), Some(2)), false)),
        Control::Serving {
            source: "A (b)".into(),
            size: Some((1280, 720)),
            every: Some(2),
            fixed: false
        }
    );
    // A source that crosses as it came: nothing of the wish is done.
    assert_eq!(
        read(media::serving("A (b)", (Some((1280, 720)), Some(2)), true)),
        Control::Serving {
            source: "A (b)".into(),
            size: None,
            every: None,
            fixed: true
        }
    );
    assert_eq!(media::thinned((60000, 1001), Some(2)), (60000, 2002));
    assert_eq!(media::thinned((30, 1), None), (30, 1));
}

/// A decoder that can't be opened is tried again after a while, not for each packet, and
/// said once; another codec is tried at once.
#[test]
fn a_missing_decoder_is_not_tried_for_every_packet() {
    let mut no = media::NoDecoder::<Codec>::default();
    let t = Instant::now();
    assert!(!no.waits(&Codec::Hevc, t) && !no.opened());
    assert!(no.failed(Codec::Hevc, t), "the first time");
    assert!(no.waits(&Codec::Hevc, t + Duration::from_millis(16)));
    assert!(!no.waits(&Codec::H264, t), "another codec: at once");
    let again = t + REFUSED_RETRY;
    assert!(!no.waits(&Codec::Hevc, again));
    assert!(!no.failed(Codec::Hevc, again), "said already");
    assert!(no.waits(&Codec::Hevc, again + Duration::from_secs(1)));
    assert!(no.opened() && !no.opened());
    assert!(!no.waits(&Codec::Hevc, again));
}

/// What waits for a source has a limit, in messages and in bytes: the oldest go, counted; of
/// the tallies only the newest is kept, and it stays.
#[test]
fn what_waits_for_a_source_has_a_limit() {
    let meta = |n: usize| Back::Meta(n.to_string());
    let mut w = Waiting::default();
    assert_eq!(w.push(Back::Tally(true, false)), 0);
    assert_eq!(w.push(Back::Tally(false, true)), 0);
    let dropped: u64 = (0..BACK_MOST + 9).map(|n| w.push(meta(n))).sum();
    assert_eq!(dropped, 10);
    let all = w.take();
    assert_eq!(all.len(), BACK_MOST);
    assert_eq!(all[0], Back::Tally(false, true));
    assert_eq!(all[1], meta(10), "the oldest went");
    assert_eq!(all.back(), Some(&meta(BACK_MOST + 8)));
    assert!(w.take().is_empty());
    // Big ones by their bytes; one alone is kept.
    let big = || Back::Meta("x".repeat(BACK_BYTES / 2 + 1));
    assert_eq!((w.push(big()), w.push(big()), w.push(big())), (0, 1, 1));
    assert_eq!(w.take().len(), 1);
    assert_eq!(w.push(Back::Meta("x".repeat(BACK_BYTES + 1))), 0);
}

/// A `refused` for a source sent across (the far end can't decode it) reaches the status
/// and leaves the source sent; it is gone once the source is no longer asked for, or not
/// said again.
#[test]
fn a_refused_source_is_in_the_status() {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let at = l.local_addr().unwrap();
    let near = std::net::TcpStream::connect(at).unwrap();
    let _far = l.accept().unwrap();
    let conn = SiteConn::over_tcp(near, true, "FAR".into(), String::new(), at).unwrap();
    let s = Arc::new(Session::new(
        conn,
        Arc::new(LinkSettings::new(no_site())),
        Arc::new(Ffmpeg::probe()),
    ));
    let sub = Sub {
        stop: Default::default(),
        reserved: Default::default(),
        keyframe: Default::default(),
        back: Default::default(),
        want: Default::default(),
    };
    let stop = sub.stop.clone();
    s.subs.lock_ok().insert("A (b)".into(), sub);
    let why = "no hevc decoder here";
    // One of the same name offered here, asked of the far side.
    let p = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let output = Output::new(&p, OutputConfig::new("b")).unwrap();
    let output = FarOutput {
        output,
        _name: OfferedName::hold("A (b)"),
    };
    let mut offer = Offer::new(output, vec!["public".into()], None);
    offer.subscribed = true;
    s.offers.lock_ok().insert("A (b)".into(), offer);
    let asked = |s: &Session| {
        let offers = s.offers.lock_ok();
        let o = &offers["A (b)"];
        (o.subscribed, o.retry_at.is_some())
    };
    s.control(&json!({"t": "refused", "source": "A (b)", "why": why, "cant_decode": true}));
    assert_eq!(asked(&s), (true, false), "the other way's");
    let st = s.status();
    assert_eq!(st.refused, vec![("A (b)".to_owned(), why.to_owned())]);
    assert_eq!(
        st.to_json()["refused"],
        json!([{"source": "A (b)", "why": why}])
    );
    assert_eq!(st.sending, vec!["A (b)".to_owned()]);
    assert!(!stop.load(Ordering::Relaxed), "its sound goes on");
    // Received while either of its streams (its video, its sound) comes in.
    let stream = |s: &Session| Receiving::new(&s.offers.lock_ok()["A (b)"].receiving);
    let (video, sound) = (stream(&s), stream(&s));
    drop(sound);
    assert_eq!(s.status().receiving, vec!["A (b)".to_owned()]);
    drop(video);
    assert!(s.status().receiving.is_empty());
    // The far side won't send its own: asked again later, ours goes on.
    s.control(&json!({"t": "refused", "source": "A (b)", "why": "the link is full"}));
    assert_eq!(asked(&s), (false, true));
    assert!(!stop.load(Ordering::Relaxed));
    assert_eq!(s.status().sending, vec!["A (b)".to_owned()]);
    s.control(&json!({"t": "unsubscribe", "source": "A (b)"}));
    assert!(s.status().refused.is_empty());

    let (mut r, t) = (Refusals::default(), Instant::now());
    assert!(r.said("A (b)", why, t));
    assert!(!r.said("A (b)", why, t + REFUSED_RETRY), "no news");
    assert_eq!(r.at(t + REFUSED_KEPT).len(), 1, "said again since");
    assert!(r.at(t + REFUSED_RETRY + REFUSED_KEPT).is_empty());
}

/// Stand-in decoders, by an access unit's first byte: `b` fails everywhere, `g` on the GPU
/// only; the rest decode.
#[derive(Default)]
struct Decoders {
    /// The GPU's errors come with the unit after (a picture converted on another thread).
    late: bool,
    /// The GPU's goes on in software by itself, and says so.
    refuses: bool,
    opened: Mutex<Vec<&'static str>>,
}

struct StandIn {
    gpu: bool,
    late: bool,
    owed: bool,
    refuses: bool,
}

impl VideoDecoder for StandIn {
    fn decode(
        &mut self,
        data: &[u8],
        _keyframe: bool,
        pts: i64,
    ) -> io::Result<Option<idn_open_protocol::codec::Decoded>> {
        if std::mem::take(&mut self.owed) {
            return Err(io::Error::other("no such format"));
        }
        if data[0] == b'b' || (self.gpu && data[0] == b'g') {
            if self.late {
                self.owed = true;
                return Ok(None);
            }
            return Err(io::Error::other("no such format"));
        }
        Ok(Some(idn_open_protocol::codec::Decoded {
            width: 2,
            height: 2,
            planes: Vec::new(),
            full_range: None,
            matrix: None,
            pts: Some(pts),
        }))
    }

    fn gpu_refused(&self) -> bool {
        self.refuses
    }
}

impl DecoderFactory for Decoders {
    fn codecs(&self) -> Vec<Codec> {
        vec![Codec::H264]
    }

    fn open(&self, _: Codec) -> io::Result<Box<dyn VideoDecoder>> {
        self.opened.lock_ok().push("gpu");
        Ok(Box::new(StandIn {
            gpu: true,
            late: self.late,
            owed: false,
            refuses: self.refuses,
        }))
    }

    fn open_software(&self, _: Codec) -> io::Result<Box<dyn VideoDecoder>> {
        self.opened.lock_ok().push("software");
        Ok(Box::new(StandIn {
            gpu: false,
            late: false,
            owed: false,
            refuses: false,
        }))
    }
}

fn unit(data: &[u8], keyframe: bool) -> idn_open_protocol::link::site_media::VideoMsg<'_> {
    idn_open_protocol::link::site_media::VideoMsg {
        codec: Codec::H264,
        keyframe,
        width: 2,
        height: 2,
        fps: (30, 1),
        pts: 0,
        extra: &[],
        data,
    }
}

/// A far source's video the GPU fails goes to software at its third keyframe, that keyframe
/// shown, with one line about it; until then nothing but a keyframe goes to a decoder.
#[test]
fn a_far_video_the_gpu_cant_decode_moves_to_software() {
    let (ff, now) = (Decoders::default(), Instant::now());
    let mut far = video::FarVideo::default();
    for _ in 0..2 {
        let got = far.unit(&ff, &unit(b"g", true), now);
        assert!(got.fed && got.pictures.is_empty());
        assert_eq!(got.errors, 1);
        assert_eq!(got.said.last(), Some(&video::Said::Keyframe));
        let got = far.unit(&ff, &unit(b"g", false), now);
        assert!(!got.fed && got.said.is_empty(), "waits for a keyframe");
    }
    let got = far.unit(&ff, &unit(b"g", true), now);
    assert_eq!(got.pictures.len(), 1, "that keyframe, decoded");
    let line = "h264 decoder: the GPU can't decode this video (no such format); software from \
                here on";
    assert_eq!(got.said, [video::Said::Log(line.into())]);
    let got = far.unit(&ff, &unit(b"g", false), now);
    assert!(got.pictures.len() == 1 && got.said.is_empty());
    assert_eq!(*ff.opened.lock_ok(), ["gpu", "gpu", "gpu", "software"]);
    // Opened again after a damaged picture: software at once.
    assert_eq!(far.unit(&ff, &unit(b"b", false), now).errors, 1);
    assert_eq!(far.unit(&ff, &unit(b"g", true), now).pictures.len(), 1);
    assert_eq!(ff.opened.lock_ok().last(), Some(&"software"));
}

/// The same where each error comes with the unit after its own.
#[test]
fn a_far_video_whose_errors_come_late_moves_to_software() {
    let ff = Decoders {
        late: true,
        ..Default::default()
    };
    let mut far = video::FarVideo::default();
    let shown: Vec<usize> = (0..7)
        .map(|_| {
            let got = far.unit(&ff, &unit(b"g", true), Instant::now());
            got.pictures.len()
        })
        .collect();
    assert_eq!(shown, [0, 0, 0, 0, 0, 1, 1]);
    assert_eq!(*ff.opened.lock_ok(), ["gpu", "gpu", "gpu", "software"]);
}

/// Damaged keyframes with a picture between them leave the video on the GPU; a decoder that
/// left it by itself is followed by software's.
#[test]
fn a_far_video_leaves_the_gpu_only_for_a_reason() {
    let (ff, now) = (Decoders::default(), Instant::now());
    let mut far = video::FarVideo::default();
    for _ in 0..4 {
        far.unit(&ff, &unit(b"b", true), now);
        far.unit(&ff, &unit(b"b", true), now);
        assert_eq!(far.unit(&ff, &unit(b"k", true), now).pictures.len(), 1);
    }
    assert!(ff.opened.lock_ok().iter().all(|o| *o == "gpu"));

    let ff = Decoders {
        refuses: true,
        ..Default::default()
    };
    let mut far = video::FarVideo::default();
    assert_eq!(far.unit(&ff, &unit(b"k", true), now).pictures.len(), 1);
    assert_eq!(far.unit(&ff, &unit(b"b", true), now).errors, 1);
    assert_eq!(far.unit(&ff, &unit(b"k", true), now).pictures.len(), 1);
    assert_eq!(*ff.opened.lock_ok(), ["gpu", "software"]);
}

/// A far video nothing decodes is said once, then only counted, with no keyframe asked for;
/// it stays in the status until a picture comes out.
#[test]
fn a_far_video_nothing_decodes_is_said_once() {
    let (ff, t) = (Decoders::default(), Instant::now());
    let mut far = video::FarVideo::default();
    let mut errors = 0;
    for _ in 0..4 {
        let got = far.unit(&ff, &unit(b"b", true), t);
        assert_eq!(got.said.last(), Some(&video::Said::Keyframe));
        errors += got.errors;
    }
    let cant = |first| video::Said::Cant {
        why: "h264 2x2: this video can't be decoded here (no such format)".into(),
        first,
    };
    let got = far.unit(&ff, &unit(b"b", true), t);
    assert_eq!(got.said, [cant(true)]);
    errors += got.errors;
    for _ in 0..3 {
        let got = far.unit(&ff, &unit(b"b", true), t);
        assert!(got.said.is_empty());
        errors += got.errors;
    }
    // (The third keyframe failed on the GPU and in software.)
    assert_eq!(errors, 9);
    let got = far.unit(&ff, &unit(b"b", true), t + REFUSED_RETRY);
    assert_eq!(got.said, [cant(false)], "for the status, not the log");
    assert_eq!(
        *ff.opened.lock_ok(),
        ["gpu", "gpu", "gpu", "software", "software", "software"]
    );
    let got = far.unit(&ff, &unit(b"k", true), t + REFUSED_RETRY);
    assert_eq!(got.pictures.len(), 1);
    assert_eq!(got.said, [video::Said::Over]);
}

/// A session on a loopback connection, and the far end of it.
fn session(settings: LinkSettings) -> (Arc<Session>, SiteConn) {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let at = l.local_addr().unwrap();
    let near = std::net::TcpStream::connect(at).unwrap();
    let (far, from) = l.accept().unwrap();
    let conn = SiteConn::over_tcp(near, true, "FAR".into(), String::new(), at).unwrap();
    let far = SiteConn::over_tcp(far, false, "NEAR".into(), String::new(), from).unwrap();
    let s = Session::new(conn, Arc::new(settings), Arc::new(Ffmpeg::probe()));
    (Arc::new(s), far)
}

/// Settings whose Discovery Server answers nothing: nothing is announced on the network.
fn quiet() -> LinkSettings {
    LinkSettings {
        discovery_server: Some("127.0.0.1:1".into()),
        ..LinkSettings::new(no_site())
    }
}

/// A far side's endless catalogue is offered here up to the limit, those offered already
/// first; names of any length and one name twice aren't taken; the hosts it no longer names
/// leave no publisher.
#[test]
fn a_far_side_offers_only_so_many_sources() {
    let source = |host: &str, n: usize| json!({"name": format!("{host} (cam {n})")});
    let long = json!({"name": format!("BOX ({})", "x".repeat(300))});
    let twice = [source("BOX", 1), long, source("box", 1)];
    let (list, left) = super::offers::taken(&twice, |_| false, 64);
    assert_eq!((list.len(), left), (1, 2));

    let (s, _far) = session(LinkSettings {
        sources_most: 4,
        ..quiet()
    });
    s.offer((0..1000).map(|n| source("ENDLESS", n)).collect());
    assert_eq!(s.offers.lock_ok().len(), 4);
    assert_eq!(s.far.lock_ok().left_out, 996);
    let mut had: Vec<String> = s.offers.lock_ok().keys().cloned().collect();
    // In another order: the same ones stay.
    s.offer((0..1000).rev().map(|n| source("ENDLESS", n)).collect());
    let mut has: Vec<String> = s.offers.lock_ok().keys().cloned().collect();
    had.sort();
    has.sort();
    assert_eq!(had, has);
    // Another host each time: one publisher.
    for n in 0..3 {
        s.offer(vec![source(&format!("HOST{n}"), 1)]);
    }
    assert_eq!(s.publishers.lock_ok().len(), 1);
}

/// A name a source found here has is known, whatever its case; not one offered here for a
/// far side.
#[test]
fn names_of_sources_here_are_known() {
    let offered: HashSet<String> = ["FAR (cam)".to_owned()].into();
    let here = super::offers::names_here(
        [
            found("Stage (Cam)", 5001, &["public"]),
            found("Far (cam)", 5002, &["public"]),
        ],
        &offered,
    );
    assert_eq!(here, HashSet::from(["stage (cam)".to_owned()]));
}

/// A source that goes away while watched is unsubscribed and its streams end; its name is
/// held until its old output is gone, and only then is the source, back again, offered anew
/// and asked for anew.
#[test]
fn a_source_that_goes_away_while_watched_leaves_nothing_behind() {
    let (s, far) = session(quiet());
    let name = "GONEBOX (cam)";
    let told = std::thread::spawn(move || {
        let (_send, mut recv) = far.accept_bi().unwrap();
        let m = recv.recv().unwrap().unwrap();
        (serde_json::from_slice::<Value>(&m).unwrap(), far)
    });
    *s.ctl.lock_ok() = Some(s.conn.open_bi().unwrap().0);
    let list = |addr: &str, group: &str| {
        s.offer(vec![json!({"name": name, "groups": [group], "addr": addr})]);
    };
    list("192.0.2.1:5961", "public");
    // Watched: a stream of it comes in.
    let (stream, gone) = {
        let mut offers = s.offers.lock_ok();
        let o = offers.get_mut(name).unwrap();
        o.subscribed = true;
        (o.output.clone(), o.gone.clone())
    };
    s.offer(Vec::new());
    let (m, _far) = told.join().unwrap();
    assert_eq!(m, json!({"t": "unsubscribe", "source": name}));
    assert!(gone.load(Ordering::Relaxed), "its streams end");
    assert!(offered_names().contains(name), "its output is there still");
    // Back before the old output is gone: waited for.
    list("192.0.2.1:5961", "public");
    assert!(s.offers.lock_ok().is_empty());
    drop(stream);
    s.take_offers(&mut s.far.lock_ok());
    assert!(!s.offers.lock_ok()[name].subscribed);
    // At another address: the same output, looked for there.
    let was = Arc::downgrade(&s.offers.lock_ok()[name].output);
    s.offers.lock_ok()[name].direct_failed.lock_ok().at = Some(Instant::now());
    list("192.0.2.1:5962", "public");
    {
        let offers = s.offers.lock_ok();
        let o = &offers[name];
        assert!(was.ptr_eq(&Arc::downgrade(&o.output)));
        assert_eq!(o.to, Some("192.0.2.1:5962".parse().unwrap()));
        assert!(o.direct_failed.lock_ok().at.is_none());
    }
    // In other groups: made anew.
    list("192.0.2.1:5962", "stage");
    assert!(was.upgrade().is_none());
    assert_eq!(s.offers.lock_ok()[name].groups, ["stage"]);
}

/// Two links may offer one name for a moment: it is held until the last output goes, and a
/// little longer.
#[test]
fn an_offered_name_is_held_until_its_last_output_goes() {
    let name = "HELDBOX (cam)";
    let (a, b) = (OfferedName::hold(name), OfferedName::hold(name));
    drop(a);
    assert_eq!(offered_here().lock_ok()[name].outputs, 1);
    drop(b);
    assert!(offered_names().contains(name), "just gone");
    let Some(long_ago) = Instant::now().checked_sub(NAME_KEPT) else {
        return;
    };
    offered_here().lock_ok().get_mut(name).unwrap().left = long_ago;
    assert!(!offered_names().contains(name));
}

/// A source asked for while it is still sent is sent anew.
#[test]
fn a_second_subscription_takes_the_firsts_place() {
    let (s, _far) = session(quiet());
    let name = "TWICEBOX (cam)";
    s.catalogue.lock_ok().insert(
        name.into(),
        Listed {
            groups: vec!["public".into()],
            at: None,
            server: quiet().discovery_server,
        },
    );
    s.subscribe(name);
    let first = s.subs.lock_ok()[name].stop.clone();
    s.subscribe(name);
    assert!(first.load(Ordering::Relaxed));
    assert!(!Arc::ptr_eq(&s.subs.lock_ok()[name].stop, &first));
    s.stop.store(true, Ordering::Relaxed);
}

/// A direct feed is tried again after a while, also beside the link's copy, but not for a
/// source the link carries as it is; and another source at its address isn't taken for it.
#[test]
fn a_direct_feed_is_tried_again() {
    let t = Instant::now();
    let mut f = direct::Failed::default();
    assert!(f.over(false, t) && f.over(true, t));
    f.at = Some(t);
    let later = t + Duration::from_secs(301);
    assert!(!f.over(true, t + Duration::from_secs(299)));
    assert!(f.over(true, later));
    f.coded = true;
    assert!(!f.over(true, later) && f.over(false, later));

    let xml = r#"<ndi_identify name="A (cam 2)"/>"#;
    assert_eq!(
        direct::is_another(xml, "A (cam)").as_deref(),
        Some("A (cam 2)")
    );
    assert_eq!(direct::is_another(xml, "a (cam 2)"), None);
    assert_eq!(direct::is_another("<ndi_version/>", "A (cam)"), None);
}

/// A campus Discovery Server whose port is held at the start is in the status, and runs
/// once the port is free.
#[test]
fn a_campus_server_waits_for_its_port() {
    let held = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
    let port = held.local_addr().unwrap().port();
    // (Nothing is at `via`: the link itself stays away.)
    let via: SocketAddr = "127.0.0.1:1".parse().unwrap();
    let s = LinkSettings {
        campus_server: Some(port),
        ..LinkSettings::new(no_site())
    };
    let r = RemoteLink::connect_via(via, "t".into(), s, Arc::new(Ffmpeg::probe()));
    assert!(r.status().note.contains("campus Discovery Server"));
    drop(held);
    let until = Instant::now() + Duration::from_secs(20);
    while r.status().note.contains("campus Discovery Server") {
        assert!(Instant::now() < until, "{:?}", r.status());
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(std::net::TcpStream::connect(("127.0.0.1", port)).is_ok());
}

/// The campus's trust relay to a site at the listener given back, with short waits, and a
/// function that relays one more connection to it: the peer's end, and what tells its end.
#[allow(clippy::type_complexity)]
fn trust_relay(
    first: Duration,
    known: Duration,
) -> (
    Arc<TrustRelay>,
    std::net::TcpListener,
    impl Fn() -> (std::net::TcpStream, std::sync::mpsc::Receiver<()>),
) {
    let site = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let relay = Arc::new(TrustRelay {
        first,
        known,
        ..TrustRelay::new(site.local_addr().unwrap(), "t".into(), no_site())
    });
    let r = relay.clone();
    let peer = move || {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let peer = std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        let (tcp, _) = l.accept().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let r = r.clone();
        std::thread::spawn(move || {
            let _ = r.carry(tcp, br#"<idn_trust version="2"/>"#);
            let _ = tx.send(());
        });
        (peer, rx)
    };
    (relay, site, peer)
}

/// The site's end of a relayed trust connection, its hand-off line and hello read.
fn trust_taken(site: &std::net::TcpListener) -> std::net::TcpStream {
    use idn_open_protocol::trust::proto;
    let (mut s, _) = site.accept().unwrap();
    let h = Handoff::read_from(&mut s, Duration::from_secs(10)).unwrap();
    assert_eq!(h.service, SITE_TRUST);
    s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    let hello = proto::recv(&mut s).unwrap().unwrap();
    assert_eq!(hello.name, "idn_trust");
    s
}

/// A campus peer that says the trust hello and then nothing gives its place back: once the
/// site closed its side, and without that after the time its first message has.
#[test]
fn a_silent_trust_peer_holds_no_place() {
    let long = Duration::from_secs(600);
    let (relay, site, peer) = trust_relay(long, long);
    let (_open, ended) = peer();
    let s = trust_taken(&site);
    assert_eq!(relay.unknown.held(), 1);
    drop(s);
    ended.recv_timeout(Duration::from_secs(20)).unwrap();
    assert_eq!(relay.unknown.held(), 0);

    let (relay, site, peer) = trust_relay(Duration::from_millis(200), long);
    let (_open, ended) = peer();
    // (The site keeps its side open.)
    let mut s = trust_taken(&site);
    assert_eq!(std::io::Read::read(&mut s, &mut [0u8; 16]).unwrap(), 0);
    drop(s);
    ended.recv_timeout(Duration::from_secs(20)).unwrap();
    assert_eq!(relay.unknown.held(), 0);
}

/// A machine that signed in goes on, silent or not, and counts no more among those not
/// known; what it sends arrives as sent.
#[test]
fn a_signed_in_machine_keeps_its_relayed_connection() {
    use idn_open_protocol::trust::proto;
    use std::io::{Read as _, Write as _};
    let (relay, site, peer) = trust_relay(Duration::from_secs(20), Duration::from_millis(300));
    let (mut p, ended) = peer();
    let mut s = trust_taken(&site);
    proto::send(&mut p, "<idn_starttls/>").unwrap();
    assert_eq!(proto::recv(&mut s).unwrap().unwrap().name, "idn_starttls");
    let mut b = [0u8; 4];
    p.write_all(b"abcd").unwrap();
    s.read_exact(&mut b).unwrap();
    assert_eq!(&b, b"abcd");
    let until = Instant::now() + Duration::from_secs(20);
    while relay.unknown.held() > 0 {
        assert!(Instant::now() < until, "known, its place given back");
        std::thread::sleep(Duration::from_millis(20));
    }
    p.write_all(b"efgh").unwrap();
    s.read_exact(&mut b).unwrap();
    assert_eq!(&b, b"efgh");
    s.write_all(b"ijkl").unwrap();
    p.read_exact(&mut b).unwrap();
    assert_eq!(&b, b"ijkl");
    assert!(ended.try_recv().is_err());
    drop(p);
    assert_eq!(s.read(&mut b).unwrap(), 0);
    drop(s);
    ended.recv_timeout(Duration::from_secs(20)).unwrap();
}

/// One address has a share of the places for machines not known yet, no more; another's are
/// left.
#[test]
fn one_address_cannot_take_every_trust_place() {
    let relay = TrustRelay::new("127.0.0.1:1".parse().unwrap(), "t".into(), no_site());
    let ip = |s: &str| s.parse::<IpAddr>().unwrap();
    let held: Vec<_> = (0..TRUST_UNKNOWN)
        .map_while(|_| relay.place(ip("192.0.2.1")))
        .collect();
    assert_eq!(held.len(), TRUST_UNKNOWN_EACH);
    assert!(relay.place(ip("192.0.2.2")).is_some());
    drop(held);
    assert!(relay.place(ip("192.0.2.1")).is_some());
}
