//! A router (a routing source, §1.8): an input connected to it gets the source it is
//! routed to, and the next one when it is switched, without being opened again.

use crate::common::free_port;
use idn_node_support::bridges::RoutersSetting;
use idn_open_protocol::api::{
    Output, OutputConfig, Publisher, PublisherConfig, Router, RouterSet, VideoFrame,
};
use idn_open_protocol::color::AlphaMode;
use idn_open_protocol::ext::Departure;
use idn_open_protocol::input::{ConnectionState, Input, InputConfig, InputEvent};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

fn solid(w: usize, h: usize, px: [u8; 4]) -> Arc<[u8]> {
    px.iter()
        .copied()
        .cycle()
        .take(w * h * 4)
        .collect::<Vec<u8>>()
        .into()
}

/// Waits for a picture whose mean luma is near `y`, counting "routed" events on the way.
fn wait_for(input: &Input, y: i32, routed: &mut usize) -> bool {
    let end = Instant::now() + Duration::from_secs(10);
    while Instant::now() < end {
        match input.recv(Duration::from_millis(100)) {
            Some(InputEvent::Video(v)) => {
                let p = &v.picture.planes[0].data;
                let mean = p.iter().map(|&v| v as i64).sum::<i64>() / p.len().max(1) as i64;
                if (mean as i32 - y).abs() < 12 {
                    return true;
                }
            }
            Some(InputEvent::State(ConnectionState::Routed { .. })) => *routed += 1,
            _ => {}
        }
    }
    false
}

#[test]
fn an_input_follows_the_router_to_each_source() {
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let a = Output::new(&publisher, OutputConfig::new("Cam A")).unwrap();
    let b = Output::new(&publisher, OutputConfig::new("Cam B")).unwrap();
    let (pa, pb) = (a.port(), b.port());
    let router = Router::new(&publisher, "Feed").unwrap();
    assert!(router.name().ends_with("(Feed)"));
    let stop = Arc::new(AtomicBool::new(false));
    let feeder = {
        let stop = stop.clone();
        std::thread::spawn(move || {
            let (w, h) = (160, 90);
            let black = solid(w, h, [0, 0, 0, 255]);
            let white = solid(w, h, [255, 255, 255, 255]);
            while !stop.load(Ordering::Relaxed) {
                let _ = a.send(VideoFrame::rgba(w, h, black.clone(), AlphaMode::Opaque));
                let _ = b.send(VideoFrame::rgba(w, h, white.clone(), AlphaMode::Opaque));
                std::thread::sleep(Duration::from_millis(33));
            }
        })
    };
    // By address: this test has no discovery.
    router.route(Some(&format!("127.0.0.1:{pa}")));
    let input = Input::open(InputConfig::new(&format!("127.0.0.1:{}", router.port()))).unwrap();
    let mut routed = 0;
    assert!(
        wait_for(&input, 16, &mut routed),
        "the router's first source: A, black"
    );
    assert_eq!(
        router.target().as_deref(),
        Some(format!("127.0.0.1:{pa}").as_str())
    );
    // Switched: the same input moves to B, and back to A.
    router.route(Some(&format!("127.0.0.1:{pb}")));
    assert!(wait_for(&input, 235, &mut routed), "switched to B, white");
    router.route(Some(&format!("127.0.0.1:{pa}")));
    assert!(wait_for(&input, 16, &mut routed), "back to A");
    assert!(routed >= 3, "routed {routed} times");
    // Cleared: receivers stay where they are.
    router.route(None);
    assert!(wait_for(&input, 16, &mut routed));
    stop.store(true, Ordering::Relaxed);
    feeder.join().unwrap();
}

#[test]
fn an_encrypting_site_routes_too() {
    use idn_common::sync::LockOk as _;
    use idn_open_protocol::secure::SecureConfig;
    // Secure QUIC: not while another test simulates UDP blocked.
    let _g = crate::secure::SQUIC.lock_ok();
    let mut sc = SecureConfig::new("St Mark's AV").unwrap();
    sc.require = true;
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        secure: Some(sc.clone()),
        ..Default::default()
    })
    .unwrap();
    let a = Output::new(&publisher, OutputConfig::new("Cam A")).unwrap();
    let pa = a.port();
    let router = Router::new(&publisher, "Feed").unwrap();
    router.route(Some(&format!("127.0.0.1:{pa}")));
    let stop = Arc::new(AtomicBool::new(false));
    let feeder = {
        let stop = stop.clone();
        std::thread::spawn(move || {
            let white = solid(160, 90, [255, 255, 255, 255]);
            while !stop.load(Ordering::Relaxed) {
                let _ = a.send(VideoFrame::rgba(160, 90, white.clone(), AlphaMode::Opaque));
                std::thread::sleep(Duration::from_millis(33));
            }
        })
    };
    let input = Input::open(InputConfig {
        secure: Some(sc),
        ..InputConfig::new(&format!("127.0.0.1:{}", router.port()))
    })
    .unwrap();
    let mut routed = 0;
    assert!(
        wait_for(&input, 235, &mut routed),
        "routed, encrypted both ways"
    );
    assert_eq!(routed, 1);
    stop.store(true, Ordering::Relaxed);
    feeder.join().unwrap();
}

/// This machine's address on its network, if it has one (no packet is sent).
fn lan_ip() -> Option<std::net::IpAddr> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?;
    s.local_addr()
        .ok()
        .map(|a| a.ip())
        .filter(|ip| !ip.is_loopback())
}

#[test]
fn a_receiver_elsewhere_is_given_an_address_it_can_reach() {
    let Some(ip) = lan_ip() else {
        idn_common::testing::skip("network", "no network address here");
        return;
    };
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let a = Output::new(&publisher, OutputConfig::new("Cam A")).unwrap();
    let router = Router::new(&publisher, "Feed").unwrap();
    // The target as discovery finds sources on this machine: at 127.0.0.1.
    router.route(Some(&format!("127.0.0.1:{}", a.port())));
    let input = Input::open(InputConfig::new(&format!("{ip}:{}", router.port()))).unwrap();
    let end = Instant::now() + Duration::from_secs(10);
    let mut to = None;
    while Instant::now() < end && to.is_none() {
        if let Some(InputEvent::State(ConnectionState::Routed { addr, .. })) =
            input.recv(Duration::from_millis(100))
        {
            to = Some(addr);
        }
    }
    assert_eq!(to, Some(std::net::SocketAddr::new(ip, a.port())));
}

#[test]
fn a_router_that_comes_back_is_followed_again() {
    let publisher = Publisher::new(PublisherConfig::default()).unwrap();
    let a = Output::new(&publisher, OutputConfig::new("Cam A")).unwrap();
    let b = Output::new(&publisher, OutputConfig::new("Cam B")).unwrap();
    let (pa, pb) = (a.port(), b.port());
    let name = format!("Feed {}", std::process::id());
    let router = Router::new(&publisher, &name).unwrap();
    router.route(Some(&format!("127.0.0.1:{pa}")));
    let full = router.name().to_owned();
    let stop = Arc::new(AtomicBool::new(false));
    let feeder = {
        let stop = stop.clone();
        std::thread::spawn(move || {
            let (black, white) = (
                solid(160, 90, [0, 0, 0, 255]),
                solid(160, 90, [255, 255, 255, 255]),
            );
            while !stop.load(Ordering::Relaxed) {
                let _ = a.send(VideoFrame::rgba(160, 90, black.clone(), AlphaMode::Opaque));
                let _ = b.send(VideoFrame::rgba(160, 90, white.clone(), AlphaMode::Opaque));
                std::thread::sleep(Duration::from_millis(33));
            }
        })
    };
    // By name: a router that starts again is on another port.
    let input = Input::open(InputConfig::new(&full)).unwrap();
    let mut routed = 0;
    assert!(wait_for(&input, 16, &mut routed), "routed to A");
    // The router ends (its Node restarted): the input stays on A …
    drop(router);
    assert!(wait_for(&input, 16, &mut routed), "still on A");
    // … and follows the router that starts again under the same name, now routing to B.
    let again = Router::new(&publisher, &name).unwrap();
    again.route(Some(&format!("127.0.0.1:{pb}")));
    assert!(
        wait_for(&input, 235, &mut routed),
        "followed the router again, to B"
    );
    stop.store(true, Ordering::Relaxed);
    feeder.join().unwrap();
}

#[test]
fn a_router_started_again_on_its_port_is_followed_too() {
    // Within the first look (2 s), at the same address: it was taken for one that only
    // closed the connection, and never followed again.
    let publisher = Publisher::new(PublisherConfig::default()).unwrap();
    let a = Output::new(&publisher, OutputConfig::new("Cam A")).unwrap();
    let b = Output::new(&publisher, OutputConfig::new("Cam B")).unwrap();
    let (pa, pb) = (a.port(), b.port());
    let name = format!("Fixed {}", std::process::id());
    let router = Router::new(&publisher, &name).unwrap();
    let port = router.port();
    router.route(Some(&format!("127.0.0.1:{pa}")));
    let stop = Arc::new(AtomicBool::new(false));
    let feeder = {
        let stop = stop.clone();
        std::thread::spawn(move || {
            let (black, white) = (
                solid(160, 90, [0, 0, 0, 255]),
                solid(160, 90, [255, 255, 255, 255]),
            );
            while !stop.load(Ordering::Relaxed) {
                let _ = a.send(VideoFrame::rgba(160, 90, black.clone(), AlphaMode::Opaque));
                let _ = b.send(VideoFrame::rgba(160, 90, white.clone(), AlphaMode::Opaque));
                std::thread::sleep(Duration::from_millis(33));
            }
        })
    };
    let input = Input::open(InputConfig::new(&format!("127.0.0.1:{port}"))).unwrap();
    let mut routed = 0;
    assert!(wait_for(&input, 16, &mut routed), "routed to A");
    drop(router);
    // (Its port free again a moment after: under the whole suite's load, not at once.)
    let mut tries = 0;
    let again = loop {
        match Router::on_port(&publisher, &name, port) {
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse && tries < 40 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(50));
            }
            r => break r.unwrap(),
        }
    };
    again.route(Some(&format!("127.0.0.1:{pb}")));
    assert!(wait_for(&input, 235, &mut routed), "followed again, to B");
    stop.store(true, Ordering::Relaxed);
    feeder.join().unwrap();
}

/// The router's target restarts (resume/1): the input starts again from the router, not
/// with a fast reconnect to the target's address, so a later route still reaches it
#[test]
fn a_routed_input_whose_target_restarts_follows_the_next_route() {
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let feed = |out: Arc<Output>, px: [u8; 4], stop: Arc<AtomicBool>| {
        std::thread::spawn(move || {
            let pic = solid(160, 90, px);
            while !stop.load(Ordering::Relaxed) {
                let _ = out.send(VideoFrame::rgba(160, 90, pic.clone(), AlphaMode::Opaque));
                std::thread::sleep(Duration::from_millis(33));
            }
        })
    };
    let (black, white) = ([0, 0, 0, 255], [255, 255, 255, 255]);
    let pa = free_port();
    let cfg_a = OutputConfig {
        port: pa,
        ..OutputConfig::new("Cam A")
    };
    let a = Arc::new(Output::new(&publisher, cfg_a.clone()).unwrap());
    let b = Arc::new(Output::new(&publisher, OutputConfig::new("Cam B")).unwrap());
    let pb = b.port();
    let (stop_a, stop_b) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    let feed_a = feed(a.clone(), black, stop_a.clone());
    let feed_b = feed(b, white, stop_b.clone());
    let router = Router::new(&publisher, "Restarts").unwrap();
    router.route(Some(&format!("127.0.0.1:{pa}")));
    let input = Input::open(InputConfig::new(&format!("127.0.0.1:{}", router.port()))).unwrap();
    let mut routed = 0;
    assert!(wait_for(&input, 16, &mut routed), "routed to A");
    std::thread::sleep(Duration::from_millis(500)); // ndi_version: resume/1 on
    // A restarts: announced, gone, back on its port.
    stop_a.store(true, Ordering::Relaxed);
    feed_a.join().unwrap();
    Arc::try_unwrap(a)
        .ok()
        .unwrap()
        .close(Departure::Restart { retry_ms: 100 });
    let end = Instant::now() + Duration::from_secs(3);
    loop {
        assert!(Instant::now() < end, "A's session lost");
        if let Some(InputEvent::State(ConnectionState::Lost(_))) =
            input.recv(Duration::from_millis(50))
        {
            break;
        }
    }
    std::thread::sleep(Duration::from_millis(400));
    let a = Arc::new(Output::new(&publisher, cfg_a).unwrap());
    let stop_a = Arc::new(AtomicBool::new(false));
    let feed_a = feed(a, black, stop_a.clone());
    assert!(wait_for(&input, 16, &mut routed), "on A again");
    // Switched: the input, through the router again, follows.
    router.route(Some(&format!("127.0.0.1:{pb}")));
    assert!(
        wait_for(&input, 235, &mut routed),
        "followed the router to B"
    );
    for s in [&stop_a, &stop_b] {
        s.store(true, Ordering::Relaxed);
    }
    feed_a.join().unwrap();
    feed_b.join().unwrap();
}

/// Switched between two sources again and again on a busy machine, an input
/// never shows a picture of the source it left after the first of the one it went to.
/// (A link's reader that handed over one more picture just after the switch had it
/// stamped with the new session's number: 1 switch in 30, 10 in 30 under load.)
fn old_source_strays(machine: bool) -> (usize, usize) {
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let a = Output::new(&publisher, OutputConfig::new("Cam A")).unwrap();
    let b = Output::new(&publisher, OutputConfig::new("Cam B")).unwrap();
    let (pa, pb) = (a.port(), b.port());
    let router = Router::new(&publisher, "Feed").unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let feeder = {
        let stop = stop.clone();
        std::thread::spawn(move || {
            let (w, h) = (160, 90);
            let black = solid(w, h, [0, 0, 0, 255]);
            let white = solid(w, h, [255, 255, 255, 255]);
            while !stop.load(Ordering::Relaxed) {
                let _ = a.send(VideoFrame::rgba(w, h, black.clone(), AlphaMode::Opaque));
                let _ = b.send(VideoFrame::rgba(w, h, white.clone(), AlphaMode::Opaque));
                std::thread::sleep(Duration::from_millis(8));
            }
        })
    };
    // A busy machine: the race needs the old reader to be a moment behind. Four busy
    // threads, not one per core: the timing tests beside it suffered; it
    // runs in the real-time group, one at a time with the lanes' tests.
    let busy: Vec<_> = (0..std::thread::available_parallelism().map_or(4, |n| n.get().min(4)))
        .map(|_| {
            let stop = stop.clone();
            std::thread::spawn(move || {
                let mut x = 1u64;
                while !stop.load(Ordering::Relaxed) {
                    x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
                    std::hint::black_box(x);
                }
            })
        })
        .collect();
    router.route(Some(&format!("127.0.0.1:{pa}")));
    let input = Input::open(InputConfig {
        // Over shared memory (this machine's way), or the connection alone (as from
        // another machine).
        machine,
        ..InputConfig::new(&format!("127.0.0.1:{}", router.port()))
    })
    .unwrap();
    let mut routed = 0;
    assert!(
        wait_for(&input, 16, &mut routed),
        "the first source: A, black"
    );
    // Black is A (luma about 16), white is B (about 235).
    let is_b = |p: &[u8]| p.iter().map(|&v| v as i64).sum::<i64>() / p.len().max(1) as i64 > 125;
    let (mut strays, mut switches) = (0, 0);
    let mut to_b = true;
    for _ in 0..40 {
        let target: std::net::SocketAddr = format!("127.0.0.1:{}", if to_b { pb } else { pa })
            .parse()
            .unwrap();
        router.route(Some(&target.to_string()));
        // From where the input says it is routed there: once the new source shows, the
        // old one never again. (Pictures before that are the old source's by right: on
        // a busy machine the switch itself can take a while.)
        let give_up = Instant::now() + Duration::from_secs(5);
        let (mut there, mut arrived) = (false, None::<Instant>);
        while Instant::now() < give_up
            && arrived.is_none_or(|t| t.elapsed() < Duration::from_millis(250))
        {
            match input.recv(Duration::from_millis(20)) {
                Some(InputEvent::State(ConnectionState::Routed { addr, .. })) if addr == target => {
                    there = true
                }
                Some(InputEvent::Video(v)) if there => {
                    if is_b(&v.picture.planes[0].data) == to_b {
                        arrived.get_or_insert_with(Instant::now);
                    } else if arrived.is_some() {
                        strays += 1;
                    }
                }
                _ => {}
            }
        }
        if arrived.is_some() {
            switches += 1;
        }
        to_b = !to_b;
    }
    stop.store(true, Ordering::Relaxed);
    feeder.join().unwrap();
    for t in busy {
        t.join().unwrap();
    }
    eprintln!(
        "machine {machine}: {strays} strays, {switches} switches, via {:?}",
        input.stats().via
    );
    (strays, switches)
}

#[test]
fn no_picture_of_the_old_source_after_the_new_ones_first() {
    for machine in [true, false] {
        let (strays, switches) = old_source_strays(machine);
        assert!(
            switches >= 36,
            "machine {machine}: only {switches} of 40 switches arrived"
        );
        assert_eq!(
            strays, 0,
            "machine {machine}: pictures of the old source after the new one's first"
        );
    }
}

#[test]
fn a_router_set_starts_switches_and_ends_routers_as_its_setting_says() {
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let mut set = RouterSet::new(&publisher);
    let (lobby, stage) = (
        format!("Lobby {}", std::process::id()),
        format!("Stage {}", std::process::id()),
    );
    let mut want = RoutersSetting::default();
    want.set("list", &format!("{lobby}=127.0.0.1:1000; {stage}="))
        .unwrap();
    set.apply(&want.routers);
    assert_eq!(set.len(), 2, "both started");
    let r = set.get(&lobby.to_uppercase()).expect("found in any case");
    assert!(r.name().ends_with(&format!("({lobby})")));
    assert_eq!(r.wanted().as_deref(), Some("127.0.0.1:1000"));
    let port = r.port();
    assert_eq!(set.get(&stage).unwrap().wanted(), None, "nowhere yet");
    // Switched: the same router (its port), now routing elsewhere.
    want.set("route", &format!("{lobby}=127.0.0.1:2000"))
        .unwrap();
    set.apply(&want.routers);
    let r = set.get(&lobby).unwrap();
    assert_eq!(r.port(), port, "switched, not started again");
    assert_eq!(r.wanted().as_deref(), Some("127.0.0.1:2000"));
    // Stage gone, Lobby renamed in case only: Stage ends, Lobby starts again under its
    // new name, still routing where it was.
    let upper = lobby.to_uppercase();
    want.set("list", &format!("{upper}=127.0.0.1:2000"))
        .unwrap();
    set.apply(&want.routers);
    assert_eq!(set.len(), 1, "stage ended");
    assert!(set.get(&stage).is_none());
    let r = set.get(&lobby).unwrap();
    assert!(r.name().ends_with(&format!("({upper})")), "{}", r.name());
    assert_eq!(r.wanted().as_deref(), Some("127.0.0.1:2000"));
    // None left.
    set.apply(&[]);
    assert!(set.is_empty());
}

/// Two entries whose names differ only in a non-ASCII letter's case are one router, the
/// first entry's: it is not switched back and forth at every call.
#[test]
fn a_router_named_twice_in_any_case_keeps_the_first_entrys_source() {
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let mut set = RouterSet::new(&publisher);
    let id = std::process::id();
    let want = vec![
        (format!("Salle É {id}"), "127.0.0.1:1000".to_owned()),
        (format!("Salle é {id}"), "127.0.0.1:2000".to_owned()),
    ];
    for _ in 0..2 {
        set.apply(&want);
        assert_eq!(set.len(), 1);
        let r = set.get(&want[0].0).unwrap();
        assert_eq!(r.wanted().as_deref(), Some("127.0.0.1:1000"));
    }
}

/// Each router's state: running with its full name and port, or failed with why and when
/// it is tried again (not before: the wait holds across calls).
#[test]
fn a_router_set_reports_each_routers_state() {
    use idn_open_protocol::api::RouterState;
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let mut set = RouterSet::new(&publisher);
    let good = format!("Hall {}", std::process::id());
    // (A control character: refused by the network name's check, set past the setting's.)
    let bad = "Bad\u{1}name".to_owned();
    let want = RoutersSetting {
        routers: vec![(good.clone(), String::new()), (bad.clone(), String::new())],
    };
    set.apply(&want.routers);
    let states = set.states();
    assert_eq!(states.len(), 2, "{states:?}");
    let running = states
        .iter()
        .find(|(n, _)| *n == good)
        .expect("the good one");
    match &running.1 {
        RouterState::Running { full_name, port } => {
            assert!(full_name.ends_with(&format!("({good})")));
            assert_eq!(*port, set.get(&good).unwrap().port());
        }
        s => panic!("not running: {s:?}"),
    }
    let failed = states.iter().find(|(n, _)| *n == bad).expect("the bad one");
    let RouterState::Failed { error, retry } = &failed.1 else {
        panic!("not failed: {:?}", failed.1);
    };
    assert!(!error.is_empty());
    assert!(*retry > Instant::now(), "a wait before the next try");
    // Called again at once: not tried again yet, the same wait.
    set.apply(&want.routers);
    let again = set.states();
    assert!(
        again.contains(&(bad.clone(), failed.1.clone())),
        "{again:?}"
    );
    // Taken out of the setting: no state left for it.
    set.apply(&[(good.clone(), String::new())]);
    assert_eq!(set.states().len(), 1);
    set.apply(&[]);
    assert!(set.states().is_empty());
}

/// What a receiver is sent by a router (§1.8): `ndi_routing` in a control message, a small
/// picture after it, and each later route in a metadata message, with no picture.
#[test]
fn a_router_sends_a_receiver_on_in_the_spec_s_messages() {
    use idn_open_protocol::frame::{Frame, Limits, kind, read_frame};
    use idn_open_protocol::media::VideoHeader;
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let router = Router::new(&publisher, "Feed").unwrap();
    router.route(Some("127.0.0.1:1000"));
    let mut s = std::net::TcpStream::connect(("127.0.0.1", router.port())).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut next = || -> Frame {
        read_frame(&mut s, &Limits::default())
            .unwrap()
            .expect("the router stays connected")
    };
    // The next route, whatever else (its version) comes before it.
    let route = |next: &mut dyn FnMut() -> Frame| loop {
        let f = next();
        assert_ne!(f.kind, kind::VIDEO, "a picture before the route");
        let e = f
            .text_payload()
            .ok()
            .and_then(idn_open_protocol::xml::parse)
            .filter(|e| e.name == "ndi_routing");
        if let Some(e) = e {
            break (f.kind, e);
        }
    };
    let (k, e) = route(&mut next);
    assert_eq!(k, kind::CONTROL);
    assert_eq!(e.attr("ip"), Some("127.0.0.1:1000"));
    assert_eq!(e.attr("version"), Some("embedded_v4"));
    assert!(e.attr("name").is_some());
    let picture = next();
    assert_eq!(picture.kind, kind::VIDEO);
    let h = VideoHeader::parse(&picture.ext).unwrap();
    assert_eq!((h.width, h.height, h.fourcc), (16, 8, *b"SHQ2"));
    router.route(Some("127.0.0.1:2000"));
    let (k, e) = route(&mut next);
    assert_eq!(k, kind::METADATA);
    assert_eq!(e.attr("ip"), Some("127.0.0.1:2000"));
}
