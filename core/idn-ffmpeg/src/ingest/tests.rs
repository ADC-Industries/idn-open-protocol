use super::*;

#[test]
fn rtmp_servers_and_paced_streams() {
    assert_eq!(
        rtmp_listen("rtmp://0.0.0.0:1935/live/key").as_deref(),
        Some("rtmp://0.0.0.0:1935/live/key")
    );
    assert_eq!(
        rtmp_listen("rtmp://10.0.0.5/live/key?listen=1").as_deref(),
        Some("rtmp://10.0.0.5/live/key")
    );
    assert_eq!(
        rtmp_listen("rtmp://a.b/live/k?listen&x=1").as_deref(),
        Some("rtmp://a.b/live/k?x=1")
    );
    assert!(rtmp_listen("rtmp://a.rtmp.youtube.com/live2/key").is_none());
    assert!(rtmp_listen("srt://0.0.0.0:9000?mode=listener").is_none());
    assert!(paced("https://cdn.example/live/index.m3u8"));
    assert!(!paced("srt://1.2.3.4:9000"));
}

/// Stereo unless more is asked for; more than two are the stream's own, never made up.
#[test]
fn the_channels_sent() {
    for (asked, source, sent) in [
        (2, 6, 2),
        (2, 1, 2),
        (2, 2, 2),
        (8, 6, 6),
        (8, 2, 2),
        (8, 1, 1),
        (4, 6, 4),
        (6, 8, 6),
        (1, 2, 1),
        (0, 2, 1),
        (99, 16, 8),
    ] {
        assert_eq!(channels_sent(asked, source), sent, "{asked} of {source}");
    }
}

/// The channels by name, in the order they are sent.
#[test]
fn the_channels_are_named() {
    // (5.1 with the two at the back, and with two at the sides; stereo with one on top.)
    assert_eq!(speakers(0x3f, 6), ["FL", "FR", "FC", "LFE", "BL", "BR"]);
    assert_eq!(speakers(0x60f, 6), ["FL", "FR", "FC", "LFE", "SL", "SR"]);
    assert_eq!(speakers(0x60f, 3), ["FL", "FR", "FC"]);
    assert_eq!(speakers(0x803, 8), ["FL", "FR", "?"]);
}

/// A file's sound as six channels, each a level of its own: every channel comes out in its
/// place, none mixed into another, also in a layout that isn't FFmpeg's usual one for as
/// many (four with two at the back); mixed down to two when asked for two. Uses the ffmpeg
/// program (skipped without it).
#[test]
fn a_streams_own_channels_stay_as_they_are() {
    let dir = idn_common::testing::TempDir::new("own-channels");
    for (layout, n) in [("5.1", 6), ("quad", 4), ("3.0", 3)] {
        let file = dir.join(format!("{n}.wav"));
        let levels: Vec<String> = (1..=n).map(|k| format!("{}", k as f32 / 10.0)).collect();
        let ok = std::process::Command::new("ffmpeg")
            .args(["-loglevel", "error", "-y", "-f", "lavfi", "-i"])
            .arg(format!(
                "aevalsrc={}:c={layout}:s=48000:d=0.2",
                levels.join("|")
            ))
            .args(["-c:a", "pcm_f32le"])
            .arg(&file)
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            idn_common::testing::skip("ffmpeg", "no ffmpeg program");
            return;
        }
        let mut demux = Demuxer::open(file.to_str().unwrap()).unwrap();
        let mut dec = FileDecoder::open(&demux.streams[0], None).unwrap();
        let (mut own, mut two) = (None, None);
        let mut seen = 0;
        while let Some(p) = demux.read().unwrap() {
            dec.send(&p).unwrap();
            while let Ok(Some((f, _))) = dec.receive() {
                assert_eq!(f.channels(), n);
                let named = f.channel_mask().map(|m| speakers(m, n as u32));
                let want: &[&str] = match layout {
                    "5.1" => &["FL", "FR", "FC", "LFE", "BL", "BR"],
                    "quad" => &["FL", "FR", "BL", "BR"],
                    _ => &["FL", "FR", "FC"],
                };
                assert_eq!(named.as_deref(), Some(want), "{layout}");
                let all = Resampler::own_channels(&mut own, f, 48_000).unwrap();
                assert_eq!(all.len(), n);
                for (k, ch) in all.iter().enumerate() {
                    let want = (k + 1) as f32 / 10.0;
                    assert!(
                        ch.iter().all(|s| (s - want).abs() < 1e-3),
                        "{layout}: channel {k}: {:?} for {want}",
                        ch.first()
                    );
                    seen += ch.len();
                }
                let [l, r] = Resampler::run(&mut two, f).unwrap();
                assert_eq!((l.len(), r.len()), (all[0].len(), all[0].len()));
            }
        }
        assert!(seen > 0, "{layout}: no sound");
    }
}

/// An ffmpeg pusher, stopped when the test ends.
struct Pusher(Option<std::process::Child>);

impl Drop for Pusher {
    fn drop(&mut self) {
        if let Some(c) = self.0.as_mut() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn have_ffmpeg() -> bool {
    std::process::Command::new("ffmpeg")
        .arg("-version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// OBS's part: ffmpeg pushing a test picture to `rtmp://127.0.0.1:{port}/live/test`,
/// started again whenever it ended (refused between rounds, or cut off by a round's
/// end mid-handshake), until `ingest` shows pictures or `within` passes.
fn push_until_received(port: u16, ingest: &Ingest, within: Duration) -> Pusher {
    let mut p = Pusher(None);
    let end = Instant::now() + within;
    while ingest.status().pictures == 0 && Instant::now() < end {
        let ended = match p.0.as_mut() {
            None => true,
            Some(c) => matches!(c.try_wait(), Ok(Some(_))),
        };
        if ended {
            if let Some(c) = p.0.as_mut() {
                let _ = c.wait();
            }
            p.0 = Some(
                std::process::Command::new("ffmpeg")
                    .args(["-v", "error", "-re", "-f", "lavfi", "-i"])
                    .args(["testsrc2=s=320x180:r=25", "-t", "15"])
                    .args(["-c:v", "libx264", "-g", "25", "-bf", "0", "-f", "flv"])
                    .arg(format!("rtmp://127.0.0.1:{port}/live/test"))
                    .spawn()
                    .expect("ffmpeg"),
            );
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    p
}

/// An RTMP server at a free port: (the ingest, the port).
fn rtmp_server(p: &Publisher) -> (Ingest, u16) {
    let port = idn_common::testing::test_port();
    let ingest = Ingest::start(
        p,
        OutputConfig {
            port: idn_common::testing::test_port(),
            ..OutputConfig::new("Pushed")
        },
        &format!("rtmp://127.0.0.1:{port}/live/test?listen=1"),
        Arc::new(Ffmpeg::probe()),
        IngestConfig::default(),
    )
    .unwrap();
    (ingest, port)
}

fn publisher() -> Publisher {
    Publisher::new(idn_open_protocol::api::PublisherConfig {
        mdns: Some(false),
        link: Some(idn_open_protocol::link::LinkConfig::ephemeral()),
        ..Default::default()
    })
    .unwrap()
}

/// A caller that connects to an RTMP server and says nothing doesn't hold it: a push comes
/// through beside it (it waited on the silent one until the ingest stopped).
/// Uses the ffmpeg program (skipped without it).
#[test]
fn an_rtmp_server_takes_a_push_beside_a_silent_caller() {
    if !have_ffmpeg() {
        idn_common::testing::skip("ffmpeg", "no ffmpeg program");
        return;
    }
    let p = publisher();
    let (ingest, port) = rtmp_server(&p);
    let start = Instant::now();
    let _silent = loop {
        match std::net::TcpStream::connect(("127.0.0.1", port)) {
            Ok(s) => break s,
            Err(_) if start.elapsed() < Duration::from_secs(5) => {
                std::thread::sleep(Duration::from_millis(20))
            }
            Err(e) => panic!("connecting: {e}"),
        }
    };
    let _push = push_until_received(port, &ingest, Duration::from_secs(15));
    let st = ingest.status();
    assert!(st.pictures > 0, "no pictures from the push: {st:?}");
    assert_eq!(st.reconnects, 0, "{st:?}");
    assert_eq!(st.state, "receiving");
}

/// The options say what may come, whichever kind of address it is; a listener whose key
/// nothing would check is refused.
#[test]
fn a_listener_takes_its_own_format_only() {
    for (url, formats) in [
        ("srt://0.0.0.0:9000?mode=listener", "mpegts"),
        ("tcp://0.0.0.0:9000?listen=1", "mpegts"),
        ("udp://@:5000", "mpegts"),
        ("rist://@0.0.0.0:5000", "mpegts"),
        ("rtmp://0.0.0.0/live/k", "flv,live_flv"),
    ] {
        let o = options(url, Duration::from_secs(1));
        let of = |k: &str| o.iter().find(|x| x.0 == k).map(|x| x.1.as_str());
        assert_eq!(of("format_whitelist"), Some(formats), "{url}");
        let protocols = of("protocol_whitelist").unwrap_or_default();
        assert!(
            !protocols.is_empty() && !protocols.contains("file"),
            "{url}"
        );
    }
    for no in [
        "srt://0.0.0.0:9000?mode=listener&streamid=KEY",
        "SRT://0.0.0.0:9000?streamid=KEY&passphrase=&mode=listener",
        "srt://:9000?mode=listener&passphrase=0123456789&enforced_encryption=0",
        "rtmp://0.0.0.0:1935/live",
    ] {
        let why = listener_refused(no).expect(no);
        assert!(!why.contains("0123456789"));
    }
    for ok in [
        "srt://0.0.0.0:9000?mode=listener",
        "srt://0.0.0.0:9000?mode=listener&streamid=KEY&passphrase=0123456789",
        "srt://10.0.0.5:9000?streamid=KEY",
        "rtmp://0.0.0.0:1935/live/KEY",
        "rtmp://a.example/live",
    ] {
        assert_eq!(listener_refused(ok), None, "{ok}");
    }
}
