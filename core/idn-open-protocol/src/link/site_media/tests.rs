use super::*;
use std::net::SocketAddr;
use std::sync::mpsc;

/// A site link on a byte stream in memory: (the viewer's end, the serving end).
fn pair() -> (SiteConn, SiteConn) {
    let (a, b) = {
        let _g = crate::quic::runtime().enter();
        tokio::io::duplex(1 << 16)
    };
    let addr: SocketAddr = "127.0.0.1:1".parse().unwrap();
    (
        SiteConn::over(a, true, "site".into(), "g".into(), addr),
        SiteConn::over(b, false, "viewer".into(), "v".into(), addr),
    )
}

/// A stand-in for the gateway: its control stream's messages as they come, and its end.
struct Fake {
    conn: SiteConn,
    ctl: SiteSend,
    got: mpsc::Receiver<Control>,
}

impl Fake {
    fn on(conn: SiteConn) -> Fake {
        let (ctl, mut r) = conn.accept_bi().unwrap();
        let (tx, got) = mpsc::channel();
        std::thread::spawn(move || {
            while let Ok(Some(m)) = r.recv() {
                let c = serde_json::from_slice(&m).expect("a control message");
                if tx.send(c).is_err() {
                    break;
                }
            }
        });
        Fake { conn, ctl, got }
    }

    fn say(&mut self, c: &Control) {
        self.ctl.send(&serde_json::to_vec(c).unwrap()).unwrap();
    }

    fn heard(&self) -> Control {
        self.got
            .recv_timeout(Duration::from_secs(5))
            .expect("a message")
    }

    fn catalogue(&mut self, names: &[&str]) {
        let sources = names
            .iter()
            .map(|n| CatalogueEntry {
                name: (*n).into(),
                groups: vec!["public".into()],
                addr: None,
            })
            .collect();
        self.say(&Control::Catalogue { sources });
    }

    fn stream(&self, source: &str, kind: StreamKind) -> SiteSend {
        let mut s = self.conn.open_uni().unwrap();
        let h = StreamHeader {
            source: source.into(),
            kind,
        };
        s.send(&serde_json::to_vec(&h).unwrap()).unwrap();
        s
    }
}

fn event(v: &Viewer, f: impl Fn(&ViewerEvent) -> bool) -> ViewerEvent {
    let until = Instant::now() + Duration::from_secs(5);
    while Instant::now() < until {
        if let Some(e) = v.next(Duration::from_millis(100))
            && f(&e)
        {
            return e;
        }
    }
    panic!("no such event")
}

const CAM: &str = "STUDIO (Camera 1)";

/// The viewer says hello (no Opus, no AAC), asks for a source once the catalogue has it
/// (with a keyframe), hands on its pictures, sound and metadata, sends tally back, and
/// lets go when it no longer wants it.
#[test]
fn a_viewer_takes_a_source_from_the_catalogue() {
    let (near, far) = pair();
    let v = Viewer::start(near, 12.0).unwrap();
    let mut f = Fake::on(far);
    assert_eq!(
        f.heard(),
        Control::Hello {
            version: 1,
            limit_mbps: 12.0,
            opus: false,
            aac: false,
            want: false,
            times: false
        }
    );
    // Wanted before it is offered: asked for once it is.
    v.want(Some(CAM));
    f.catalogue(&[CAM, "STUDIO (Slides)"]);
    let ViewerEvent::Catalogue(c) = event(&v, |e| matches!(e, ViewerEvent::Catalogue(_))) else {
        unreachable!()
    };
    assert_eq!(c.len(), 2);
    assert_eq!(v.catalogue(), c);
    assert_eq!(f.heard(), Control::Subscribe { source: CAM.into() });
    assert_eq!(f.heard(), Control::Keyframe { source: CAM.into() });

    let mut video = f.stream(CAM, StreamKind::Video);
    let (sps, idr) = (b"\0\0\0\x01\x67sps", b"\0\0\0\x01\x65idr");
    video
        .send(&video_message(
            Codec::H264,
            true,
            (1280, 720),
            (30000, 1001),
            1000,
            sps,
            idr,
        ))
        .unwrap();
    video.send(&meta_message("<ptz/>")).unwrap();
    let mut audio = f.stream(CAM, StreamKind::Audio);
    audio
        .send(&audio_message(48_000, &[vec![0.5; 4], vec![-0.5; 4]]))
        .unwrap();

    // (Pictures and sound come on streams of their own: in either order.)
    let (mut p, mut xml, mut block) = (None, None, None);
    let until = Instant::now() + Duration::from_secs(5);
    while (p.is_none() || xml.is_none() || block.is_none()) && Instant::now() < until {
        match v.next(Duration::from_millis(100)) {
            Some(ViewerEvent::Video(x)) => p = Some(x),
            Some(ViewerEvent::Meta { xml: x, .. }) => xml = Some(x),
            Some(ViewerEvent::Audio { block: x, .. }) => block = Some(x),
            _ => {}
        }
    }
    let (p, xml, block) = (p.unwrap(), xml.unwrap(), block.unwrap());
    assert_eq!(
        (
            p.source.as_str(),
            p.codec,
            p.keyframe,
            p.width,
            p.height,
            p.fps,
            p.pts
        ),
        (CAM, Codec::H264, true, 1280, 720, (30000, 1001), 1000)
    );
    // The parameter sets put in-band, ahead of the picture.
    assert_eq!(p.data, [&sps[..], &idr[..]].concat());
    assert_eq!(xml, "<ptz/>");
    assert_eq!((block.sample_rate, block.channels.len()), (48_000, 2));
    assert!((block.channels[1][3] + 0.5).abs() < 1e-6);

    v.tally(CAM, true, false);
    assert_eq!(
        f.heard(),
        Control::Tally {
            source: CAM.into(),
            program: true,
            preview: false
        }
    );
    v.want(None);
    assert_eq!(f.heard(), Control::Unsubscribe { source: CAM.into() });
}

/// A refused source is not asked for again at once (not on the next catalogue, not when
/// wanted again), and the link's end reaches the reader.
#[test]
fn a_refused_source_waits_and_the_end_is_seen() {
    let (near, far) = pair();
    let v = Viewer::start(near, 40.0).unwrap();
    let mut f = Fake::on(far);
    assert!(matches!(f.heard(), Control::Hello { .. }));
    f.catalogue(&[CAM]);
    v.want(Some(CAM));
    assert_eq!(f.heard(), Control::Subscribe { source: CAM.into() });
    assert_eq!(f.heard(), Control::Keyframe { source: CAM.into() });
    f.say(&Control::Refused {
        source: CAM.into(),
        why: "the link is full".into(),
        cant_decode: false,
    });
    let ViewerEvent::Refused { source, why } =
        event(&v, |e| matches!(e, ViewerEvent::Refused { .. }))
    else {
        unreachable!()
    };
    assert_eq!((source.as_str(), why.as_str()), (CAM, "the link is full"));
    f.catalogue(&[CAM, "STUDIO (Slides)"]);
    v.want(None);
    v.want(Some(CAM));
    // (Two of the viewer's ticks.)
    assert!(f.got.recv_timeout(Duration::from_millis(700)).is_err());

    // Asked of it, it sends nothing.
    f.say(&Control::Subscribe {
        source: "VIEWER (x)".into(),
    });
    assert!(matches!(f.heard(), Control::Refused { .. }));

    f.conn.close("the gateway stopped");
    event(&v, |e| matches!(e, ViewerEvent::Closed(_)));
    assert!(v.closed().is_some());
}

/// A reader that falls behind loses pictures up to the next keyframe (one asked for),
/// never more than the queue holds.
#[test]
fn a_slow_reader_loses_pictures_to_the_next_keyframe() {
    let (near, far) = pair();
    let v = Viewer::start(near, 40.0).unwrap();
    let mut f = Fake::on(far);
    f.heard();
    f.catalogue(&[CAM]);
    v.want(Some(CAM));
    f.heard();
    f.heard();
    let mut video = f.stream(CAM, StreamKind::Video);
    for i in 0..(QUEUE_VIDEO as i64 + 10) {
        let m = video_message(
            Codec::Hevc,
            i == 0,
            (64, 64),
            (25, 1),
            i,
            b"",
            b"\0\0\x01\x02",
        );
        video.send(&m).unwrap();
    }
    assert_eq!(f.heard(), Control::Keyframe { source: CAM.into() });
    // The queue's pictures, in order, then nothing of those dropped.
    let mut pts = Vec::new();
    for _ in 0..QUEUE_VIDEO {
        if let ViewerEvent::Video(p) = event(&v, |e| matches!(e, ViewerEvent::Video(_))) {
            pts.push(p.pts);
        }
    }
    assert_eq!(pts, (0..QUEUE_VIDEO as i64).collect::<Vec<_>>());
    // The next keyframe starts again.
    video
        .send(&video_message(
            Codec::Hevc,
            false,
            (64, 64),
            (25, 1),
            98,
            b"",
            b"\0\0\x01\x02",
        ))
        .unwrap();
    video
        .send(&video_message(
            Codec::Hevc,
            true,
            (64, 64),
            (25, 1),
            99,
            b"",
            b"\0\0\x01\x02",
        ))
        .unwrap();
    let ViewerEvent::Video(p) = event(&v, |e| matches!(e, ViewerEvent::Video(_))) else {
        unreachable!()
    };
    assert_eq!((p.pts, p.keyframe), (99, true));
}

/// A keyframe that comes while the queue is still full is lost too: another is asked for
/// once there is room, not left to the encoder's next periodic one.
#[test]
fn a_keyframe_lost_to_a_full_queue_is_asked_for_again() {
    let (near, far) = pair();
    let v = Viewer::start(near, 40.0).unwrap();
    let mut f = Fake::on(far);
    f.heard();
    f.catalogue(&[CAM]);
    v.want(Some(CAM));
    f.heard();
    f.heard();
    let mut video = f.stream(CAM, StreamKind::Video);
    let picture = |pts: i64, key: bool| {
        video_message(
            Codec::Hevc,
            key,
            (64, 64),
            (25, 1),
            pts,
            b"",
            b"\0\0\x01\x02",
        )
    };
    for i in 0..(QUEUE_VIDEO as i64 + 1) {
        video.send(&picture(i, i == 0)).unwrap();
    }
    assert_eq!(f.heard(), Control::Keyframe { source: CAM.into() });
    // The keyframe asked for finds the queue still full: nothing asked while there's no room.
    video.send(&picture(100, true)).unwrap();
    assert!(f.got.recv_timeout(Duration::from_millis(300)).is_err());
    event(&v, |e| matches!(e, ViewerEvent::Video(_)));
    video.send(&picture(101, false)).unwrap();
    assert_eq!(f.heard(), Control::Keyframe { source: CAM.into() });
}

/// Every message crosses as it was made; one cut short is none.
#[test]
fn the_messages_round_trip() {
    let m = video_message(
        Codec::Hevc,
        true,
        (1920, 1080),
        (30000, 1001),
        -1234,
        b"sps",
        b"frame",
    );
    assert_eq!(m[0], MSG_VIDEO);
    assert_eq!(
        parse_video(&m),
        Some(VideoMsg {
            codec: Codec::Hevc,
            keyframe: true,
            width: 1920,
            height: 1080,
            fps: (30000, 1001),
            pts: -1234,
            extra: b"sps",
            data: b"frame",
        })
    );
    assert!(parse_video(&m[..36]).is_none());
    // A parameter-set length past the end (or past a 32-bit device's sizes).
    let mut long = m.clone();
    long[30..34].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(parse_video(&long).is_none());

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
    let m = audio_message(44_100, &[vec![0.1; 8]]);
    assert!(parse_audio(&m[..m.len() - 1]).is_none());
    let mut huge = m.clone();
    huge[7..11].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(parse_audio(&huge).is_none());

    let c = CodedAudio {
        data: vec![0x21, 0x10, 0x05, 0xff],
        config: vec![0x11, 0x90],
        samples: 1024,
        channels: 2,
        sample_rate: 48_000,
    };
    let m = aac_message(&c);
    assert_eq!(m[0], MSG_AAC);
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
    assert!(parse_aac(&m[..16]).is_none());
    assert!(parse_aac(&m[..10]).is_none());

    assert_eq!(opus_message(&[1, 2, 3]), [MSG_OPUS, 1, 2, 3]);
    assert_eq!(meta_message("<x/>"), b"M<x/>");
}

/// The control messages read as the full session writes them (`json!`, idn-ffmpeg's
/// sitelink), and are written so.
#[test]
fn the_control_messages_read_as_the_session_writes_them() {
    let hello = serde_json::to_value(Control::Hello {
        version: 1,
        limit_mbps: 40.0,
        opus: false,
        aac: false,
        want: true,
        times: true,
    })
    .unwrap();
    assert_eq!(
        hello,
        serde_json::json!({"t": "hello", "version": 1, "limit_mbps": 40.0, "opus": false, "aac": false, "want": true, "times": true})
    );
    // (One that says neither: it answers no `want` and takes no times.)
    assert!(matches!(
        serde_json::from_str::<Control>(r#"{"t":"hello","version":1}"#).unwrap(),
        Control::Hello {
            want: false,
            times: false,
            ..
        }
    ));
    assert_eq!(
        serde_json::to_value(Control::Want {
            source: "A (b)".into(),
            size: Some((1920, 1080)),
            every: None,
            bits: None,
            codecs: Vec::new(),
        })
        .unwrap(),
        serde_json::json!({"t": "want", "source": "A (b)", "size": [1920, 1080], "every": null})
    );
    // With more than 8 bits, and the codecs decoded; both left out: none said.
    let deep = Control::Want {
        source: "A (b)".into(),
        size: None,
        every: None,
        bits: Some(10),
        codecs: vec!["hevc".into(), "h264".into()],
    };
    let said = serde_json::json!({"t": "want", "source": "A (b)", "size": null, "every": null, "bits": 10, "codecs": ["hevc", "h264"]});
    assert_eq!(serde_json::to_value(&deep).unwrap(), said);
    assert_eq!(serde_json::from_value::<Control>(said).unwrap(), deep);
    assert!(matches!(
        serde_json::from_str::<Control>(r#"{"t":"want","source":"A (b)"}"#).unwrap(),
        Control::Want { bits: None, codecs, .. } if codecs.is_empty()
    ));
    assert_eq!(
        serde_json::from_str::<Control>(r#"{"t":"serving","source":"A (b)","fixed":true}"#)
            .unwrap(),
        Control::Serving {
            source: "A (b)".into(),
            size: None,
            every: None,
            fixed: true
        }
    );
    assert_eq!(
        ask_taken(Some((4, 4000)), Some(1)),
        (Some((16, 4000)), None)
    );
    assert_eq!(ask_taken(None, Some(5000)), (None, Some(600)));
    let read = |s: &str| serde_json::from_str::<Control>(s).unwrap();
    assert_eq!(
        read(
            r#"{"t":"catalogue","sources":[{"name":"A (b)","groups":["public"],"addr":null},{"name":"C (d)","groups":[],"addr":"10.0.0.2:5961"}]}"#
        ),
        Control::Catalogue {
            sources: vec![
                CatalogueEntry {
                    name: "A (b)".into(),
                    groups: vec!["public".into()],
                    addr: None
                },
                CatalogueEntry {
                    name: "C (d)".into(),
                    groups: vec![],
                    addr: Some("10.0.0.2:5961".into())
                },
            ]
        }
    );
    assert_eq!(
        read(r#"{"t":"refused","source":"A (b)","why":"the link is full"}"#),
        Control::Refused {
            source: "A (b)".into(),
            why: "the link is full".into(),
            cant_decode: false
        }
    );
    assert_eq!(
        read(r#"{"t":"tally","source":"A (b)","program":true,"preview":false}"#),
        Control::Tally {
            source: "A (b)".into(),
            program: true,
            preview: false
        }
    );
    for (s, want) in [
        (
            r#"{"t":"subscribe","source":"A (b)"}"#,
            Control::Subscribe {
                source: "A (b)".into(),
            },
        ),
        (
            r#"{"t":"unsubscribe","source":"A (b)"}"#,
            Control::Unsubscribe {
                source: "A (b)".into(),
            },
        ),
        (
            r#"{"t":"keyframe","source":"A (b)"}"#,
            Control::Keyframe {
                source: "A (b)".into(),
            },
        ),
        (
            r#"{"t":"meta","source":"A (b)","xml":"<x/>"}"#,
            Control::Meta {
                source: "A (b)".into(),
                xml: "<x/>".into(),
            },
        ),
    ] {
        assert_eq!(read(s), want);
        assert_eq!(read(&serde_json::to_string(&want).unwrap()), want);
    }
    assert!(serde_json::from_str::<Control>(r#"{"t":"future"}"#).is_err());
    assert_eq!(
        serde_json::from_str::<StreamHeader>(r#"{"source":"A (b)","kind":"audio"}"#).unwrap(),
        StreamHeader {
            source: "A (b)".into(),
            kind: StreamKind::Audio
        }
    );
}

/// What is asked of the wanted source goes to a far side whose hello said `want`: with the
/// subscription (before its keyframe), again when it changes, and with nothing in it when
/// the source is wanted as it is again; the answer reaches the reader.
#[test]
fn a_viewer_asks_a_far_side_that_answers_for_less() {
    let (near, far) = pair();
    let v = Viewer::start(near, 12.0).unwrap();
    let mut f = Fake::on(far);
    assert!(matches!(f.heard(), Control::Hello { .. }));
    assert!(!v.asks());
    f.say(&Control::Hello {
        version: 1,
        limit_mbps: 40.0,
        opus: false,
        aac: false,
        want: true,
        times: true,
    });
    v.ask(Some((1920, 1080)), None);
    v.want(Some(CAM));
    f.catalogue(&[CAM]);
    assert_eq!(f.heard(), Control::Subscribe { source: CAM.into() });
    assert_eq!(
        f.heard(),
        Control::Want {
            source: CAM.into(),
            size: Some((1920, 1080)),
            every: None,
            bits: None,
            codecs: Vec::new(),
        }
    );
    assert_eq!(f.heard(), Control::Keyframe { source: CAM.into() });
    assert!(v.asks());
    // The same again says nothing; a change does.
    v.ask(Some((1920, 1080)), Some(1));
    v.ask(Some((1920, 1080)), Some(2));
    assert_eq!(
        f.heard(),
        Control::Want {
            source: CAM.into(),
            size: Some((1920, 1080)),
            every: Some(2),
            bits: None,
            codecs: Vec::new(),
        }
    );
    f.say(&Control::Serving {
        source: CAM.into(),
        size: Some((1920, 1080)),
        every: Some(2),
        fixed: false,
    });
    let ViewerEvent::Serving { every, fixed, .. } =
        event(&v, |e| matches!(e, ViewerEvent::Serving { .. }))
    else {
        unreachable!()
    };
    assert_eq!((every, fixed), (Some(2), false));
    v.ask(None, None);
    assert_eq!(
        f.heard(),
        Control::Want {
            source: CAM.into(),
            size: None,
            every: None,
            bits: None,
            codecs: Vec::new(),
        }
    );
}

/// Sessions that fail are tried again later each time, one that held a while soon, and
/// one that held for more than a minute starts the waits again.
#[test]
fn a_lost_session_is_opened_again_later_each_time() {
    let near = |wait: Duration, plain: u64| {
        let plain = Duration::from_secs(plain);
        assert!(wait <= plain && wait >= plain.mul_f64(0.74), "{wait:?}");
    };
    let secs = Duration::from_secs;
    let mut r = Reconnect::new(secs(2));
    near(r.after(Duration::ZERO), 2);
    near(r.after(secs(9)), 4);
    near(r.after(secs(10)), 1);
    near(r.after(Duration::ZERO), 16);
    near(r.after(secs(61)), 1);
    near(r.after(Duration::ZERO), 4);
    for _ in 0..5 {
        r.after(Duration::ZERO);
    }
    near(r.after(Duration::ZERO), 60);
}

/// A far side whose hello didn't say `want` is never sent one.
#[test]
fn a_far_side_that_does_not_answer_is_not_asked() {
    let (near, far) = pair();
    let v = Viewer::start(near, 12.0).unwrap();
    let mut f = Fake::on(far);
    assert!(matches!(f.heard(), Control::Hello { .. }));
    v.ask(Some((1280, 720)), Some(2));
    v.want(Some(CAM));
    f.catalogue(&[CAM]);
    assert_eq!(f.heard(), Control::Subscribe { source: CAM.into() });
    assert_eq!(f.heard(), Control::Keyframe { source: CAM.into() });
    v.ask(None, None);
    v.want(None);
    assert_eq!(f.heard(), Control::Unsubscribe { source: CAM.into() });
}

/// §L.4.7: the media messages, byte by byte. Both ends are ours and use the same code:
/// one of them alone, of another release, must still be read.
#[test]
fn the_media_messages_have_the_spec_s_bytes() {
    #[rustfmt::skip]
    let video = [
        b'V', b'H', b'E', b'V', b'C',
        1, // a keyframe
        0x80, 0x07, 0, 0, 0x38, 0x04, 0, 0, // size
        0x30, 0x75, 0, 0, 0xe9, 0x03, 0, 0, // frame rate
        8, 7, 6, 5, 4, 3, 2, 1, // pts
        2, 0, 0, 0, // the parameter sets' length
        0xe1, 0xe2, 0xd1, 0xd2, 0xd3,
    ];
    let pts = 0x0102_0304_0506_0708;
    assert_eq!(
        video_message(
            Codec::Hevc,
            true,
            (1920, 1080),
            (30000, 1001),
            pts,
            &[0xe1, 0xe2],
            &[0xd1, 0xd2, 0xd3]
        ),
        video
    );
    assert_eq!(
        parse_video(&video).unwrap(),
        VideoMsg {
            codec: Codec::Hevc,
            keyframe: true,
            width: 1920,
            height: 1080,
            fps: (30000, 1001),
            pts,
            extra: &[0xe1, 0xe2],
            data: &[0xd1, 0xd2, 0xd3],
        }
    );
    #[rustfmt::skip]
    let aac = [
        b'C', 0x44, 0xac, 0, 0, // sample rate
        2, 0, // channels
        0, 4, 0, 0, // samples a channel
        2, 0, 0, 0, // the config's length
        0x12, 0x10, 0xd1, 0xd2, 0xd3,
    ];
    let sound = CodedAudio {
        data: vec![0xd1, 0xd2, 0xd3],
        config: vec![0x12, 0x10],
        samples: 1024,
        channels: 2,
        sample_rate: 44100,
    };
    assert_eq!(aac_message(&sound), aac);
    let back = parse_aac(&aac).unwrap();
    assert_eq!((back.data, back.config), (sound.data, sound.config));
    assert_eq!(
        (back.samples, back.channels, back.sample_rate),
        (1024, 2, 44100)
    );
    assert_eq!(opus_message(&[0xfc, 1, 2]), [b'O', 0xfc, 1, 2]);
    assert_eq!(meta_message("<a/>"), *b"M<a/>");
    // 24-bit samples, one channel after another.
    #[rustfmt::skip]
    let head = [
        b'A', 0x80, 0xbb, 0, 0, // sample rate
        2, 0, // channels
        2, 0, 0, 0, // samples a channel
    ];
    let channels = vec![vec![0.5f32, 0.0], vec![0.0, -0.5]];
    let m = audio_message(48000, &channels);
    assert_eq!(m[..11], head);
    assert_eq!(m.len(), 11 + 4 * 3);
    assert_eq!(m[14..20], [0; 6], "the silent samples in the middle");
    let body = [0, 0, 0x40, 0, 0, 0, 0, 0, 0, 0, 0, 0xc0];
    let got = parse_audio(&[&head[..], &body].concat()).unwrap();
    assert_eq!((got.sample_rate, got.channels.len()), (48000, 2));
    for (g, want) in got.channels.iter().zip(&channels) {
        assert_eq!(g.len(), 2);
        for (g, want) in g.iter().zip(want) {
            assert!((g - want).abs() < 1e-5, "{g} for {want}");
        }
    }
}

/// A message with its source's time: the bytes on the wire, and the message as it was; one
/// without a time, or cut short in it, is left as it is.
#[test]
fn a_message_brings_its_sources_time() {
    let time = SourceTime {
        stamp: 0x0102_0304_0506_0708,
        clock: 0x1112_1314_1516_1718,
    };
    let sound = audio_message(48_000, &[vec![0.5; 4]]);
    let m = timed_message(time, &sound);
    #[rustfmt::skip]
    let head = [
        b'T',
        8, 7, 6, 5, 4, 3, 2, 1, // the source's timestamp
        0x18, 0x17, 0x16, 0x15, 0x14, 0x13, 0x12, 0x11, // its clock
    ];
    assert_eq!(m[..17], head);
    assert_eq!(parse_timed(&m), (Some(time), &sound[..]));
    assert_eq!(parse_timed(&sound), (None, &sound[..]));
    assert_eq!(parse_timed(&m[..9]), (None, &m[..9]));
    let before = SourceTime {
        stamp: -5,
        clock: 0,
    };
    assert_eq!(
        parse_timed(&timed_message(before, b"")),
        (Some(before), &b""[..])
    );
}

/// A source that gives no time has none, by both ways to say so; no clock is named where the
/// metadata names none.
#[test]
fn a_source_without_a_time_has_none() {
    assert_eq!(SourceTime::of(0, None), None);
    assert_eq!(SourceTime::of(i64::MAX, None), None);
    assert_eq!(
        SourceTime::of(5, None),
        Some(SourceTime { stamp: 5, clock: 0 })
    );
    let marked = |gm: &str| {
        let mark = crate::ext::clock_metadata(gm);
        SourceTime::of(5, Some(&mark)).unwrap().clock
    };
    assert_ne!(marked("00-1d"), 0);
    assert_ne!(marked("00-1d"), marked("00-1e"));
}
