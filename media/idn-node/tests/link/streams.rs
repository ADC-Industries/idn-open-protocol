//! Live streams over the link (idn-link.md §L.9.3, §L.9.4 test 3), on the WebSocket link:
//! a TCP server behind a site service reached through a Node forward, a service refused
//! for the machine's tags, the stream cap, a site service served in-process, a machine's
//! service the application opens (in-process and over the API's WebSocket), and a stream
//! relayed from one machine to another.

use crate::common;
use common::{dir, free_tcp, wait};

use futures::{SinkExt, StreamExt};
use idn_link::config::{ForwardConfig, ServiceConfig};
use idn_link::stream::Class;
use idn_node::link::client::{LinkClient, LinkConfig, runtime};
use idn_node::link::streams;
use idn_site_manager::link::server::{Config, Service, SiteManager, Target};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

struct Hub {
    rt: tokio::runtime::Runtime,
    sm: SiteManager,
    http: u16,
}

impl Hub {
    fn start(dir: &Path, f: impl FnOnce(&mut Config)) -> Hub {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let http = free_tcp();
        let mut cfg = Config {
            data_dir: dir.to_owned(),
            quic: None,
            public_urls: vec![format!("ws://127.0.0.1:{http}/idn/link")],
            mqtt: None,
            stun: Vec::new(),
            ..Config::default()
        };
        f(&mut cfg);
        let sm = rt.block_on(SiteManager::start(cfg)).unwrap();
        let router = sm.router("test-key".into());
        rt.spawn(async move {
            let l = tokio::net::TcpListener::bind(("127.0.0.1", http)).await.unwrap();
            axum::serve(
                l,
                router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap();
        });
        Hub { rt, sm, http }
    }

    fn join(&self, d: &Path, name: &str, role: &str) -> LinkClient {
        let mut tags = BTreeMap::new();
        tags.insert("role".to_owned(), role.to_owned());
        let token = self
            .sm
            .mint_token(None, tags, Duration::from_secs(60))
            .unwrap()
            .0;
        let n = LinkClient::start(LinkConfig {
            state_dir: d.join(name),
            name: name.into(),
            version: "test".into(),
            sites: None,
        })
        .unwrap();
        n.enrol(&token).unwrap();
        wait("linked", 20, || n.status().connected);
        n
    }

    fn fp(&self, name: &str) -> String {
        self.sm
            .machines()
            .unwrap()
            .into_iter()
            .find(|m| m.name == name)
            .unwrap()
            .fingerprint
    }
}

/// A TCP echo server on loopback: each connection's bytes sent back until it ends.
fn echo_server() -> u16 {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for c in l.incoming().flatten() {
            std::thread::spawn(move || {
                let mut r = c.try_clone().unwrap();
                let mut w = c;
                let _ = std::io::copy(&mut r, &mut w);
            });
        }
    });
    port
}

/// Bytes written to a stream come back (an echo behind it).
fn echoes(st: &mut idn_link::stream::LinkStream, what: &[u8]) {
    runtime().block_on(async {
        st.write_all(what).await.unwrap();
        let mut back = vec![0u8; what.len()];
        tokio::time::timeout(Duration::from_secs(10), st.read_exact(&mut back))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(back, what);
    });
}

#[test]
fn site_services_through_a_forward_with_tags_and_the_cap() {
    let d = dir("streams-site");
    let echo = echo_server();
    let hub = Hub::start(&d.join("hub"), |c| {
        c.services = vec![
            Service {
                name: "app.api".into(),
                target: Target::Tcp(format!("127.0.0.1:{echo}")),
                tags: Vec::new(),
            },
            Service {
                name: "app.stage".into(),
                target: Target::Tcp(format!("127.0.0.1:{echo}")),
                tags: vec!["role=stage".into()],
            },
        ];
        c.stream_max = 4;
    });
    // A service the hosting program serves itself: answers in capitals.
    hub.sm
        .serve_streams("app.shout", Class::Normal, |inc| {
            let mut st = inc.stream;
            tokio::spawn(async move {
                let mut b = [0u8; 5];
                if st.read_exact(&mut b).await.is_ok() {
                    let _ = st.write_all(&b.to_ascii_uppercase()).await;
                }
            });
        })
        .unwrap();
    let n = hub.join(&d, "DESK-PC", "desk");
    let fp = hub.fp("DESK-PC");

    // A forward: plain TCP on loopback, carried to the site's server.
    let port = free_tcp();
    let (fwd, warnings) = streams::forwards_from(&[ForwardConfig {
        listen: format!("127.0.0.1:{port}"),
        service: "app.api".into(),
    }]);
    assert!(warnings.is_empty(), "{warnings:?}");
    let stop = Arc::new(AtomicBool::new(false));
    streams::start_forwards(&n, fwd, stop.clone());
    let mut c = None;
    wait("the forward listening", 10, || {
        c = std::net::TcpStream::connect(("127.0.0.1", port)).ok();
        c.is_some()
    });
    let mut c = c.unwrap();
    c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let req = b"GET / HTTP/1.1\r\nHost: app\r\n\r\n";
    c.write_all(req).unwrap();
    let mut back = vec![0u8; req.len()];
    c.read_exact(&mut back).unwrap();
    assert_eq!(back, req);
    drop(c);
    stop.store(true, std::sync::atomic::Ordering::Relaxed);

    // Opened directly; one in-process.
    let mut st = runtime().block_on(n.open_stream("app.api", Class::Normal)).unwrap();
    echoes(&mut st, b"hello");
    let mut sh = runtime().block_on(n.open_stream("app.shout", Class::Normal)).unwrap();
    runtime().block_on(async {
        sh.write_all(b"quiet").await.unwrap();
        let mut b = [0u8; 5];
        sh.read_exact(&mut b).await.unwrap();
        assert_eq!(&b, b"QUIET");
    });
    drop(sh);

    // Not for this machine's tags; no such service.
    let e = runtime().block_on(n.open_stream("app.stage", Class::Normal)).unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied, "{e}");
    let e = runtime().block_on(n.open_stream("app.none", Class::Normal)).unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::NotFound, "{e}");

    // The cap: 4 open at once, the 5th refused; one ended, one more taken.
    wait("one stream open", 10, || hub.sm.streams_open(&fp) == 1);
    let mut held = vec![st];
    for _ in 0..3 {
        held.push(runtime().block_on(n.open_stream("app.api", Class::Normal)).unwrap());
    }
    let e = runtime().block_on(n.open_stream("app.api", Class::Normal)).unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied, "{e}");
    assert!(e.to_string().contains("too many streams"), "{e}");
    drop(held.pop());
    wait("a stream ended", 10, || hub.sm.streams_open(&fp) < 4);
    let mut st = runtime().block_on(n.open_stream("app.api", Class::Normal)).unwrap();
    echoes(&mut st, b"again");
    drop(held);
    drop(st);
    n.stop();
    hub.rt.shutdown_timeout(Duration::from_secs(2));
}

#[test]
fn the_application_and_another_machine_open_a_machines_service() {
    let d = dir("streams-machine");
    let echo = echo_server();
    let hub = Hub::start(&d.join("hub"), |c| {
        c.services = vec![Service {
            name: "stage.who".into(),
            target: Target::Machine {
                machine: "STAGE-PC".into(),
                service: "remote.who".into(),
            },
            tags: Vec::new(),
        }];
    });
    let stage = hub.join(&d, "STAGE-PC", "stage");
    let desk = hub.join(&d, "DESK-PC", "desk");
    // The stage machine's services: its preview (a loopback server) and, in-process, who
    // is asking.
    let (svc, w) = streams::services_from(&[ServiceConfig {
        name: "remote.preview".into(),
        target: format!("127.0.0.1:{echo}"),
    }]);
    assert!(w.is_empty(), "{w:?}");
    stage.streams().set_services(svc);
    stage
        .streams()
        .serve("remote.who", Class::Normal, |inc| {
            let who = inc.from_machine().map(|(_, name)| name).unwrap_or_default();
            let mut st = inc.stream;
            tokio::spawn(async move {
                let _ = st.write_all(format!("{who}\n").as_bytes()).await;
                let _ = st.shutdown().await;
            });
        })
        .unwrap();
    let fp = hub.fp("STAGE-PC");

    // The application, in-process.
    let mut st = hub.rt.block_on(hub.sm.open_stream(&fp, "remote.preview", Class::Normal)).unwrap();
    hub.rt.block_on(async {
        st.write_all(b"frame").await.unwrap();
        let mut b = [0u8; 5];
        st.read_exact(&mut b).await.unwrap();
        assert_eq!(&b, b"frame");
    });
    drop(st);
    let e = hub
        .rt
        .block_on(hub.sm.open_stream(&fp, "remote.none", Class::Normal))
        .unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::NotFound, "{e}");

    // The application over the API's WebSocket.
    hub.rt.block_on(async {
        use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};
        let mut req = format!(
            "ws://127.0.0.1:{}/api/machines/{fp}/streams/remote.preview",
            hub.http
        )
        .into_client_request()
        .unwrap();
        req.headers_mut()
            .insert("authorization", "Bearer test-key".parse().unwrap());
        let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
        ws.send(Message::binary(b"over the API".to_vec())).await.unwrap();
        let mut got = Vec::new();
        while got.len() < 12 {
            match tokio::time::timeout(Duration::from_secs(10), ws.next()).await {
                Ok(Some(Ok(Message::Binary(b)))) => got.extend_from_slice(&b),
                Ok(Some(Ok(_))) => {}
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(got, b"over the API");
        // Without the key: refused before any upgrade.
        let req = format!(
            "ws://127.0.0.1:{}/api/machines/{fp}/streams/remote.preview",
            hub.http
        );
        assert!(tokio_tungstenite::connect_async(req).await.is_err());
    });

    // Machine to machine, relayed by the Site Manager: the stage sees who opened it.
    let mut st = runtime().block_on(desk.open_stream("stage.who", Class::Normal)).unwrap();
    let said = runtime().block_on(async {
        let mut s = String::new();
        tokio::time::timeout(Duration::from_secs(10), st.read_to_string(&mut s))
            .await
            .unwrap()
            .unwrap();
        s
    });
    assert_eq!(said, "DESK-PC\n");
    drop(st);

    // A second machine with the relay target's name: refused, not guessed between.
    let twin = hub.join(&d.join("twin"), "STAGE-PC", "stage");
    let e = runtime().block_on(desk.open_stream("stage.who", Class::Normal)).unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::ConnectionRefused, "{e}");
    assert!(
        e.to_string().contains("more than one machine has this name"),
        "{e}"
    );
    twin.stop();
    desk.stop();
    stage.stop();
    hub.rt.shutdown_timeout(Duration::from_secs(2));
}
