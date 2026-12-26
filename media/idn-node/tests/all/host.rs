//! The Node hosted in another program (`idn_node::host::start`; IDN as a server and
//! libraries, the UI in the host): it starts in this process, IDN's clients reach it on its
//! endpoint, its HTTP API answers, and it stops.

use crate::common;
use common::free_port;

use idn_common::code::Code;
use idn_node::host::{Config, Place, start};
use idn_open_protocol::node::Node;
use std::time::Duration;

#[test]
fn a_node_hosted_in_this_process_starts_answers_and_stops() {
    // SAFETY: before any thread of this test program reads the environment (this test is
    // the file's only one). No PTP on the host network from tests.
    unsafe { std::env::set_var("IDN_CLOCK", "off") };
    let state = idn_common::testing::TempDir::new("idn-node-host");
    let dir = std::env::var("XDG_RUNTIME_DIR")
        .ok()
        .filter(|d| !d.is_empty())
        .unwrap_or_else(|| "/tmp".into());
    let endpoint = format!("{dir}/inode-{}-host.sock", std::process::id());
    let config = Config {
        place: Place {
            state: state.to_path_buf(),
            endpoint: endpoint.clone(),
            system: false,
        },
        programs_dir: None,
        panel_port: Some(free_port()),
        lan_panel_port: None,
        service: false,
        diagnostics: false,
        panel: true,
        product: None,
        release_key: None,
        product_version: None,
        auto_switch: None,
        auto_site: Some(false),
        // No link or local API for programs: their port is the machine's.
        link: false,
        local_api: None,
        own_site_manager: None,
    };
    let node = start(config.clone()).expect("the hosted Node starts");
    assert_eq!(node.endpoint(), endpoint);
    // A client, as every IDN program is one.
    let client = Node::connect_to(&endpoint, "host-test").expect("its endpoint answers");
    assert!(client.status().is_ok());
    drop(client);
    // Its panel.
    assert!(
        std::net::TcpStream::connect_timeout(
            &([127, 0, 0, 1], node.panel_port()).into(),
            Duration::from_secs(2)
        )
        .is_ok()
    );
    // The push channel: an API session from a one-time token, its status at once.
    let client = Node::connect_to(&endpoint, "host-test").unwrap();
    let url = client
        .request(idn_open_protocol::xml::Element::new("panel_token"))
        .unwrap()
        .attr("url")
        .expect("a session link")
        .to_owned();
    drop(client);
    let path = url
        .split_once("127.0.0.1")
        .map(|x| x.1)
        .unwrap_or("")
        .trim_start_matches(|c: char| c == ':' || c.is_ascii_digit());
    assert!(path.starts_with("/api/v1/session?t="), "{url}");
    let (code, body) = http_get(node.panel_port(), path);
    assert_eq!(code, 200, "{body}");
    let sid = serde_json::from_str::<serde_json::Value>(&body).unwrap()["session"]
        .as_str()
        .expect("the session")
        .to_owned();
    // Once only.
    assert_eq!(
        http_get(node.panel_port(), path).0,
        403,
        "a token is taken once"
    );
    assert!(
        tungstenite::connect(format!(
            "ws://127.0.0.1:{}/api/v1/events",
            node.panel_port()
        ))
        .is_err(),
        "no session: refused"
    );
    let ws_url = format!(
        "ws://127.0.0.1:{}/api/v1/events?session={sid}",
        node.panel_port()
    );
    let (mut ws, _) = tungstenite::connect(&ws_url).expect("it upgrades");
    // Reads that end now and then, so the deadline below is looked at: with none, a
    // channel that sent no state hung the test instead of failing it.
    if let tungstenite::stream::MaybeTlsStream::Plain(s) = ws.get_ref() {
        s.set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
    }
    let end = std::time::Instant::now() + Duration::from_secs(5);
    let mut status = None;
    while status.is_none() && std::time::Instant::now() < end {
        if let Ok(tungstenite::Message::Text(t)) = ws.read() {
            let v: serde_json::Value = serde_json::from_str(t.as_str()).unwrap();
            if v["type"] == "state" {
                status = Some(v);
            }
        }
    }
    // The status as the shared front sends a state (§N.42), typed: read into its type and
    // back, nothing left out.
    let st = status.expect("its state")["state"].clone();
    assert!(st["version"].as_u64().is_some_and(|v| v > 0), "{st}");
    let typed: idn_node::panel_state::NodeStatus =
        serde_json::from_value(st.clone()).expect("the status reads as NodeStatus");
    let back = serde_json::to_value(&typed).unwrap();
    let left_out: Vec<&String> = st
        .as_object()
        .unwrap()
        .keys()
        .filter(|k| back.get(*k).is_none())
        .collect();
    assert!(left_out.is_empty(), "not in NodeStatus: {left_out:?}");
    let _ = ws.close(None);
    // Per-control sequence numbers over HTTP: an older change than one applied to its
    // control is skipped, not applied.
    let post = |seq: &str| {
        http_post(
            node.panel_port(),
            "/api/v1/settings",
            &[
                ("X-IDN-Session", sid.as_str()),
                ("X-IDN-Node", "1"),
                ("X-IDN-Client", "host-test"),
                ("X-IDN-Control", "settings"),
                ("X-IDN-Seq", seq),
            ],
            "{}",
        )
    };
    let (code, a) = post("5");
    assert_eq!(code, 200, "{a}");
    assert!(!a.contains("skipped"), "{a}");
    let (code, b) = post("4");
    assert_eq!(code, 200, "{b}");
    assert!(b.contains(r#""skipped":true"#), "{b}");
    assert!(!post("6").1.contains("skipped"));
    // A route or a latency for another machine is refused, not kept as this one's; one for
    // a receiver no program offers yet is kept.
    let ask = |cmd: &str, body: serde_json::Value| {
        http_post(
            node.panel_port(),
            &format!("/api/v1/{cmd}"),
            &[("X-IDN-Session", sid.as_str()), ("X-IDN-Node", "1")],
            &body.to_string(),
        )
    };
    let route = serde_json::json!({
        "receiver": "Not yet",
        "changes": [{"ch": 0, "tx": "127.0.0.1:5999", "tx_ch": 0}],
    });
    let latency = serde_json::json!({"receiver": "Not yet", "ms": 40});
    for (cmd, mut body) in [("route", route), ("receiver_latency", latency)] {
        let (code, a) = ask(cmd, body.clone());
        assert_eq!(code, 200, "{cmd}: {a}");
        body["fingerprint"] = "ab".repeat(32).into();
        let (code, a) = ask(cmd, body);
        assert_eq!(code, 404, "{cmd}: {a}");
        let a: serde_json::Value = serde_json::from_str(&a).unwrap();
        assert_eq!(a["code"], "not_found", "{a}");
    }
    // A push channel left open, as a host's UI might: the stop ends it.
    let (mut open_ws, _) = tungstenite::connect(&ws_url).expect("it upgrades");
    // The session agent (what the tray did besides its icon; a host's tray item can embed
    // it) against this Node: it connects and follows its status.
    let seen = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let agent = idn_node_support::session::Agent::start(idn_node_support::session::Config {
        app: "host-test session".into(),
        endpoint: Some(endpoint.clone()),
        status: {
            let seen = seen.clone();
            std::sync::Arc::new(move |_| seen.store(true, std::sync::atomic::Ordering::Relaxed))
        },
        ..Default::default()
    })
    .unwrap();
    assert!(idn_common::testing::wait_until(
        Duration::from_secs(5),
        || seen.load(std::sync::atomic::Ordering::Relaxed)
    ));
    agent.stop();
    let port = node.panel_port();
    assert_eq!(node.ended(), None, "it runs");
    node.stop().expect("it stops cleanly");
    assert!(Node::connect_to(&endpoint, "host-test").is_err());
    // Stopped is stopped: its panel's port free at once, the channel left open ended.
    assert!(
        std::net::TcpListener::bind(("127.0.0.1", port)).is_ok(),
        "the panel's port is free once stop() returns"
    );
    if let tungstenite::stream::MaybeTlsStream::Plain(s) = open_ws.get_ref() {
        s.set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
    }
    let end = std::time::Instant::now() + Duration::from_secs(3);
    let ended = loop {
        match open_ws.read() {
            Ok(_) => {}
            Err(tungstenite::Error::Io(e))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(_) => break true,
        }
        if std::time::Instant::now() >= end {
            break false;
        }
    };
    assert!(ended, "the push channel ended with the Node");
    // Started again on the same ports, in the same process.
    let again = start(config.clone()).expect("it starts again on the same ports");
    assert_eq!(again.panel_port(), port);
    assert!(Node::connect_to(&endpoint, "host-test").is_ok());
    // A second Node on its endpoint is refused before anything of it starts, in a way the
    // host can tell (and then use the first as a client).
    let second = Config {
        panel_port: Some(free_port()),
        ..config.clone()
    };
    let e = start(second)
        .err()
        .expect("a second Node on the endpoint is refused");
    assert!(idn_node::host::already_running(&e), "{e}");
    assert!(
        Node::connect_to(&endpoint, "host-test").is_ok(),
        "the first still answers"
    );
    again.stop().expect("it stops again");
    // As a product embeds it: no panel; its releases the product's (it carries the Node);
    // the clock and the site address from the handle.
    let hosted = start(Config {
        link: false,
        local_api: None,
        product: Some("example-player".into()),
        release_key: Some([7; 32]),
        ..Config::hosted(config.place.clone())
    })
    .expect("the hosted preset starts");
    assert_eq!(hosted.panel_port(), 0, "no panel");
    assert!(
        std::net::TcpListener::bind(("127.0.0.1", port)).is_ok(),
        "nothing on the panel's port"
    );
    let client = Node::connect_to(&endpoint, "host-test").unwrap();
    // No panel: no link to one handed out, none reported (the Site Manager's LAN link
    // left out too).
    let e = client
        .request(idn_open_protocol::xml::Element::new("panel_token"))
        .expect_err("no panel link without a panel");
    assert!(e.to_string().contains("HTTP API"), "{e}");
    let st = client.status().unwrap();
    assert_eq!(st.attr("panel_port"), Some("0"));
    assert_eq!(st.attr("lan_panel"), Some("false"));
    // Carried by the product: reported, so the Site Manager offers it that product's
    // releases only.
    let up = st.child("update").expect("its update element");
    assert_eq!(up.attr("managed_by"), Some("example-player"));
    assert_eq!(up.attr("managed_by_source"), Some("host"));
    drop(client);
    // IDN_CLOCK=off here: no clock at all, said so.
    assert_eq!(hosted.clock().state, "off");
    let _ = hosted.site_address();
    // Joining needs a site: refused with why, before any address is set; leaving when in
    // none is harmless; a site address set, a wrong code is sent and answered later.
    assert!(hosted.join_with_code("482913").is_err() || hosted.site_status().state != "enrolled");
    hosted
        .set_site(Some("127.0.0.1:1"))
        .expect("a site address is set");
    let _ = hosted.join_with_code("482913");
    hosted.set_site(None).expect("the site address is cleared");
    let _ = hosted.sites_found();
    // Not in a site: a token check that follows the membership has none to check with.
    let check = hosted.token_check("app:host-test");
    assert!(!check.available());
    hosted.stop().expect("the hosted preset stops");
    // The clock this process heard from it is gone with it (no extrapolating).
    assert!(idn_open_protocol::node::clock::status().is_none());
    assert!(!check.available(), "no membership once stopped");

    // The hosted preset runs the link with no local API (idn-link.md §L.9.1): the product
    // uses it in-process.
    let linked = start(Config::hosted(config.place.clone())).expect("the link preset starts");
    let link = linked.link().expect("the link in-process").clone();
    let started = (0..100).any(|_| {
        std::thread::sleep(Duration::from_millis(100));
        link.status().is_ok()
    });
    assert!(started, "the link client starts");
    assert!(!link.status().unwrap().enrolled, "in no site yet");
    // Queued for the next site, as a program's message on the local API is.
    assert!(
        !link
            .send_message("example.hello", b"{}".to_vec())
            .unwrap()
            .is_empty()
    );
    assert!(
        link.enrol("IDNJ1-not-a-token").is_err(),
        "a bad token is refused"
    );
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let none = rt
        .block_on(link.next_command(Duration::from_millis(200)))
        .expect("the host takes the commands");
    assert!(none.is_none(), "no command came");
    // Two callers at once: each waits its own wait, the other's turn included (the second
    // waited the first's whole wait, then its own).
    let at = std::time::Instant::now();
    let (a, b) = rt.block_on(async {
        tokio::join!(
            link.next_command(Duration::from_millis(300)),
            link.next_command(Duration::from_millis(300))
        )
    });
    assert!(a.unwrap().is_none() && b.unwrap().is_none());
    assert!(
        at.elapsed() < Duration::from_millis(550),
        "{:?}",
        at.elapsed()
    );
    linked.stop().expect("the link preset stops");
    let e = link.status().expect_err("the link ended with the Node");
    assert_eq!(
        idn_common::code::code_of(&e),
        Code::NotRunning,
        "told apart from a link not started yet: {e}"
    );

    // Stopped, it starts again in the same process with its link: nothing of the stopped
    // Node keeps the link's files (a second start ran on without its link).
    let again = start(Config::hosted(config.place.clone())).expect("it starts again");
    let link = again.link().expect("the link in-process").clone();
    let mut why = String::new();
    let started = (0..100).any(|_| {
        std::thread::sleep(Duration::from_millis(100));
        link.status().map_err(|e| why = e.to_string()).is_ok()
    });
    assert!(started, "the link starts again after a stop: {why}");
    assert!(
        !link
            .send_message("example.again", b"{}".to_vec())
            .unwrap()
            .is_empty()
    );
    // The host names its Node, and changes its settings, as the panel does.
    again.set_name("Hosted Desk").expect("named");
    assert_eq!(again.core().settings().name, "Hosted Desk");
    again
        .set_settings(&serde_json::json!({ "name": "Hosted Desk 2" }))
        .expect("set");
    assert_eq!(again.core().settings().name, "Hosted Desk 2");
    // Its settings in the settings document's shape: read, changed, read again; the
    // secrets never shown; what was read taken back as it is; a key that isn't the
    // Node's refused.
    let before = again.settings().expect("its settings");
    assert_eq!(before["name"], "Hosted Desk 2", "{before}");
    again
        .set_document(&serde_json::json!({
            "name": "Hosted Desk 3",
            "lan_password": "a long LAN password",
        }))
        .expect("set in the document's shape");
    assert_eq!(again.core().settings().name, "Hosted Desk 3");
    assert!(again.core().settings().lan_password.is_some());
    let after = again.settings().unwrap();
    assert_eq!(after["name"], "Hosted Desk 3", "{after}");
    for k in ["lan_password", "panel_pin", "psk"] {
        assert!(after.get(k).is_none(), "{k} shown: {after}");
    }
    again
        .set_document(&after)
        .expect("what was read, taken back");
    assert!(again.core().settings().lan_password.is_some(), "kept");
    let e = again
        .set_document(&serde_json::json!({ "streams": [] }))
        .unwrap_err();
    assert_eq!(e.code, Code::BadRequest);
    assert!(e.text.contains("streams"), "{e}");
    // The modules' secrets, and what goes into a backup, without the local API.
    assert_eq!(again.link_error(), None);
    assert_eq!(again.local_api_error(), None, "none was asked for");
    again.set_secret("example", Some("a value")).expect("kept");
    assert_eq!(again.secret_names(), ["example"]);
    let backup = again.settings_backup();
    assert!(backup["files"]["node"].is_string(), "{backup}");
    assert!(!backup.to_string().contains("a value"), "{backup}");
    again.set_secret("example", None).expect("deleted");
    assert!(again.secret_names().is_empty());
    let (_, place) = again.notices_since(0);
    assert!(again.notices_since(place).0.is_empty());
    // Nothing of a stopped Node stays in memory: its core and its link client are freed
    // some moments after the stop (parts of it held each other for the life of the
    // process, a leak in a program that stops and starts its Node).
    let core = std::sync::Arc::downgrade(again.core());
    let client = link.weak_client().expect("the link's client");
    again.stop().expect("it stops again");
    let freed = (0..150).any(|_| {
        std::thread::sleep(Duration::from_millis(100));
        core.upgrade().is_none() && client.upgrade().is_none()
    });
    assert!(
        freed,
        "kept after the stop: the core {}, the link client {}",
        core.strong_count(),
        client.upgrade().is_some()
    );

    // The same with the local MQTT endpoint on: its port and its database are free again
    // after the stop, so the endpoint of the Node started next listens (the stopped
    // one's kept both for the life of the process).
    let port = {
        let l = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        l.local_addr().unwrap().port()
    };
    std::fs::write(
        config.place.state.join("node.toml"),
        format!("[mqtt]\nenabled = true\nloopback = \"127.0.0.1:{port}\"\n"),
    )
    .unwrap();
    for round in ["first", "second"] {
        let node = start(Config::hosted(config.place.clone())).expect("it starts with MQTT");
        let link = node.link().expect("the link in-process").clone();
        let up = (0..100).any(|_| {
            std::thread::sleep(Duration::from_millis(100));
            link.status().is_ok() && std::net::TcpStream::connect(("127.0.0.1", port)).is_ok()
        });
        assert!(up, "the {round} Node's MQTT endpoint listens");
        node.stop().expect("it stops");
        let closed = (0..30).any(|_| {
            std::thread::sleep(Duration::from_millis(100));
            std::net::TcpStream::connect(("127.0.0.1", port)).is_err()
        });
        assert!(closed, "the {round} Node's MQTT endpoint ends with it");
    }
    std::fs::remove_file(config.place.state.join("node.toml")).unwrap();

    #[cfg(unix)]
    {
        // An error after the endpoint is taken (the panel's port in use) leaves no endpoint
        // behind; and a socket file left by a Node that died (nobody listening) is taken over.
        drop(std::os::unix::net::UnixListener::bind(&endpoint).unwrap());
        assert!(
            std::path::Path::new(&endpoint).exists(),
            "a stale socket file"
        );
        let busy = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let e = start(Config {
            panel: true,
            panel_port: Some(busy.local_addr().unwrap().port()),
            link: false,
            local_api: None,
            ..Config::hosted(config.place.clone())
        })
        .err()
        .expect("the panel's port is taken");
        assert!(!idn_node::host::already_running(&e), "{e}");
        assert!(
            !std::path::Path::new(&endpoint).exists(),
            "the endpoint cleaned up after the early error"
        );
        drop(busy);
    }

    // Started with the Site Manager it runs beside said (its folder and address): this
    // machine's key known before the start, the same once it runs; the certificate that
    // Site Manager issued it taken in at the start and its site made active; leaving it
    // refused (this machine runs it).
    let spki = idn_node::host::device_spki_hex(&config.place).expect("its key before the start");
    let key = idn_open_protocol::trust::pki::KeyFile::load_or_create(
        &config.place.state.join("device.key"),
    )
    .unwrap();
    assert_eq!(spki, idn_common::hex::hex(&key.spki()));
    let sm = idn_common::testing::TempDir::new("idn-node-host-own-sm");
    std::fs::create_dir_all(sm.join("authority")).unwrap();
    let authority = idn_authority::Authority::open(idn_authority::AuthorityConfig {
        state_dir: sm.join("authority"),
        passphrase: None,
    })
    .unwrap();
    let (cert, _) = authority
        .enrol_approved(&key.spki(), "HOST", "app")
        .unwrap();
    std::fs::write(
        sm.join(idn_open_protocol::backup::HOST_CA),
        authority.ca_der(),
    )
    .unwrap();
    std::fs::write(sm.join(idn_open_protocol::backup::HOST_CERT), &cert).unwrap();
    let own = start(Config {
        link: false,
        own_site_manager: Some((sm.to_path_buf(), "127.0.0.1:1".into())),
        ..Config::hosted(config.place.clone())
    })
    .expect("it starts beside its Site Manager");
    assert_eq!(own.device_spki_hex(), spki);
    let s = own.core().settings();
    assert!(s.site.is_some(), "its site active from the start");
    assert_eq!(s.server.as_deref(), Some("127.0.0.1:1"));
    assert!(
        !sm.join(idn_open_protocol::backup::HOST_CERT).exists(),
        "the certificate taken in"
    );
    let e = own.leave_site().unwrap_err();
    assert_eq!(e.code, Code::Conflict);
    assert!(e.text.contains("Site Manager"), "{e}");
    assert_eq!(own.core().settings().site, s.site);
    own.stop().expect("it stops");
}

/// A POST on the panel's port with `headers`: (status code, body).
fn http_post(port: u16, path: &str, headers: &[(&str, &str)], body: &str) -> (u16, String) {
    use std::io::{Read, Write};
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    let extra: String = headers
        .iter()
        .map(|(k, v)| format!("{k}: {v}\r\n"))
        .collect();
    write!(
        s,
        "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{extra}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut a = String::new();
    let _ = s.read_to_string(&mut a);
    let code = a
        .split(' ')
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    (
        code,
        a.split_once("\r\n\r\n")
            .map_or(String::new(), |x| x.1.to_owned()),
    )
}

/// A GET on the panel's port: (status code, body).
fn http_get(port: u16, path: &str) -> (u16, String) {
    use std::io::{Read, Write};
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    write!(
        s,
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut a = String::new();
    let _ = s.read_to_string(&mut a);
    let code = a
        .split(' ')
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    (
        code,
        a.split_once("\r\n\r\n")
            .map_or(String::new(), |x| x.1.to_owned()),
    )
}
