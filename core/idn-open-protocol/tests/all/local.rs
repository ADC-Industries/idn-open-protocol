//! An input on an output of the same process (`InputConfig::local`) takes its pictures and
//! sound as they are, and hears when it closes; without `local`, the same address is
//! received over the network as before.

use idn_open_protocol::api::{
    AudioBlock, Output, OutputConfig, PlanarFrame, Publisher, PublisherConfig,
};
use idn_open_protocol::input::{ConnectionState, Input, InputConfig, InputEvent};
use idn_open_protocol::shq::{Fourcc, Plane};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

fn feed(out: Arc<Output>, stop: Arc<AtomicBool>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let (w, h) = (640usize, 360usize);
        let plane = |w: usize, v: u8| Plane {
            width: w,
            height: h,
            data: vec![v; w * h],
        };
        while !stop.load(Ordering::Relaxed) {
            let _ = out.send_planes(PlanarFrame {
                layout: Fourcc::Shq2,
                width: w,
                height: h,
                planes: Arc::new(vec![plane(w, 77), plane(w / 2, 100), plane(w / 2, 150)]),
                timestamp: None,
                timecode: None,
                own_clock: false,
                audio: Some(AudioBlock::new(48000, vec![vec![0.25; 1600]; 2])),
                coded: None,
                color: None,
            });
            std::thread::sleep(Duration::from_millis(33));
        }
    })
}

#[test]
fn an_output_of_this_process_is_taken_as_it_is() {
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let out = Arc::new(Output::new(&publisher, OutputConfig::new("Local")).unwrap());
    let stop = Arc::new(AtomicBool::new(false));
    let feeder = feed(out.clone(), stop.clone());
    let addr = format!("127.0.0.1:{}", out.port());
    let input = Input::open(InputConfig {
        local: true,
        ..InputConfig::new(&addr)
    })
    .unwrap();
    let (mut connected, mut video, mut audio) = (false, None, 0);
    let end = Instant::now() + Duration::from_secs(5);
    while Instant::now() < end && (video.is_none() || audio < 3) {
        match input.recv(Duration::from_millis(50)) {
            Some(InputEvent::State(ConnectionState::Connected(a))) => {
                assert_eq!(a.to_string(), addr);
                connected = true;
            }
            Some(InputEvent::Video(v)) => video = Some(v),
            Some(InputEvent::Audio(a)) => {
                assert_eq!((a.header.sample_rate, a.channels.len()), (48000, 2));
                assert_eq!(a.channels[0][0], 0.25);
                assert_eq!(a.via, "local");
                audio += 1;
            }
            _ => {}
        }
    }
    assert!(connected);
    let v = video.expect("a picture");
    assert_eq!(v.via, "local");
    assert_eq!((v.picture.width, v.picture.height), (640, 360));
    assert_eq!(v.header.fourcc, *b"SHQ2");
    // The very samples sent, not a decode of them.
    assert!(v.picture.planes[0].data.iter().all(|&y| y == 77));
    assert!(v.picture.planes[2].data.iter().all(|&c| c == 150));
    assert!(input.stats().video >= 1 && input.stats().audio >= 3);
    // Nobody connected over the network.
    assert_eq!(out.receivers(), 0);

    // The output closing is heard.
    stop.store(true, Ordering::Relaxed);
    feeder.join().unwrap();
    drop(out);
    let end = Instant::now() + Duration::from_secs(3);
    let mut lost = false;
    while Instant::now() < end && !lost {
        lost = matches!(
            input.recv(Duration::from_millis(50)),
            Some(InputEvent::State(ConnectionState::Lost(_)))
        );
    }
    assert!(lost, "the output's closing wasn't heard");
}

#[test]
fn without_local_the_network_is_used() {
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let out = Arc::new(Output::new(&publisher, OutputConfig::new("Remote")).unwrap());
    let stop = Arc::new(AtomicBool::new(false));
    let feeder = feed(out.clone(), stop.clone());
    let input = Input::open(InputConfig::new(&format!("127.0.0.1:{}", out.port()))).unwrap();
    let end = Instant::now() + Duration::from_secs(10);
    let mut via = None;
    while Instant::now() < end && via.is_none() {
        if let Some(InputEvent::Video(v)) = input.recv(Duration::from_millis(50)) {
            via = Some(v.via);
        }
    }
    assert!(via.is_some_and(|v| v != "local"), "{via:?}");
    stop.store(true, Ordering::Relaxed);
    feeder.join().unwrap();
}

/// An input taking an output in-process gets what it would ask that output for over the
/// network: no pictures with `receive_video` off (and no say in 4:2:2), the channels it
/// asked for, one picture in `picture_every`; one that takes pictures with `accept_420`
/// off counts as a receiver that needs 4:2:2 (§E.16.4).
#[test]
fn a_local_input_takes_what_it_asked_for() {
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let out = Output::new(&publisher, OutputConfig::new("Local asks")).unwrap();
    let addr = format!("127.0.0.1:{}", out.port());
    let open = |cfg: InputConfig| {
        let input = Input::open(InputConfig { local: true, ..cfg }).unwrap();
        let end = Instant::now() + Duration::from_secs(5);
        while !matches!(
            input.recv(Duration::from_millis(50)),
            Some(InputEvent::State(ConnectionState::Connected(_)))
        ) {
            assert!(Instant::now() < end, "not connected");
        }
        input
    };
    let deaf = open(InputConfig {
        receive_video: false,
        accept_420: false,
        audio_channels: Some(vec![2, 0]),
        ..InputConfig::new(&addr)
    });
    let every = open(InputConfig {
        picture_every: Some(3),
        accept_420: false,
        ..InputConfig::new(&addr)
    });
    assert_eq!(
        out.receivers_needing_422(),
        1,
        "the one that takes pictures"
    );
    let (w, h) = (64usize, 36usize);
    let plane = |pw: usize, v: u8| Plane {
        width: pw,
        height: h,
        data: vec![v; pw * h],
    };
    let planes = Arc::new(vec![plane(w, 120), plane(w / 2, 90), plane(w / 2, 160)]);
    let (mut deaf_pictures, mut deaf_sound, mut pictures) = (0, 0, 0);
    let mut take = || {
        while let Some(e) = deaf.try_recv() {
            match e {
                InputEvent::Video(_) => deaf_pictures += 1,
                InputEvent::Audio(a) => {
                    assert_eq!(a.channels.len(), 2);
                    assert_eq!((a.channels[0][0], a.channels[1][0]), (0.3, 0.1));
                    assert_eq!(a.source_channels(), Some(vec![2, 0]));
                    deaf_sound += 1;
                }
                _ => {}
            }
        }
        while let Some(e) = every.try_recv() {
            pictures += usize::from(matches!(e, InputEvent::Video(_)));
        }
    };
    for _ in 0..30 {
        let _ = out.send_planes(PlanarFrame {
            layout: Fourcc::Shq2,
            width: w,
            height: h,
            planes: planes.clone(),
            timestamp: None,
            timecode: None,
            own_clock: false,
            audio: Some(AudioBlock::new(
                48000,
                vec![vec![0.1; 480], vec![0.2; 480], vec![0.3; 480]],
            )),
            coded: None,
            color: None,
        });
        std::thread::sleep(Duration::from_millis(15));
        take();
    }
    std::thread::sleep(Duration::from_millis(200));
    take();
    assert_eq!(deaf_pictures, 0, "no pictures for an input of sound only");
    assert!(deaf_sound >= 20, "{deaf_sound} blocks of sound");
    assert!(
        (5..=11).contains(&pictures),
        "{pictures} pictures of 30, one in 3 asked for"
    );
    drop(every);
    let end = Instant::now() + Duration::from_secs(3);
    while out.receivers_needing_422() != 0 {
        assert!(Instant::now() < end, "the input that closed still counted");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// An output that closes and starts again on its port is taken again, in-process, by the
/// input that was on it, with what was asked of it meanwhile.
#[test]
fn an_input_comes_back_when_its_output_restarts() {
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let out = Arc::new(Output::new(&publisher, OutputConfig::new("Restarted")).unwrap());
    let port = out.port();
    let input = Input::open(InputConfig {
        local: true,
        ..InputConfig::new(&format!("127.0.0.1:{port}"))
    })
    .unwrap();
    // The next picture's way and width.
    let picture = || {
        let end = Instant::now() + Duration::from_secs(10);
        while Instant::now() < end {
            if let Some(InputEvent::Video(v)) = input.recv(Duration::from_millis(50)) {
                return Some((v.via, v.picture.width));
            }
        }
        None
    };
    let stop = Arc::new(AtomicBool::new(false));
    let feeder = feed(out.clone(), stop.clone());
    assert_eq!(picture(), Some(("local", 640)));
    stop.store(true, Ordering::Relaxed);
    feeder.join().unwrap();
    drop(out);
    // What waited is taken first, then the loss is heard.
    let end = Instant::now() + Duration::from_secs(5);
    while !matches!(
        input.recv(Duration::from_millis(50)),
        Some(InputEvent::State(ConnectionState::Lost(_)))
    ) {
        assert!(Instant::now() < end, "the output's closing wasn't heard");
    }
    input.set_max_size(Some((320, 180)));
    let end = Instant::now() + Duration::from_secs(10);
    let out = loop {
        let cfg = OutputConfig {
            port,
            ..OutputConfig::new("Restarted")
        };
        match Output::new(&publisher, cfg) {
            Ok(o) => break Arc::new(o),
            Err(e) => assert!(Instant::now() < end, "port {port}: {e}"),
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let stop = Arc::new(AtomicBool::new(false));
    let feeder = feed(out.clone(), stop.clone());
    assert_eq!(picture(), Some(("local", 320)));
    assert_eq!(input.stats().reconnects, 1);
    stop.store(true, Ordering::Relaxed);
    feeder.join().unwrap();
}
