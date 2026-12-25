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

/// A remote end reaches the gateway through a hand-off (idn-node.md §N.14.2), both sides see the link,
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
    s.offers.lock_ok().insert(
        "A (b)".into(),
        Offer {
            output: Arc::new(output),
            to: None,
            direct: None,
            direct_failed: Default::default(),
            tally: (false, false),
            subscribed: true,
            unused_since: None,
            retry_at: None,
            receiving: Default::default(),
        },
    );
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
