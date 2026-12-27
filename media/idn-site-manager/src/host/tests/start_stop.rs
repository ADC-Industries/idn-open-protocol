//! The start and the stop: what refuses a start, what a failed part leaves running, a stop
//! that waits for nobody, a start right after it.

use super::*;

/// A link that can't start (its UDP port taken) takes nothing with it: the site's MQTT runs
/// with the API, and the audit, the update manager's lines too, goes into the store's table.
#[test]
fn a_link_that_fails_to_start_leaves_mqtt_and_the_audit() {
    let taken = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let dir = idn_common::testing::TempDir::new("idn-sm-link-failed");
    let site = start(
        Config {
            discovery_port: idn_common::testing::test_port(),
            api_port: Some(0),
            announce: false,
            link: Some(LinkComponent {
                http: "127.0.0.1:0".parse().unwrap(),
                api_key: "test-key-0123456789abcdef0123456789".into(),
                server: crate::link::server::Config {
                    door: crate::link::server::Door::Own(taken.local_addr().unwrap()),
                    ..Default::default()
                },
            }),
            ..Config::new(dir.to_path_buf())
        },
        |_| {},
    )
    .expect("the site starts without its link");
    assert!(site.link_error().is_some() && site.link().is_none());
    use crate::typed::SiteCommand;
    let mqtt = SiteCommand::Mqtt {
        on: Some(false),
        listen: None,
    };
    site.run("admin", &mqtt).expect("the broker is there");
    let state = site.state_of_tests();
    state.updates.set_release_keys(&[], "admin").unwrap();
    let audit = state.users.audit_log(50);
    for action in ["mqtt", "release.keys"] {
        let line = audit.iter().find(|e| {
            e["action"]
                .as_str()
                .is_some_and(|a| a.rsplit('/').next() == Some(action))
        });
        let line = line.unwrap_or_else(|| panic!("{action} is audited: {audit:?}"));
        assert!(line["seq"].as_u64().is_some(), "in the table: {line}");
    }
    assert!(!dir.join(crate::users::AUDIT_FILE).exists());
    drop(state);
    site.stop();
}

/// The store the program names is the site's: one a full Site Manager can't keep its state
/// in is refused by its name, not passed over.
#[test]
fn the_store_the_program_names_is_used() {
    let d = idn_common::testing::TempDir::new("idn-sm-store-named");
    let (dir, other) = (d.join("site"), d.join("other.redb"));
    let at = Some(idn_store::Backend::Redb(other.clone()));
    let e = start(on_folder(&dir, at), |_| {}).err().expect("refused");
    assert!(e.to_string().contains("store.at"), "{e}");
    assert!(!dir.exists() && !other.exists(), "nothing made");
    let own = Some(idn_store::Backend::Redb(dir.join("site.redb")));
    let site = start(on_folder(&dir, own), |_| {}).unwrap();
    site.stop();
    assert!(dir.join("site.redb").is_file());
}

/// A start that must find its site makes none in an empty folder; a new site is said to be
/// one, and one that lost its store isn't started as a site nobody was ever revoked from.
#[test]
fn a_site_that_is_not_there_is_not_made_anew() {
    let d = idn_common::testing::TempDir::new("idn-sm-existing");
    let dir = d.join("site");
    let e = start_existing(on_folder(&dir, None), |_| {})
        .err()
        .expect("refused");
    assert_eq!(
        idn_common::code::code_of(&e),
        idn_common::code::Code::NoSite
    );
    assert!(!dir.exists(), "nothing made");
    let site = start(on_folder(&dir, None), |_| {}).unwrap();
    assert!(site.new_site());
    site.stop();
    let site = start_existing(on_folder(&dir, None), |_| {}).unwrap();
    assert!(!site.new_site());
    site.stop();
    // Its stop doesn't make the file anew when it is gone.
    let site = start(on_folder(&dir, None), |_| {}).unwrap();
    let (file, aside) = (dir.join("site.redb"), d.join("aside.redb"));
    #[cfg(unix)]
    std::fs::rename(&file, &aside).unwrap();
    site.stop();
    #[cfg(unix)]
    {
        assert!(!file.exists());
        let e = start(on_folder(&dir, None), |_| {}).err().expect("refused");
        assert!(e.to_string().contains("store is missing"), "{e}");
        assert!(!file.exists());
        let until = std::time::Instant::now() + Duration::from_secs(60);
        super::super::handle::wait_closed(&aside, until, None);
        std::fs::rename(&aside, &file).unwrap();
        start(on_folder(&dir, None), |_| {}).unwrap().stop();
    }
    #[cfg(not(unix))]
    let _ = (file, aside);
}

/// The name of its log lines: its own setting with the link component or without, else the
/// link component's.
#[test]
fn its_log_name_needs_no_link_component() {
    let named = |own: Option<&str>, link: Option<&str>| {
        Config {
            discovery_port: 0,
            announce: false,
            log_name: own.map(str::to_owned),
            link: link.map(|n| LinkComponent {
                http: ([127, 0, 0, 1], 0).into(),
                api_key: String::new(),
                server: crate::link::server::Config {
                    log_name: Some(n.to_owned()),
                    ..Default::default()
                },
            }),
            ..Config::new(std::path::PathBuf::new())
        }
        .log_name()
    };
    assert_eq!(named(None, None), None);
    assert_eq!(named(Some("acme"), None).as_deref(), Some("acme"));
    assert_eq!(named(None, Some("link")).as_deref(), Some("link"));
    assert_eq!(named(Some("acme"), Some("link")).as_deref(), Some("acme"));
}

/// Stopped with machines connected, then started again on the same folder at once: the
/// store is closed when `stop` returns (a host turning the site off and on).
#[test]
fn stopped_with_machines_connected_it_starts_again_at_once() {
    restart_with_machines(false, false, 0);
}
/// The same with the link component, stopped from inside a host's async
/// runtime.
#[test]
fn stopped_in_a_hosts_runtime_with_machines_connected_it_starts_again_at_once() {
    restart_with_machines(false, true, 1);
}

/// As a host runs it: the link component with QUIC, a stream service, its own
/// membership, stopped on a runtime's blocking thread.
#[test]
fn stopped_as_a_host_stops_it_with_machines_connected_it_starts_again_at_once() {
    restart_with_machines(false, true, 3);
}

/// Four machines joined and online, a few changes, stopped (`mode` 0: from a plain
/// thread; 1: inside a multi-thread runtime; 2: a current-thread one; 3: as 1 on a
/// blocking thread, with QUIC, a stream service and the host's own membership) and
/// started again on the same folder.
fn restart_with_machines(voice: bool, link: bool, mode: u8) {
    use crate::typed::SiteCommand;
    use idn_open_protocol::trust::{DeviceRole, Enrollment, EnrollmentConfig};
    let dir = idn_common::testing::TempDir::new("idn-sm-host-restart");
    // The link's HTTP on one fixed port: the second start must get the same one back.
    let http_port = idn_common::testing::test_port();
    let cfg = || Config {
        discovery_port: idn_common::testing::test_port(),
        api_port: Some(idn_common::testing::test_port()),
        announce: false,
        open_new_site: Some(Duration::from_secs(60)),
        password: Some("a-long-site-password".into()),
        voice,
        link: link.then(|| LinkComponent {
            http: format!("127.0.0.1:{http_port}").parse().unwrap(),
            api_key: "test-key-0123456789abcdef0123456789".into(),
            server: crate::link::server::Config {
                door: if mode == 3 {
                    crate::link::server::Door::Own("127.0.0.1:0".parse().unwrap())
                } else {
                    crate::link::server::Door::None
                },
                ..Default::default()
            },
        }),
        ..Config::new(dir.to_path_buf())
    };
    let site = start(cfg(), |_| {}).expect("it starts");
    let own_dir = idn_common::testing::TempDir::new("idn-sm-host-restart-own");
    let own = (mode == 3).then(|| {
        site.link()
            .unwrap()
            .serve_streams("host.test", idn_link::stream::Class::Normal, |_| {})
            .unwrap();
        site.join_own_site(&own_dir, "Server", DeviceRole::App)
            .expect("its own membership")
    });
    let mut devs = Vec::new();
    let mut at = site.events(0).next;
    for n in 0..4 {
        let ddir = idn_common::testing::TempDir::new("idn-sm-host-restart-dev");
        let dev = Enrollment::start(EnrollmentConfig {
            discovery_server: format!("127.0.0.1:{}", site.discovery_port()),
            state_dir: ddir.to_path_buf(),
            name: format!("PC {n}"),
            role: if n == 3 {
                DeviceRole::Output
            } else {
                DeviceRole::App
            },
            passphrase: None,
        })
        .unwrap();
        let mut wait_for = |what: &str, pick: &dyn Fn(&SiteEvent) -> Option<String>| {
            let end = std::time::Instant::now() + Duration::from_secs(15);
            while std::time::Instant::now() < end {
                let got = site.events_wait(at, Duration::from_millis(500));
                at = got.next;
                if let Some(x) = got.events.iter().find_map(|e| pick(&e.event)) {
                    return x;
                }
            }
            panic!("no {what} event");
        };
        let id = wait_for("join_requested", &|e| match e {
            SiteEvent::JoinRequested { id, .. } => Some(id.to_string()),
            _ => None,
        });
        site.run(
            "admin",
            &SiteCommand::Approve {
                id: id.parse().unwrap(),
                // One named as it is approved (it has no Node to name: the naming's
                // tries must not keep the site open past the stop).
                name: (n == 3).then(|| "Renamed".to_owned()),
            },
        )
        .expect("approved");
        wait_for("online", &|e| {
            matches!(e, SiteEvent::DeviceOnline { .. }).then(String::new)
        });
        devs.push((ddir, dev));
    }
    // A few changes as a host makes them: join codes, a pairing relay marked and not.
    let fp = site.authority().devices()[0].fingerprint.clone();
    for on in [true, false, true] {
        site.run("admin", &SiteCommand::JoinCode { cancel: None })
            .expect("a join code");
        site.run(
            "admin",
            &SiteCommand::Relay {
                fingerprint: fp.clone(),
                on,
            },
        )
        .expect("marked");
    }
    std::thread::sleep(Duration::from_secs(2));
    let t = std::time::Instant::now();
    let again = match mode {
        0 => {
            site.stop();
            start(cfg(), |_| {})
        }
        m => {
            let rt = if m != 2 {
                tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()
            } else {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
            }
            .unwrap();
            if m == 3 {
                // Its calls on the runtime's blocking threads, as a host's handlers make
                // them, the last a moment before the stop.
                let site = Arc::new(site);
                let (s2, fp2) = (site.clone(), fp.clone());
                rt.block_on(async {
                    tokio::task::spawn_blocking(move || {
                        for on in [false, true] {
                            s2.run(
                                "admin",
                                &SiteCommand::Relay {
                                    fingerprint: fp2.clone(),
                                    on,
                                },
                            )
                            .expect("marked");
                        }
                        s2.device_health();
                        s2.voice_info();
                    })
                    .await
                    .unwrap()
                });
                std::thread::sleep(Duration::from_secs(1));
                let site = Arc::try_unwrap(site).ok().expect("the only handle");
                let t = std::time::Instant::now();
                rt.block_on(async {
                    tokio::task::spawn_blocking(move || site.stop())
                        .await
                        .unwrap()
                });
                assert!(
                    t.elapsed() < Duration::from_secs(3),
                    "the stop waited for its database: {:?}",
                    t.elapsed()
                );
            } else {
                rt.block_on(async { site.stop() });
            }
            let r = start(cfg(), |_| {});
            drop(own);
            r
        }
    };
    let stopped = t.elapsed();
    assert!(
        stopped < Duration::from_secs(5),
        "the stop waited for its database: {stopped:?}"
    );
    assert!(
        again.is_ok(),
        "started again at once (the stop took {stopped:?}): {:?}",
        again.err()
    );
    let again = again.unwrap();
    // With its link component, on the same port: a start that goes on without the link
    // says so only here.
    if link {
        assert_eq!(again.link_error(), None, "the link started again");
        assert_eq!(again.link_http().map(|a| a.port()), Some(http_port));
        assert!(again.link().is_some());
    }
    again.stop();
}

/// A part of the stop that is held up is waited for only so long, and goes on by itself;
/// one that ends is not waited for longer than it takes, a panic in it included.
#[test]
fn a_part_held_up_does_not_hold_the_stop() {
    use super::super::handle::done_by;
    use std::time::Instant;
    let (go, held) = std::sync::mpsc::channel::<()>();
    let from = Instant::now();
    let part = Box::new(move || {
        let _ = held.recv();
    });
    assert!(!done_by(from, part));
    assert!(from.elapsed() < Duration::from_secs(10));
    drop(go);
    let until = Instant::now() + Duration::from_secs(60);
    assert!(done_by(until, Box::new(|| {})));
    assert!(done_by(until, Box::new(|| panic!("a part that panics"))));
    assert!(Instant::now() < until);
}

/// A `say` that panics ends neither the start nor the events thread.
#[test]
fn a_hosts_say_that_panics_ends_nothing() {
    let dir = idn_common::testing::TempDir::new("idn-sm-host-say");
    let say = |_: String| panic!("standard error is gone");
    startup::guarded(say)("a line".into());
    let site = start(alone(&dir), say).expect("it starts");
    std::thread::sleep(Duration::from_millis(1200));
    assert!(!site.events.as_ref().unwrap().is_finished());
    site.stop();
}

/// A thread that waits for events ends as the Site Manager stops, and doesn't keep its
/// database open.
#[test]
fn an_events_reader_ends_with_the_stop() {
    let dir = idn_common::testing::TempDir::new("idn-sm-host-reader");
    let site = start(alone(&dir), |_| {}).expect("it starts");
    let reader = site.events_reader();
    let from = site.events(u64::MAX).next;
    assert!(reader.wait(from, Duration::from_millis(50)).is_some());
    let waits = std::thread::spawn({
        let reader = reader.clone();
        move || {
            let mut next = from;
            while let Some(got) = reader.wait(next, Duration::from_secs(60)) {
                next = got.next;
            }
        }
    });
    std::thread::sleep(Duration::from_millis(100));
    let t = std::time::Instant::now();
    site.stop();
    waits.join().unwrap();
    assert!(t.elapsed() < Duration::from_secs(20), "{:?}", t.elapsed());
    assert!(reader.wait(from, Duration::ZERO).is_none());
    // The folder is free again at once.
    start(alone(&dir), |_| {}).expect("it starts again").stop();
}

/// What `host::start` can't do is refused by name: an endpoint of its own in the link
/// component fails the start (and leaves the folder free), a blank key the link alone.
#[test]
fn an_endpoint_and_a_blank_key_are_refused() {
    let dir = idn_common::testing::TempDir::new("idn-sm-host-refused");
    let http = "127.0.0.1:0".parse().unwrap();
    let mut link = LinkComponent::new(http, "test-key-0123456789abcdef0123456789");
    link.server.endpoint = Some(Default::default());
    let cfg = |link| Config {
        link: Some(link),
        ..alone(&dir)
    };
    let e = start(cfg(link), |_| {}).err().expect("refused");
    assert!(e.to_string().contains("endpoint"), "{e}");
    let site = start(cfg(LinkComponent::new(http, "  ")), |_| {}).expect("the site runs");
    assert!(site.link().is_none());
    let why = site.link_error().expect("the link doesn't");
    assert!(why.contains("key"), "{why}");
    site.stop();
}
