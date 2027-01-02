use super::*;

#[test]
fn server_names_are_looked_up_again_on_connect() {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let addr = server_addr(&format!("localhost:{port}")).unwrap();
    assert!(
        NAMES
            .lock_ok()
            .iter()
            .any(|(a, n)| *a == addr && n.starts_with("localhost"))
    );
    // An address given as one isn't remembered.
    server_addr(&format!("127.0.0.1:{port}")).unwrap();
    assert!(!NAMES.lock_ok().iter().any(|(_, n)| n.starts_with("127.")));
    assert!(connect_server(addr, Duration::from_secs(2)).is_ok());
}

/// A server that vanishes is noticed on a registration and on a source list's connection, on
/// a quiet one and on one with something on its way.
#[cfg(target_os = "linux")]
#[test]
fn a_server_that_vanishes_is_noticed() {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let noticed = |s: &TcpStream| {
        let s = socket2::SockRef::from(s);
        assert!(s.keepalive().unwrap());
        assert_eq!(
            s.tcp_user_timeout().unwrap(),
            Some(crate::transport::UNACKNOWLEDGED)
        );
    };
    let p = Published {
        name: "HOST (Test)".into(),
        port: 5961,
        groups: vec!["public".into()],
        routing: false,
        idn_ext: None,
    };
    noticed(&register_source(addr, &p).unwrap());
    noticed(SourceWatcher::connect(addr).unwrap().r.r.get_ref());
}

/// A reader that delivers its data in pieces, with a timeout after each piece.
struct Stutter(Vec<Vec<u8>>);
impl io::Read for Stutter {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.0.first_mut() {
            None => Ok(0),
            Some(p) if p.is_empty() => {
                self.0.remove(0);
                Err(io::ErrorKind::WouldBlock.into())
            }
            Some(p) => {
                let n = p.len().min(buf.len());
                buf[..n].copy_from_slice(&p[..n]);
                p.drain(..n);
                Ok(n)
            }
        }
    }
}

#[test]
fn a_timeout_mid_message_loses_nothing() {
    // "<a/>" then "<bc/>", split mid-message by a timeout.
    let mut r = MsgReader::new(Stutter(vec![b"<a/>\0<b".to_vec(), b"c/>\0".to_vec()]));
    assert_eq!(r.read_msg().unwrap().unwrap(), b"<a/>");
    assert_eq!(r.read_msg().unwrap_err().kind(), io::ErrorKind::WouldBlock);
    assert_eq!(r.read_msg().unwrap().unwrap(), b"<bc/>");
    assert_eq!(r.read_msg().unwrap_err().kind(), io::ErrorKind::WouldBlock);
    assert!(
        r.read_msg().unwrap().is_none(),
        "then the end of the stream"
    );
}

#[test]
fn base64_roundtrip_and_rfc_vectors() {
    for (i, o) in [
        ("", ""),
        ("f", "Zg=="),
        ("fo", "Zm8="),
        ("foo", "Zm9v"),
        ("foobar", "Zm9vYmFy"),
    ] {
        assert_eq!(base64_encode(i.as_bytes()), o);
        assert_eq!(base64_decode(o.as_bytes()).unwrap(), i.as_bytes());
    }
    assert!(base64_decode(b"Zg=").is_none());
    assert!(base64_decode(b"Zg==Zg==").is_none());
}

#[test]
fn obfuscation_restarts_and_uses_125_bytes() {
    let long = "x".repeat(300);
    let enc = obfuscate(&long);
    let raw = base64_decode(enc.as_bytes()).unwrap();
    assert_eq!(raw[0] ^ b'x', TABLE_K[0]);
    assert_eq!(raw[125] ^ b'x', TABLE_K[0]);
    assert_eq!(deobfuscate(enc.as_bytes()).unwrap(), long);
    assert_eq!(
        deobfuscate(obfuscate("<compatible/>").as_bytes()).unwrap(),
        "<compatible/>"
    );
}

#[test]
fn source_messages() {
    let e = source_element("SND (LAB)", "10.0.0.5", 5961, &["public".into()], "");
    assert_eq!(
        e.to_xml(),
        "<source><name>SND (LAB)</name><metadata/><address>10.0.0.5</address><port>5961</port><groups><group>public</group></groups></source>"
    );
    let add = Element::new("add_source").with_child(e).to_xml();
    let SourceChange::Added(s) = parse_source_message(add.as_bytes()).unwrap() else {
        panic!()
    };
    assert_eq!(s.socket_addr(), Some("10.0.0.5:5961".parse().unwrap()));
}

#[test]
fn connect_command_roundtrip() {
    let c = connect_command("abc", "SND (LAB)");
    let p = xml::parse(&c.to_xml()).unwrap();
    assert_eq!(parse_connect_command(&p, "abc"), Some("SND (LAB)"));
    assert_eq!(parse_connect_command(&p, "other"), None);
}

/// A server that answers every connection with `piece`, over and over, for 5 s.
fn trickling_server(piece: &'static [u8]) -> SocketAddr {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    std::thread::spawn(move || {
        for mut s in l.incoming().flatten() {
            std::thread::spawn(move || {
                let end = Instant::now() + Duration::from_secs(5);
                while Instant::now() < end && s.write_all(piece).is_ok() {
                    std::thread::sleep(Duration::from_millis(50));
                }
            });
        }
    });
    addr
}

#[test]
fn query_and_hello_keep_their_whole_timeout() {
    // Messages that are never the list, and a reply that never ends: each read is
    // quick, but the stated timeout still ends the wait.
    let t = Duration::from_millis(300);
    let start = Instant::now();
    assert!(query_sources(trickling_server(b"<other/>\0"), t).is_err());
    assert!(start.elapsed() < Duration::from_secs(2), "query held");
    let start = Instant::now();
    let hello = Session::connect(trickling_server(b"x"), Subject::Receiver, Role::Listener, t);
    assert!(hello.is_err());
    assert!(start.elapsed() < Duration::from_secs(2), "hello held");
}

#[test]
fn msg_reader_splits() {
    let data = b"<a/>\0<b/>\0".to_vec();
    let mut r = MsgReader::new(&data[..]);
    assert_eq!(r.read_msg().unwrap().unwrap(), b"<a/>");
    assert_eq!(r.read_msg().unwrap().unwrap(), b"<b/>");
    assert!(r.read_msg().unwrap().is_none());
}

#[test]
fn connect_commands_are_bounded_and_only_kept_when_declared() {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    std::thread::spawn(move || super::super::ds_server::serve(l));
    let control = Advertiser::receiver(addr, "RCV (CONTROL)", "video", &[], true);
    let monitor_only = Advertiser::receiver(addr, "RCV (MONITOR)", "video", &[], false);
    let end = std::time::Instant::now() + Duration::from_secs(5);
    while !(control.connected.load(std::sync::atomic::Ordering::Relaxed)
        && monitor_only
            .connected
            .load(std::sync::atomic::Ordering::Relaxed))
        && std::time::Instant::now() < end
    {
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut l = Session::connect(
        addr,
        Subject::Receiver,
        Role::Listener,
        Duration::from_secs(3),
    )
    .unwrap();
    for i in 0..50 {
        for a in [&control, &monitor_only] {
            l.send(&connect_command(&a.receiver_id, &format!("SRC ({i})")))
                .unwrap();
        }
    }
    std::thread::sleep(Duration::from_millis(800));
    let drain = |a: &Advertiser| -> Vec<String> {
        let rx = a.connect.lock_ok();
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    };
    let kept = drain(&control);
    assert_eq!(kept.len(), Advertiser::CONNECT_KEPT);
    assert_eq!(kept[0], "SRC (0)");
    assert!(
        drain(&monitor_only).is_empty(),
        "no connect declared, nothing kept"
    );
}

#[test]
fn server_addresses_with_and_without_ports() {
    for (given, want) in [
        ("10.0.0.5", "10.0.0.5:5959"),
        ("10.0.0.5:6000", "10.0.0.5:6000"),
        ("::1", "[::1]:5959"),
        ("[::1]", "[::1]:5959"),
        ("[::1]:6000", "[::1]:6000"),
    ] {
        assert_eq!(
            server_addr(given).unwrap(),
            want.parse().unwrap(),
            "{given}"
        );
    }
}

#[test]
fn monitor_subscribers_are_capped() {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    std::thread::spawn(move || super::super::ds_server::serve(l));
    let a = Advertiser::receiver(addr, "RCV (WATCHED)", "video", &[], false);
    let end = std::time::Instant::now() + Duration::from_secs(5);
    while !a.connected.load(std::sync::atomic::Ordering::Relaxed) && std::time::Instant::now() < end
    {
        std::thread::sleep(Duration::from_millis(20));
    }
    a.set("connection-state", "connected");
    // Each listener connection gets its own listener id from the server.
    let mut listeners: Vec<Session> = (0..Advertiser::MAX_SUBSCRIBERS + 6)
        .map(|_| {
            let mut l = Session::connect(
                addr,
                Subject::Receiver,
                Role::Listener,
                Duration::from_secs(3),
            )
            .unwrap();
            l.send(
                &Element::new("monitor_request")
                    .with_attr("unsubscribe", "false")
                    .with_child(Element::new("receiver_id").with_text(&a.receiver_id))
                    .with_child(Element::new("listener_id"))
                    .with_child(Element::new("monitor_capabilities").with_child(
                        Element::new("property").with_attr("name", "connection-state"),
                    )),
            )
            .unwrap();
            l
        })
        .collect();
    std::thread::sleep(Duration::from_millis(800));
    let mut served = 0;
    for l in &mut listeners {
        l.set_timeout(Some(Duration::from_millis(100))).unwrap();
        if std::iter::from_fn(|| l.recv().ok().flatten())
            .flatten()
            .any(|m| m.name == "monitor_events")
        {
            served += 1;
        }
    }
    assert_eq!(served, Advertiser::MAX_SUBSCRIBERS);
}

/// A list server of a test's own, and its address.
fn list_server() -> SocketAddr {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    std::thread::spawn(move || super::super::ds_server::serve(l));
    addr
}

/// The IDN Node's list moves while the old one still answers: the source leaves that one and
/// is at the new one, its advertisement too; with none it is at neither.
#[test]
fn a_source_moves_with_the_nodes_list() {
    let (old, new) = (list_server(), list_server());
    let node = std::sync::Arc::new(super::super::ListAddress::new(Some(&old.to_string())));
    let list = ListServer::Node(node.clone());
    let source = |port| Published {
        name: format!("MOVER (Cam {port})"),
        port,
        groups: vec!["public".into()],
        routing: false,
        idn_ext: None,
    };
    let _follows = SourceRegistration::start(list.clone(), &source(15_971));
    let _stays = SourceRegistration::start(old, &source(15_972));
    let advert = Advertiser::receiver(list, "RCV (MOVER)", "video", &[], false);
    let connected = || advert.connected.load(std::sync::atomic::Ordering::Relaxed);
    let at = |server| {
        let mut ports: Vec<u16> = query_sources(server, Duration::from_secs(2))
            .unwrap_or_default()
            .iter()
            .map(|s| s.port)
            .collect();
        ports.sort_unstable();
        ports
    };
    let wait = |what: &str, f: &mut dyn FnMut() -> bool| {
        idn_common::testing::wait_for(what, Duration::from_secs(15), f)
    };
    wait("both at the first list", &mut || {
        at(old) == [15_971, 15_972] && connected()
    });
    node.set(Some(&new.to_string()));
    wait("the one that follows at the new list", &mut || {
        at(new) == [15_971] && at(old) == [15_972] && connected()
    });
    node.set(None);
    wait("signed off with no list", &mut || {
        at(new).is_empty() && at(old) == [15_972] && !connected()
    });
    node.set(Some(&old.to_string()));
    wait("signed up again", &mut || {
        at(old) == [15_971, 15_972] && connected()
    });
}

/// Whether the list answers: not known until it has once, then as its connection says; not
/// known either once there is no list.
#[test]
fn a_list_that_went_away_is_known() {
    let server = super::super::DiscoveryServer::start(0).unwrap();
    let port = server.port();
    let node = std::sync::Arc::new(super::super::ListAddress::new(Some(&format!(
        "127.0.0.1:{port}"
    ))));
    let list = ListServer::Node(node.clone());
    let a = Advertiser::receiver(list, "RCV (LIST)", "video", &[], false);
    let wait = |what: &str, want: Option<bool>| {
        idn_common::testing::wait_for(what, Duration::from_secs(15), || a.answers.get() == want)
    };
    wait("the list to answer", Some(true));
    drop(server);
    wait("the list to be gone", Some(false));
    let _server = super::super::DiscoveryServer::start(port).unwrap();
    wait("the list to be back", Some(true));
    node.set(None);
    wait("no list", None);

    // One that never took the connection isn't one that went away.
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let nobody = l.local_addr().unwrap();
    drop(l);
    let b = Advertiser::receiver(nobody, "RCV (NO LIST)", "video", &[], false);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(b.answers.get(), None);
}
