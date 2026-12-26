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

/// A pacer waiting for a packet's time sees a stop within a step (it slept up to 5 s,
/// past a dropped ingest's wait). Uses the ffmpeg program (skipped without it).
#[test]
fn a_waiting_pacer_sees_a_stop() {
    let dir = idn_common::testing::TempDir::new("pacer");
    let file = dir.join("a.ts");
    let ok = std::process::Command::new("ffmpeg")
        .args(["-loglevel", "error", "-y", "-f", "lavfi", "-i"])
        .args(["testsrc2=s=64x36:r=25", "-t", "2", "-c:v", "mpeg2video"])
        .arg(&file)
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        idn_common::testing::skip("ffmpeg", "no ffmpeg program");
        return;
    }
    let demux = Demuxer::open(file.to_str().unwrap()).unwrap();
    let (idx, tb) = (demux.streams[0].index, demux.streams[0].time_base);
    let stop = Arc::new(AtomicBool::new(false));
    let mut pacer = Pacer::start(demux, &stop, [(Some(idx), tb), (None, (1, 1))]);
    let s = stop.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        s.store(true, Ordering::Relaxed);
    });
    // The first packet is handed out a second after it came: the stop cuts that short.
    let t = Instant::now();
    let _ = pacer.next(&stop);
    assert!(
        t.elapsed() < Duration::from_millis(600),
        "{:?}",
        t.elapsed()
    );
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

/// A stream's extreme times (anyone may call an SRT listener) neither overflow nor
/// stamp far from now.
#[test]
fn extreme_stream_times_dont_overflow() {
    let mut c = StreamClock::default();
    let now = idn_open_protocol::api::timestamp_now();
    for (pts, tb) in [
        (i64::MAX, (i32::MAX, 1)),
        (i64::MIN, (i32::MAX, 1)),
        (i64::MAX, (1, 0)),
        (0, (-5, -7)),
        (1, (1, 90_000)),
    ] {
        let t = c.stamp(Some(pts), tb);
        assert!((t - now).abs() < 50_000_000, "{pts} {tb:?}: {t}");
    }
}

/// The least of the last 10 s, a stretch of 1 s at a time: late values don't move
/// it, old ones are forgotten, and it stays small whatever times it is given.
#[test]
fn the_earliest_arrivals_are_the_least_of_the_last_ten_seconds() {
    let mut e = Earliest::default();
    assert_eq!(e.least(), None);
    e.note(0, 1_000);
    e.note(5_000_000, 4_000_000); // 400 ms late
    assert_eq!(e.least(), Some(1_000));
    e.note(15_000_000, 900);
    assert_eq!(e.least(), Some(900));
    // 10.5 s on: the first second forgotten, 1.5 s's still counted.
    e.note(105_000_000, 2_000);
    assert_eq!(e.least(), Some(900));
    e.note(116_000_000, 3_000);
    assert_eq!(e.least(), Some(2_000));
    // Times going back (a clock stepping): still a few stretches only.
    for k in 0..1000 {
        e.note(50_000_000 - k * 20_000_000, k);
    }
    assert!(e.buckets.len() <= Earliest::MAX, "{}", e.buckets.len());
}

#[test]
fn the_line_moves_at_most_500_ppm() {
    let s = 10_000_000; // 1 s
    assert_eq!(slewed_toward(0, 1_000_000, s), 5_000);
    assert_eq!(slewed_toward(0, -1_000_000, s), -5_000);
    assert_eq!(slewed_toward(0, 100, s), 100);
    assert_eq!(slewed_toward(7, 1_000_000, 0), 7);
    assert_eq!(slewed_toward(i64::MAX - 1, i64::MAX, i64::MAX), i64::MAX);
}

/// A sender 300 ppm off this machine (fast or slow), its packets 5 ms on the way and
/// every 7 s held 400 ms and let through at once, for an hour, its first in such a
/// burst: the stamps of packets on time keep within a few ms of their arrival (by the
/// first anchor alone, they ran over a second off), and never go back.
#[test]
fn a_drifting_sender_is_followed_within_its_jitter() {
    let start = 17_650_000_000_000_000i64;
    for ppm in [300i64, -300, 0] {
        let mut c = StreamClock::default();
        let (mut early, mut late) = (0i64, 0i64);
        let mut prev: Option<i64> = None;
        let mut first_base = None;
        for k in 0..180_000i64 {
            let sent = k * 200_000; // 20 ms apart, 100 ns units
            let stream = sent + sent * ppm / 1_000_000;
            let pts = stream * 9 / 1000; // 90 kHz
            let burst = sent % 70_000_000 < 4_000_000;
            let arrive = if burst {
                sent - sent % 70_000_000 + 4_000_000
            } else {
                sent
            } + 50_000;
            let now = start + arrive;
            let stamp = c.stamp_at(Some(pts), (1, 90_000), now);
            let base = c.base.map(|b| b.0);
            assert_eq!(*first_base.get_or_insert(base), base, "never started over");
            // After the first burst: within the snap of the arrivals, and rising.
            if burst || sent < 100_000_000 {
                continue;
            }
            let lateness = now - stamp;
            assert!(lateness.abs() < 550_000, "{ppm} ppm at {k}: {lateness}");
            if let Some(p) = prev {
                assert!(stamp > p, "{ppm} ppm: back at {k}: {p} {stamp}");
            }
            prev = Some(stamp);
            // Once the line has slewed onto the arrivals (the first burst left it
            // up to 50 ms off; at 0.2 ms a second at worst).
            if sent >= 3_000_000_000 {
                early = early.min(lateness);
                late = late.max(lateness);
            }
        }
        assert!(
            early > -50_000 && late < 200_000,
            "{ppm} ppm: on time arrives {early}..{late} (100 ns) after its stamp"
        );
    }
}

/// A jump in the stream's time (a restart) starts the line over at once: that
/// packet is stamped with its arrival.
#[test]
fn a_jump_in_the_streams_time_starts_over() {
    let start = 17_650_000_000_000_000i64;
    let mut c = StreamClock::default();
    for k in 0..100i64 {
        c.stamp_at(Some(k * 3_600), (1, 90_000), start + k * 400_000);
    }
    let now = start + 100 * 400_000;
    assert_eq!(c.stamp_at(Some(90_000 * 3_600), (1, 90_000), now), now);
    let next = c.stamp_at(Some(90_000 * 3_600 + 3_600), (1, 90_000), now + 400_000);
    assert!((next - now - 400_000).abs() < 1_000, "{}", next - now);
}
