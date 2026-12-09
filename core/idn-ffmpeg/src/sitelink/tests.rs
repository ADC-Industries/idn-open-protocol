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
        .concat()
        .iter()
        .zip([0.5, -1.0, 0.0, 0.25, 1.0, -0.125])
    {
        assert!((got - want).abs() < 1e-6, "{got} vs {want}");
    }
    assert_eq!(
        split_name("CAMPUS-B (Camera 1 (wide))"),
        Some(("CAMPUS-B", "Camera 1 (wide)"))
    );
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
