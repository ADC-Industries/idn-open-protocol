//! IDN extensions resume/1 and stats/1 (spec/extensions/idn-extensions.md §E.4, §E.5),
//! IDN ↔ IDN, and the compatibility rule: nothing extension-specific reaches a peer that
//! did not announce the extension (§E.1).

use crate::common;
use common::free_port;

use idn_open_protocol::api::{
    AudioBlock, AudioOptions, Output, OutputConfig, Publisher, PublisherConfig, VideoFrame,
};
use idn_open_protocol::color::AlphaMode;
use idn_open_protocol::ext::{Departure, Identify, IdentifyError};
use idn_open_protocol::frame::{Frame, Limits, kind, read_frame};
use idn_open_protocol::input::{ConnectionState, Input, InputConfig, InputEvent, Transport};
use std::io::Write;
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Feeds an output with frames until `stop`.
fn feed(out: Arc<Output>, stop: Arc<AtomicBool>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut n = 0u8;
        while !stop.load(Ordering::Relaxed) {
            let px: Arc<[u8]> = vec![n; 160 * 90 * 4].into();
            let _ = out.send(VideoFrame::rgba(160, 90, px, AlphaMode::Opaque));
            n = n.wrapping_add(1);
            std::thread::sleep(Duration::from_millis(40));
        }
    })
}

#[test]
fn stats_flow_both_ways_between_idn_peers() {
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let port = free_port();
    let out = Arc::new(
        Output::new(
            &publisher,
            OutputConfig {
                port,
                ..OutputConfig::new("Stats")
            },
        )
        .unwrap(),
    );
    let stop = Arc::new(AtomicBool::new(false));
    let f = feed(out.clone(), stop.clone());
    // Over the link: its statistics are what is tested (not §E.26's shared memory).
    let input = Input::open(InputConfig {
        machine: false,
        kind: Some(idn_open_protocol::node::routing::ReceiverKind::SoundCard),
        ..InputConfig::new(&format!("127.0.0.1:{port}"))
    })
    .unwrap();
    let end = Instant::now() + Duration::from_secs(4);
    let mut trip = None;
    while Instant::now() < end {
        let sound = AudioBlock::new(48_000, vec![vec![0.1; 480]]);
        let _ = out.send_audio(sound, AudioOptions::default());
        if let Some(InputEvent::Audio(a)) = input.recv(Duration::from_millis(100)) {
            trip = a.trip;
        }
    }
    let st = input.stats();
    // Two IDN peers: the session runs over the IDN link (§E.11), encrypted.
    assert_eq!(
        st.extensions,
        [
            "audio-account/1",
            "audio-f32/1",
            "channels/1",
            "color/1",
            "link/1",
            "machine/2",
            "resume/1",
            "stats/1",
            "udp-short/1"
        ]
    );
    assert_eq!(st.link_mode, Some("open"));
    assert!(st.encrypted);
    let sr = st.sender_report.expect("sender stats arrived");
    assert!(sr.v_tx > 20 && sr.q == 92 && sr.mbps > 0.0, "{sr:?}");
    assert!(st.rtt_ms.is_some_and(|r| r < 50.0), "{:?}", st.rtt_ms);
    // It goes with the sound too.
    let trip = trip.expect("measured").ns();
    assert!((1..50_000_000).contains(&trip), "{trip} ns");
    let reports = out.receiver_reports();
    assert_eq!(reports.len(), 1);
    assert!(
        reports[0].1.v_rx > 20 && reports[0].1.transport == "link",
        "{reports:?}"
    );
    // Who listens, and as what (§A.16).
    let l = out.listeners();
    assert_eq!(l.len(), 1, "{l:?}");
    assert_eq!(
        (l[0].kind.as_str(), l[0].transport.as_str()),
        ("sound_card", "link")
    );
    stop.store(true, Ordering::Relaxed);
    f.join().unwrap();
}

/// Pictures and sound over plain UDP between two IDN ends, in the short form of its packets
/// (`udp-short/1`, §E.33): both arrive whole.
#[test]
fn media_over_udp_between_idn_peers() {
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let port = free_port();
    let out = Arc::new(
        Output::new(
            &publisher,
            OutputConfig {
                port,
                ..OutputConfig::new("Short")
            },
        )
        .unwrap(),
    );
    let stop = Arc::new(AtomicBool::new(false));
    let f = feed(out.clone(), stop.clone());
    let input = Input::open(InputConfig {
        machine: false,
        transports: vec![Transport::Udp],
        ..InputConfig::new(&format!("127.0.0.1:{port}"))
    })
    .unwrap();
    let end = Instant::now() + Duration::from_secs(20);
    let (mut pictures, mut blocks) = (0, 0);
    while (pictures < 10 || blocks < 100) && Instant::now() < end {
        let sound = AudioBlock::new(48_000, vec![vec![0.1; 32]; 2]);
        let _ = out.send_audio(sound, AudioOptions::default());
        match input.recv(Duration::from_millis(5)) {
            Some(InputEvent::Video(v)) if v.via == "udp" => pictures += 1,
            Some(InputEvent::Audio(a)) if a.via == "udp" => {
                assert!(a.channels.iter().flatten().all(|&s| s == 0.1));
                blocks += 1;
            }
            _ => {}
        }
    }
    stop.store(true, Ordering::Relaxed);
    f.join().unwrap();
    assert!(pictures >= 10 && blocks >= 100, "{pictures}, {blocks}");
    let st = input.stats();
    assert!(
        st.extensions.iter().any(|e| e == "udp-short/1"),
        "{:?}",
        st.extensions
    );
}

/// `identify/1` (§E.29): a receiver asks its source, the source asks its receivers, and
/// each side's application learns of it. Both sides opt in.
#[test]
fn identify_reaches_the_other_side_both_ways() {
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let port = free_port();
    let out = Arc::new(
        Output::new(
            &publisher,
            OutputConfig {
                port,
                identify: true,
                ..OutputConfig::new("Identify")
            },
        )
        .unwrap(),
    );
    let stop = Arc::new(AtomicBool::new(false));
    let f = feed(out.clone(), stop.clone());
    let input = Input::open(InputConfig {
        machine: false,
        identify: true,
        ..InputConfig::new(&format!("127.0.0.1:{port}"))
    })
    .unwrap();
    let ready =
        || out.receivers() == 1 && input.stats().extensions.iter().any(|e| e == "identify/1");
    let end = Instant::now() + Duration::from_secs(5);
    while !ready() && Instant::now() < end {
        input.recv(Duration::from_millis(50));
    }
    assert!(ready(), "{:?}", input.stats().extensions);
    // The receiver asks the source.
    input.identify(25, true).unwrap();
    let end = Instant::now() + Duration::from_secs(3);
    let mut asked = Vec::new();
    while asked.is_empty() && Instant::now() < end {
        input.recv(Duration::from_millis(20));
        asked = out.take_identify();
    }
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].1, Identify::new(25, true));
    // A burst from one receiver: one request kept for it, the newest.
    for s in [5, 6, 7] {
        input.identify(s, false).unwrap();
    }
    std::thread::sleep(Duration::from_millis(300));
    let asked = out.take_identify();
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert_eq!(asked[0].1, Identify::new(7, false));
    // The source asks its receivers: by name, or every one.
    assert_eq!(out.identify_receivers(Some("nobody"), 7, false), 0);
    assert_eq!(out.identify_receivers(None, 7, false), 1);
    let end = Instant::now() + Duration::from_secs(3);
    let mut got = None;
    while got.is_none() && Instant::now() < end {
        input.recv(Duration::from_millis(20));
        got = input.take_identify();
    }
    assert_eq!(got, Some(Identify::new(7, false)));
    assert_eq!(input.take_identify(), None);
    stop.store(true, Ordering::Relaxed);
    f.join().unwrap();
    // The source gone: not connected, not Ok for a request nobody sends.
    drop(out);
    let end = Instant::now() + Duration::from_secs(5);
    while input.identify(5, false) != Err(IdentifyError::NotConnected) && Instant::now() < end {
        input.recv(Duration::from_millis(50));
    }
    assert_eq!(input.identify(5, false), Err(IdentifyError::NotConnected));
}

/// `identify/1` is opt-in (§E.29): a side that didn't ask for it doesn't announce it, so
/// it is active on neither side; requests are refused here and never reach the other.
#[test]
fn identify_needs_both_sides_to_opt_in() {
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    for (out_on, in_on) in [(false, false), (true, false), (false, true)] {
        let port = free_port();
        let out = Arc::new(
            Output::new(
                &publisher,
                OutputConfig {
                    port,
                    identify: out_on,
                    ..OutputConfig::new(&format!("NoIdentify{}{}", out_on as u8, in_on as u8))
                },
            )
            .unwrap(),
        );
        let stop = Arc::new(AtomicBool::new(false));
        let f = feed(out.clone(), stop.clone());
        let input = Input::open(InputConfig {
            machine: false,
            identify: in_on,
            ..InputConfig::new(&format!("127.0.0.1:{port}"))
        })
        .unwrap();
        // Connected, with the other extensions negotiated.
        let ready =
            || out.receivers() == 1 && input.stats().extensions.iter().any(|e| e == "stats/1");
        let end = Instant::now() + Duration::from_secs(5);
        while !ready() && Instant::now() < end {
            input.recv(Duration::from_millis(50));
        }
        assert!(ready(), "{:?}", input.stats().extensions);
        assert!(
            !input.stats().extensions.iter().any(|e| e == "identify/1"),
            "{:?}",
            input.stats().extensions
        );
        assert_eq!(input.identify(5, false), Err(IdentifyError::Unsupported));
        assert_eq!(out.identify_receivers(None, 5, false), 0);
        let end = Instant::now() + Duration::from_millis(300);
        while Instant::now() < end {
            input.recv(Duration::from_millis(20));
        }
        assert_eq!(input.take_identify(), None);
        assert!(out.take_identify().is_empty());
        stop.store(true, Ordering::Relaxed);
        f.join().unwrap();
    }
}

#[test]
fn planned_restart_reconnects_fast() {
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let port = free_port();
    let cfg = OutputConfig {
        port,
        ..OutputConfig::new("Resume")
    };
    let out = Arc::new(Output::new(&publisher, cfg.clone()).unwrap());
    let stop = Arc::new(AtomicBool::new(false));
    let f = feed(out.clone(), stop.clone());
    let input = Input::open(InputConfig::new(&format!("127.0.0.1:{port}"))).unwrap();
    let wait = |pred: &dyn Fn(&InputEvent) -> bool, secs: u64| -> Option<Instant> {
        let end = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < end {
            if let Some(e) = input.recv(Duration::from_millis(50))
                && pred(&e)
            {
                return Some(Instant::now());
            }
        }
        None
    };
    wait(&|e| matches!(e, InputEvent::Video(_)), 3).expect("first video");
    std::thread::sleep(Duration::from_millis(500)); // let ndi_version / extensions settle
    // Restart: announce, go away, come back on the same port after 400 ms.
    stop.store(true, Ordering::Relaxed);
    f.join().unwrap();
    Arc::try_unwrap(out)
        .ok()
        .unwrap()
        .close(Departure::Restart { retry_ms: 300 });
    wait(
        &|e| matches!(e, InputEvent::State(ConnectionState::Lost(_))),
        3,
    )
    .expect("lost");
    std::thread::sleep(Duration::from_millis(400));
    let back = Instant::now();
    let out2 = Arc::new(Output::new(&publisher, cfg).unwrap());
    let stop2 = Arc::new(AtomicBool::new(false));
    let f2 = feed(out2.clone(), stop2.clone());
    let t = wait(
        &|e| matches!(e, InputEvent::State(ConnectionState::Connected(_))),
        5,
    )
    .expect("reconnected");
    // The 250 ms direct retry beats the normal 1–2 s rediscovery.
    assert!(
        t.duration_since(back) < Duration::from_millis(700),
        "{:?}",
        t.duration_since(back)
    );
    wait(&|e| matches!(e, InputEvent::Video(_)), 3).expect("video after resume");
    assert_eq!(input.stats().reconnects, 1);
    // x_idn_stats counters restart with the new connection (§E.5).
    let end = Instant::now() + Duration::from_millis(1500);
    while Instant::now() < end {
        input.recv(Duration::from_millis(50));
    }
    let r = out2.receiver_reports();
    let total = input.stats().video as u64;
    assert!(
        r.len() == 1 && r[0].1.v_rx > 0 && r[0].1.v_rx + 10 < total,
        "{r:?} vs {total}"
    );
    stop2.store(true, Ordering::Relaxed);
    f2.join().unwrap();
}

/// A peer that does not announce extensions (as NDI does) never receives x_idn_ messages,
/// even with stats and resume compiled in.
#[test]
fn no_extension_messages_to_plain_peers() {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let input = Input::open(InputConfig {
        transports: Vec::new(),
        ..InputConfig::new(&format!("127.0.0.1:{port}"))
    })
    .unwrap();
    let (mut s, _) = l.accept().unwrap();
    s.write_all(
        &Frame::text(
            kind::CONTROL,
            0,
            r#"<ndi_version text="3" video="7" audio="5" sdk="6.3.2.0" platform="LINUX"/>"#,
        )
        .encode(),
    )
    .unwrap();
    let mut rx = s.try_clone().unwrap();
    rx.set_read_timeout(Some(Duration::from_millis(300)))
        .unwrap();
    let mut seen = Vec::new();
    let end = Instant::now() + Duration::from_secs(3);
    while Instant::now() < end {
        input.try_recv();
        if let Ok(Some(f)) = read_frame(&mut rx, &Limits::default()) {
            seen.push(f.text_payload().unwrap().to_owned());
        }
    }
    assert!(
        seen.iter()
            .any(|x| x.starts_with("<ndi_version") && x.contains("x_idn_ext=")),
        "{seen:?}"
    );
    assert!(!seen.iter().any(|x| x.starts_with("<x_idn_")), "{seen:?}");
}

/// audio-f32/1: a receiver that asks gets bit-exact float audio (IDF3); one that does not
/// gets baseline fowt.
#[test]
fn lossless_audio_on_request_only() {
    use idn_open_protocol::api::AudioBlock;
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let port = free_port();
    let out = Arc::new(
        Output::new(
            &publisher,
            OutputConfig {
                port,
                ..OutputConfig::new("Audio")
            },
        )
        .unwrap(),
    );
    let samples: Vec<f32> = (0..1600)
        .map(|i| match i % 5 {
            0 => -0.0,
            1 => f32::NAN,
            2 => 1e-30,
            3 => 0.123_456_79,
            _ => -3.75,
        })
        .collect();
    let stop = Arc::new(AtomicBool::new(false));
    let feeder = {
        let (out, stop, samples) = (out.clone(), stop.clone(), samples.clone());
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                let mut f =
                    VideoFrame::rgba(160, 90, vec![9u8; 160 * 90 * 4].into(), AlphaMode::Opaque);
                f.audio = Some(AudioBlock::new(
                    48000,
                    vec![samples.clone(), vec![0.0; 1600]],
                ));
                let _ = out.send(f);
                std::thread::sleep(Duration::from_millis(40));
            }
        })
    };
    for lossless in [true, false] {
        // (Over the connection, as from another machine: this machine's shared memory has the
        // source's own samples for everybody, and may have the first block already.)
        let input = Input::open(InputConfig {
            lossless_audio: lossless,
            machine: false,
            ..InputConfig::new(&format!("127.0.0.1:{port}"))
        })
        .unwrap();
        let end = Instant::now() + Duration::from_secs(5);
        let mut got = Vec::new();
        while Instant::now() < end && got.len() < 5 {
            if let Some(InputEvent::Audio(a)) = input.recv(Duration::from_millis(100)) {
                got.push(a);
            }
        }
        // From the first block on.
        assert_eq!(got.len(), 5, "audio");
        for a in &got {
            assert_ne!(a.via, "machine");
            if lossless {
                assert_eq!(&a.header.fourcc, b"IDF3");
                assert!(
                    a.channels[0]
                        .iter()
                        .zip(&samples)
                        .all(|(x, y)| x.to_bits() == y.to_bits()),
                    "not bit-exact"
                );
                assert!(a.channels[1].iter().all(|x| *x == 0.0));
            } else {
                assert_eq!(&a.header.fourcc, b"fowt");
            }
        }
    }
    stop.store(true, Ordering::Relaxed);
    feeder.join().unwrap();
}

/// color/1: the source's colour description arrives with its pictures.
#[test]
fn color_description_reaches_receiver() {
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let port = free_port();
    let mut cfg = OutputConfig {
        port,
        ..OutputConfig::new("Colour")
    };
    cfg.color.limited = false;
    cfg.color.matrix = idn_open_protocol::color::Matrix::Bt601;
    let out = Arc::new(Output::new(&publisher, cfg).unwrap());
    let stop = Arc::new(AtomicBool::new(false));
    let f = feed(out.clone(), stop.clone());
    let input = Input::open(InputConfig::new(&format!("127.0.0.1:{port}"))).unwrap();
    let end = Instant::now() + Duration::from_secs(3);
    let mut col = None;
    while Instant::now() < end && col.is_none() {
        if let Some(InputEvent::Video(v)) = input.recv(Duration::from_millis(100))
            && v.color.range == "full"
        {
            col = Some(v);
        }
    }
    let v = col.expect("colour description");
    let c = v.color;
    assert_eq!(
        (
            c.matrix.as_str(),
            c.range.as_str(),
            c.alpha.as_str(),
            c.bits
        ),
        ("bt_601", "full", "straight", 8)
    );
    // The colour space travels in NDI's own per-frame element (§3.10.4), not x_idn_color.
    assert_eq!(
        v.header.metadata.as_deref(),
        Some(r#"<ndi_color_info primaries="bt_709" transfer="bt_709" matrix="bt_601"/>"#)
    );
    stop.store(true, Ordering::Relaxed);
    f.join().unwrap();
}

/// An output's colours changed while a receiver is connected: its pictures say the new ones
/// from the next on, and nothing again once back at BT.709 SDR.
#[test]
fn a_changed_colour_goes_with_the_next_pictures() {
    use idn_open_protocol::color::{ColorConfig, Matrix, Primaries, Transfer};
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let port = free_port();
    let out = Arc::new(
        Output::new(
            &publisher,
            OutputConfig {
                port,
                ..OutputConfig::new("Changes")
            },
        )
        .unwrap(),
    );
    let stop = Arc::new(AtomicBool::new(false));
    let f = feed(out.clone(), stop.clone());
    let input = Input::open(InputConfig::new(&format!("127.0.0.1:{port}"))).unwrap();
    let hdr = ColorConfig {
        matrix: Matrix::Bt2020,
        transfer: Transfer::Hlg,
        primaries: Primaries::Bt2020,
        ..Default::default()
    };
    for (color, matrix, transfer) in [
        (ColorConfig::default(), "bt_709", "bt_709"),
        (hdr, "bt_2020", "bt_2100_hlg"),
        (ColorConfig::default(), "bt_709", "bt_709"),
    ] {
        out.set_color(&color);
        assert_eq!(out.color_info().matrix, matrix);
        let end = Instant::now() + Duration::from_secs(5);
        let mut said = false;
        while Instant::now() < end && !said {
            if let Some(InputEvent::Video(v)) = input.recv(Duration::from_millis(100)) {
                said = v.color.matrix == matrix && v.color.transfer == transfer;
            }
        }
        assert!(said, "{matrix} {transfer}");
    }
    stop.store(true, Ordering::Relaxed);
    f.join().unwrap();
}

/// The lab's X-c3 case: found by name over mDNS, the sender restarts WITHOUT announcing
/// again. The 250 ms direct retry must run in parallel with the (now failing) mDNS lookup,
/// and the reconnect must carry x_idn_resume with the previous instance (§E.4).
#[test]
fn fast_retry_runs_during_discovery_and_resume_is_sent() {
    use idn_open_protocol::discovery::responder::{HostInfo, Published, Responder};
    let host = HostInfo::local(None).unwrap();
    let port = free_port();
    let name = format!(
        "{} (FASTRETRY{})",
        host.host.to_uppercase(),
        std::process::id()
    );
    let hello = |inst: &str| {
        Frame::text(kind::CONTROL, 0, &format!(
        r#"<ndi_version text="3" video="7" audio="5" sdk="6.3.2.0" platform="OPENSRC" x_idn_ext="resume/1 stats/1" x_idn_instance="{inst}"/>"#)).encode()
    };
    // Serves one session: greets, then returns every text message received for `secs`.
    let serve = |l: TcpListener, inst: &'static str, secs: u64| {
        std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            s.write_all(&hello(inst)).unwrap();
            let mut r = s.try_clone().unwrap();
            r.set_read_timeout(Some(Duration::from_millis(200)))
                .unwrap();
            let mut got = Vec::new();
            let end = Instant::now() + Duration::from_secs(secs);
            while Instant::now() < end {
                if let Ok(Some(f)) = read_frame(&mut r, &Limits::default()) {
                    got.push(f.text_payload().unwrap_or("").to_owned());
                }
            }
            got
        })
    };
    let resp = Responder::start(
        host.clone(),
        vec![Published {
            name: name.clone(),
            port,
            groups: vec!["public".into()],
            routing: false,
            idn_ext: None,
        }],
        false,
    )
    .unwrap();
    let s1 = serve(
        TcpListener::bind(("0.0.0.0", port)).unwrap(),
        "aaaaaaaaaaaaaaaa",
        2,
    );
    let input = Input::open(InputConfig {
        transports: Vec::new(),
        ..InputConfig::new(&name)
    })
    .unwrap();
    let wait = |pred: &dyn Fn(&InputEvent) -> bool, secs: u64| -> Option<Instant> {
        let end = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < end {
            if let Some(e) = input.recv(Duration::from_millis(20))
                && pred(&e)
            {
                return Some(Instant::now());
            }
        }
        None
    };
    wait(
        &|e| matches!(e, InputEvent::State(ConnectionState::Connected(_))),
        8,
    )
    .expect("connected via mDNS");
    drop(resp); // goodbye: mDNS will no longer find it
    s1.join().unwrap(); // first session ends (connection closed)
    wait(
        &|e| matches!(e, InputEvent::State(ConnectionState::Lost(_))),
        3,
    )
    .expect("lost");
    std::thread::sleep(Duration::from_millis(300));
    let back = Instant::now();
    let s2 = serve(
        TcpListener::bind(("0.0.0.0", port)).unwrap(),
        "bbbbbbbbbbbbbbbb",
        2,
    );
    let t = wait(
        &|e| matches!(e, InputEvent::State(ConnectionState::Connected(_))),
        8,
    )
    .expect("reconnected");
    assert!(
        t.duration_since(back) < Duration::from_millis(600),
        "took {:?}",
        t.duration_since(back)
    );
    let got = s2.join().unwrap();
    assert!(
        got.iter()
            .any(|m| m == r#"<x_idn_resume instance="aaaaaaaaaaaaaaaa"/>"#),
        "{got:?}"
    );
}

/// Receivers say they take 4:2:0 pictures (`x_idn_420`, §E.16.4) unless their program
/// turned it off: the output counts the ones that need 4:2:2, and a 4:2:0 picture (SHQ0)
/// reaches one that takes it as 4:2:0. One that takes no pictures has no say.
#[test]
fn receivers_say_whether_they_take_420() {
    use idn_open_protocol::api::PlanarFrame;
    use idn_open_protocol::shq::{Fourcc, Plane};
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let port = free_port();
    let out = Output::new(
        &publisher,
        OutputConfig {
            port,
            ..OutputConfig::new("Shq0")
        },
    )
    .unwrap();
    let (w, h) = (64usize, 36usize);
    let plane = |pw: usize, ph: usize, v: u8| Plane {
        width: pw,
        height: ph,
        data: vec![v; pw * ph],
    };
    let planes = Arc::new(vec![
        plane(w, h, 120),
        plane(w / 2, h / 2, 90),
        plane(w / 2, h / 2, 160),
    ]);
    let send = || {
        let _ = out.send_planes(PlanarFrame {
            layout: Fourcc::Shq0,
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
    };
    let open_with = |accept_420: bool, receive_video: bool| {
        Input::open(InputConfig {
            accept_420,
            receive_video,
            ..InputConfig::new(&format!("127.0.0.1:{port}"))
        })
        .unwrap()
    };
    let open = |accept_420: bool| open_with(accept_420, true);
    let wait = |what: &str, ok: &dyn Fn() -> bool| {
        let end = Instant::now() + Duration::from_secs(5);
        while !ok() {
            assert!(Instant::now() < end, "{what}");
            send();
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let takes = open(true);
    wait("the receiver that takes 4:2:0", &|| out.receivers() == 1);
    assert_eq!(out.receivers_needing_422(), 0);
    let end = Instant::now() + Duration::from_secs(5);
    let mut got = None;
    while Instant::now() < end && got.is_none() {
        send();
        if let Some(InputEvent::Video(v)) = takes.recv(Duration::from_millis(40)) {
            got = Some(v);
        }
    }
    let v = got.expect("a picture");
    assert_eq!(v.picture.fourcc, Fourcc::Shq0);
    assert_eq!(
        (v.picture.planes[1].width, v.picture.planes[1].height),
        (w / 2, h / 2)
    );
    let needs = open(false);
    wait("the receiver that needs 4:2:2", &|| out.receivers() == 2);
    assert_eq!(out.receivers_needing_422(), 1);
    // A sound-only receiver that doesn't take 4:2:0 isn't one that needs 4:2:2.
    let deaf = open_with(false, false);
    wait("the receiver of sound only", &|| out.receivers() == 3);
    assert_eq!(out.receivers_needing_422(), 1);
    drop((takes, needs, deaf));
}

/// A P016 HDR picture (16-bit 4:2:0) goes out as high-precision SHQ0: the receiver gets
/// 4:2:0 16-bit planes with the values sent.
#[test]
fn p016_hdr_source_goes_out_420_at_high_precision() {
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let port = free_port();
    let info = idn_open_protocol::ext::ColorInfo {
        primaries: "bt_2020".into(),
        transfer: "bt_2100_pq".into(),
        matrix: "bt_2020".into(),
        bits: 10,
        ..Default::default()
    };
    let out = Output::new(
        &publisher,
        OutputConfig {
            port,
            color_info: Some(info),
            ..OutputConfig::new("HDR 420")
        },
    )
    .unwrap();
    let (w, h) = (128usize, 32usize);
    let mut d = vec![0u16; w * h + w * h / 2];
    for (i, v) in d[..w * h].iter_mut().enumerate() {
        *v = ((800 + (i % w) / 16) as u16) << 5;
    }
    d[w * h..].fill(128 << 8);
    let d: Arc<[u16]> = d.into();
    let input = Input::open(InputConfig {
        precise: true,
        ..InputConfig::new(&format!("127.0.0.1:{port}"))
    })
    .unwrap();
    let end = Instant::now() + Duration::from_secs(4);
    let mut got = None;
    while Instant::now() < end && got.is_none() {
        let _ = out.send(VideoFrame::p016(w, h, d.clone()));
        if let Some(InputEvent::Video(v)) = input.recv(Duration::from_millis(40))
            && v.color.bits == 10
        {
            got = Some(v);
        }
    }
    let v = got.expect("precise 4:2:0 video");
    assert_eq!(v.picture.fourcc, idn_open_protocol::shq::Fourcc::Shq0);
    assert!(v.picture.high_precision);
    let p = v.picture.precise.as_ref().expect("precise planes");
    assert_eq!((p[1].width, p[1].height), (w / 2, h / 2));
    for x in 0..w {
        assert_eq!(p[0].data[x], ((800 + x / 16) as u16) << 5, "x={x}");
    }
}

/// An output's bits a sample changed while a receiver is connected: it is told, over the
/// network and in the same process alike.
#[test]
fn changed_bits_are_told_to_receivers() {
    for local in [false, true] {
        let publisher = Publisher::new(PublisherConfig {
            mdns: Some(false),
            ..Default::default()
        })
        .unwrap();
        let port = free_port();
        let out = Arc::new(
            Output::new(
                &publisher,
                OutputConfig {
                    port,
                    ..OutputConfig::new("Bits")
                },
            )
            .unwrap(),
        );
        let stop = Arc::new(AtomicBool::new(false));
        let f = feed(out.clone(), stop.clone());
        let input = Input::open(InputConfig {
            local,
            ..InputConfig::new(&format!("127.0.0.1:{port}"))
        })
        .unwrap();
        for bits in [8, 10, 8] {
            out.set_bits(bits);
            assert_eq!(out.color_info().bits, bits);
            let end = Instant::now() + Duration::from_secs(5);
            let mut said = false;
            while Instant::now() < end && !said {
                if let Some(InputEvent::Video(v)) = input.recv(Duration::from_millis(100)) {
                    said = v.color.bits == bits;
                }
            }
            assert!(said, "{bits} bits, local {local}");
        }
        stop.store(true, Ordering::Relaxed);
        f.join().unwrap();
    }
}

/// color/1 high precision and HDR (§E.7, §3.9.5, §3.10.4): a P216 source with PQ
/// signalling. Flat stripes 100 + k/8 arrive exactly; the colour space arrives as NDI's
/// ndi_color_info, the bit depth as x_idn_color.
#[test]
fn p216_hdr_source_keeps_precision_and_signalling() {
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let port = free_port();
    let info = idn_open_protocol::ext::ColorInfo {
        primaries: "bt_2020".into(),
        transfer: "bt_2100_pq".into(),
        matrix: "bt_2020".into(),
        bits: 10,
        ..Default::default()
    };
    let out = Output::new(
        &publisher,
        OutputConfig {
            port,
            color_info: Some(info),
            ..OutputConfig::new("HDR")
        },
    )
    .unwrap();
    let (w, h) = (128usize, 32usize);
    let mut d = vec![0u16; 2 * w * h];
    for (i, v) in d[..w * h].iter_mut().enumerate() {
        *v = ((800 + (i % w) / 16) as u16) << 5; // Y' = 100 + k/8
    }
    d[w * h..].fill(128 << 8);
    let d: Arc<[u16]> = d.into();
    let input = Input::open(InputConfig {
        precise: true,
        ..InputConfig::new(&format!("127.0.0.1:{port}"))
    })
    .unwrap();
    let end = Instant::now() + Duration::from_secs(4);
    let mut got = None;
    while Instant::now() < end && got.is_none() {
        let _ = out.send(VideoFrame::p216(w, h, d.clone()));
        if let Some(InputEvent::Video(v)) = input.recv(Duration::from_millis(40))
            && v.color.bits == 10
        {
            got = Some(v);
        }
    }
    let v = got.expect("precise video with color/1");
    assert_eq!(
        (
            v.color.primaries.as_str(),
            v.color.transfer.as_str(),
            v.color.matrix.as_str()
        ),
        ("bt_2020", "bt_2100_pq", "bt_2020")
    );
    assert!(v.picture.high_precision);
    let y = &v.picture.precise.as_ref().expect("precise planes")[0];
    for x in 0..w {
        assert_eq!(y.data[x], ((800 + x / 16) as u16) << 5, "x={x}");
    }
}

#[test]
fn receiver_converts_with_the_senders_announced_colour() {
    use idn_open_protocol::color::{ColorConfig, Matrix};
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let px = [200u8, 30, 90, 128];
    // (sender colour config, alpha output, RGBA asked of the input, expected pixel)
    let cases = [
        (
            ColorConfig {
                matrix: Matrix::Bt601,
                limited: false,
                ..Default::default()
            },
            false,
            AlphaMode::Straight,
            [200, 30, 90, 255],
        ),
        (
            ColorConfig {
                matrix: Matrix::Bt2020,
                ..Default::default()
            },
            false,
            AlphaMode::Straight,
            [200, 30, 90, 255],
        ),
        (
            ColorConfig {
                wire_alpha: AlphaMode::Premultiplied,
                ..Default::default()
            },
            true,
            AlphaMode::Straight,
            [200, 30, 90, 128],
        ),
        (
            ColorConfig {
                wire_alpha: AlphaMode::Premultiplied,
                ..Default::default()
            },
            true,
            AlphaMode::Premultiplied,
            [100, 15, 45, 128],
        ),
    ];
    for (i, (color, alpha, out_alpha, want)) in cases.into_iter().enumerate() {
        // The output takes a free port itself: one picked beforehand could be taken by
        // another test before the output opened it (it failed so with the whole suite).
        let out = Output::new(
            &publisher,
            OutputConfig {
                color,
                alpha,
                ..OutputConfig::new(&format!("Announced {i}"))
            },
        )
        .unwrap();
        let port = out.port();
        let input = Input::open(InputConfig {
            rgba: Some(out_alpha),
            ..InputConfig::new(&format!("127.0.0.1:{port}"))
        })
        .unwrap();
        let frame: Arc<[u8]> = px.repeat(64 * 32).into();
        let end = Instant::now() + Duration::from_secs(10);
        let mut got = None;
        while Instant::now() < end && got.is_none() {
            let _ = out.send(VideoFrame::rgba(64, 32, frame.clone(), AlphaMode::Straight));
            // The colour description arrives with the session; skip frames decoded before.
            if let Some(InputEvent::Video(v)) = input.recv(Duration::from_millis(40))
                && (i < 2 || v.color.alpha == "premultiplied")
                && (i != 0 || v.color.range == "full")
            {
                got = v.rgba.map(|r| [r[0], r[1], r[2], r[3]]);
            }
        }
        let got = got.expect("an RGBA frame");
        // Un-premultiplying 8-bit colour at alpha 128 doubles the rounding error.
        let tol = if i == 2 { 4 } else { 2 };
        assert!(
            got.iter()
                .zip(&want)
                .all(|(g, w)| (*g as i32 - *w).abs() <= tol),
            "case {i}: got {got:?}, want {want:?}"
        );
    }
}
