//! Live streams over the link (idn-link.md §L.9.3, §L.9.4 tests 3 and 4), on the WebSocket link:
//! a TCP server behind a site service reached through a Node forward, a service refused
//! for the machine's tags, the stream cap, a site service served in-process, a machine's
//! service the application opens (in-process and over the API's WebSocket, in a class
//! asked for and changed mid-stream), a stream relayed from one machine to another, and
//! a machine's display API forwarded over HTTP with a site token checked by the keys its
//! link gave (§L.4.8, §L.9.5).

use crate::common;
use common::{dir, free_tcp, link_config, serve_http, wait};

use futures::{SinkExt, StreamExt};
use idn_link::config::{ForwardConfig, ServiceConfig};
use idn_link::stream::Class;
use idn_node::link::client::{LinkClient, runtime};
use idn_node::link::streams;
use idn_site_manager::link::server::{Config, Listen, OffSite, Service, SiteManager, Target};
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
            listen: Listen {
                public_urls: vec![format!("ws://127.0.0.1:{http}/idn/link")],
                ..Listen::default()
            },
            off_site: OffSite {
                stun: Vec::new(),
                ..OffSite::default()
            },
            ..Config::default()
        };
        f(&mut cfg);
        let sm = rt.block_on(SiteManager::start(cfg)).unwrap();
        serve_http(&rt, &sm, http);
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
        let n = LinkClient::start(link_config(d.join(name), name)).unwrap();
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
        c.link.services = vec![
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
        c.link.stream_max = 4;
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
    let mut st = runtime()
        .block_on(n.open_stream("app.api", Class::Normal))
        .unwrap();
    echoes(&mut st, b"hello");
    let mut sh = runtime()
        .block_on(n.open_stream("app.shout", Class::Normal))
        .unwrap();
    runtime().block_on(async {
        sh.write_all(b"quiet").await.unwrap();
        let mut b = [0u8; 5];
        sh.read_exact(&mut b).await.unwrap();
        assert_eq!(&b, b"QUIET");
    });
    drop(sh);

    // Not for this machine's tags; no such service.
    let e = runtime()
        .block_on(n.open_stream("app.stage", Class::Normal))
        .unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied, "{e}");
    let e = runtime()
        .block_on(n.open_stream("app.none", Class::Normal))
        .unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::NotFound, "{e}");

    // The cap: 4 open at once, the 5th refused; one ended, one more taken.
    wait("one stream open", 10, || hub.sm.streams_open(&fp) == 1);
    let mut held = vec![st];
    for _ in 0..3 {
        held.push(
            runtime()
                .block_on(n.open_stream("app.api", Class::Normal))
                .unwrap(),
        );
    }
    let e = runtime()
        .block_on(n.open_stream("app.api", Class::Normal))
        .unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied, "{e}");
    assert!(e.to_string().contains("too many streams"), "{e}");
    drop(held.pop());
    wait("a stream ended", 10, || hub.sm.streams_open(&fp) < 4);
    let mut st = runtime()
        .block_on(n.open_stream("app.api", Class::Normal))
        .unwrap();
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
        c.link.services = vec![
            Service {
                name: "stage.who".into(),
                target: Target::Machine {
                    machine: "STAGE-PC".into(),
                    service: "remote.who".into(),
                },
                tags: Vec::new(),
            },
            Service {
                name: "stage.preview".into(),
                target: Target::Machine {
                    machine: "STAGE-PC".into(),
                    service: "remote.preview".into(),
                },
                tags: Vec::new(),
            },
        ];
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
    stage
        .streams()
        .serve("remote.user", Class::Normal, |inc| {
            let said = format!("{:?} {:?}\n", inc.from_user(), inc.from_machine());
            let mut st = inc.stream;
            tokio::spawn(async move {
                let _ = st.write_all(said.as_bytes()).await;
                let _ = st.shutdown().await;
            });
        })
        .unwrap();
    let fp = hub.fp("STAGE-PC");

    // The machine is told who opened a stream at the Site Manager: the program itself (no
    // name), a user with their role.
    let mut st = hub
        .rt
        .block_on(hub.sm.open_stream(&fp, "remote.user", Class::Normal))
        .unwrap();
    let said = hub.rt.block_on(async {
        let mut s = String::new();
        tokio::time::timeout(Duration::from_secs(10), st.read_to_string(&mut s))
            .await
            .unwrap()
            .unwrap();
        s
    });
    assert_eq!(said, "Some((\"\", \"operator\")) None\n");
    drop(st);
    let (ann, _) = hub
        .sm
        .authority()
        .issue_token(
            "app:ann",
            "app:ann",
            "app:site-manager",
            "*",
            idn_open_protocol::trust::token::Scope::Control,
            300,
        )
        .unwrap();
    hub.rt.block_on(async {
        use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};
        let mut req = format!(
            "ws://127.0.0.1:{}/api/machines/{fp}/streams/remote.user",
            hub.http
        )
        .into_client_request()
        .unwrap();
        req.headers_mut()
            .insert("authorization", format!("Bearer {ann}").parse().unwrap());
        let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
        let mut said = Vec::new();
        while !said.ends_with(b"\n") {
            match tokio::time::timeout(Duration::from_secs(10), ws.next()).await {
                Ok(Some(Ok(Message::Binary(b)))) => said.extend_from_slice(&b),
                Ok(Some(Ok(_))) => {}
                other => panic!("{other:?}"),
            }
        }
        let said = String::from_utf8(said).unwrap();
        assert_eq!(said, "Some((\"app:ann\", \"operator\")) None\n");
    });

    // The application, in-process.
    let mut st = hub
        .rt
        .block_on(hub.sm.open_stream(&fp, "remote.preview", Class::Normal))
        .unwrap();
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
        ws.send(Message::binary(b"over the API".to_vec()))
            .await
            .unwrap();
        let mut got = Vec::new();
        while got.len() < 12 {
            match tokio::time::timeout(Duration::from_secs(10), ws.next()).await {
                Ok(Some(Ok(Message::Binary(b)))) => got.extend_from_slice(&b),
                Ok(Some(Ok(_))) => {}
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(got, b"over the API");
        // In the class asked for, changed mid-stream by a text message, answered with the
        // class and the bytes before it; another text message answered with why, and
        // otherwise ignored; the bytes keep their order.
        let mut req = format!(
            "ws://127.0.0.1:{}/api/machines/{fp}/streams/remote.preview?class=realtime",
            hub.http
        )
        .into_client_request()
        .unwrap();
        req.headers_mut()
            .insert("authorization", "Bearer test-key".parse().unwrap());
        let (mut ws2, _) = tokio_tungstenite::connect_async(req).await.unwrap();
        let answers = class_change_answered(&mut ws2).await;
        assert_eq!(answers[0]["class"], "bulk", "{answers:?}");
        assert_eq!(answers[0]["at"], 5, "{answers:?}");
        assert_eq!(
            answers[1]["error"], "class: realtime, normal or bulk",
            "{answers:?}"
        );
        // A class that isn't one: refused before any upgrade.
        let mut req = format!(
            "ws://127.0.0.1:{}/api/machines/{fp}/streams/remote.preview?class=fast",
            hub.http
        )
        .into_client_request()
        .unwrap();
        req.headers_mut()
            .insert("authorization", "Bearer test-key".parse().unwrap());
        assert!(tokio_tungstenite::connect_async(req).await.is_err());
        // Without the key: refused before any upgrade.
        let req = format!(
            "ws://127.0.0.1:{}/api/machines/{fp}/streams/remote.preview",
            hub.http
        );
        assert!(tokio_tungstenite::connect_async(req).await.is_err());
    });

    // Machine to machine, relayed by the Site Manager: the stage sees who opened it.
    let mut st = runtime()
        .block_on(desk.open_stream("stage.who", Class::Normal))
        .unwrap();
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

    // A program on the desk machine, through its Node's local API (loopback, its token):
    // the same answers to a class change, the bytes in order.
    let token = idn_node::link::local_api::token(&d.join("DESK-PC")).unwrap();
    let port = free_tcp();
    let router = idn_node::link::local_api::router(desk.clone(), token.clone());
    runtime().spawn(async move {
        let l = tokio::net::TcpListener::bind(("127.0.0.1", port))
            .await
            .unwrap();
        idn_node::link::local_api::serve(l, router, std::future::pending())
            .await
            .unwrap();
    });
    std::thread::sleep(Duration::from_millis(200));
    runtime().block_on(async {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let mut req = format!("ws://127.0.0.1:{port}/streams/stage.preview?class=realtime")
            .into_client_request()
            .unwrap();
        req.headers_mut()
            .insert("authorization", format!("Bearer {token}").parse().unwrap());
        let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
        let answers = class_change_answered(&mut ws).await;
        assert_eq!(answers[0]["class"], "bulk", "{answers:?}");
        assert_eq!(answers[0]["at"], 5, "{answers:?}");
        assert_eq!(
            answers[1]["error"], "class: realtime, normal or bulk",
            "{answers:?}"
        );
    });

    // A second machine takes the relay target's name: the relay stays the first one's.
    let twin = hub.join(&d.join("twin"), "STAGE-PC", "stage");
    let mut st = runtime()
        .block_on(desk.open_stream("stage.who", Class::Normal))
        .unwrap();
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
    twin.stop();
    desk.stop();
    stage.stop();
    hub.rt.shutdown_timeout(Duration::from_secs(2));
}

/// On a WebSocket bridged to an echo behind a stream: `fast `, a class change, a text
/// message that isn't one, then `then slow`. The bytes come back in order; the two
/// answers, in order.
async fn class_change_answered<S>(ws: &mut S) -> Vec<serde_json::Value>
where
    S: futures::Stream<
            Item = Result<
                tokio_tungstenite::tungstenite::Message,
                tokio_tungstenite::tungstenite::Error,
            >,
        > + futures::Sink<
            tokio_tungstenite::tungstenite::Message,
            Error = tokio_tungstenite::tungstenite::Error,
        > + Unpin,
{
    use tokio_tungstenite::tungstenite::Message;
    ws.send(Message::binary(b"fast ".to_vec())).await.unwrap();
    ws.send(Message::text(r#"{"class": "bulk"}"#.to_string()))
        .await
        .unwrap();
    ws.send(Message::text("not a class".to_string()))
        .await
        .unwrap();
    ws.send(Message::binary(b"then slow".to_vec()))
        .await
        .unwrap();
    let (mut got, mut answers) = (Vec::new(), Vec::new());
    while got.len() < 14 || answers.len() < 2 {
        match tokio::time::timeout(Duration::from_secs(10), ws.next()).await {
            Ok(Some(Ok(Message::Binary(b)))) => got.extend_from_slice(&b),
            Ok(Some(Ok(Message::Text(t)))) => {
                answers.push(serde_json::from_str::<serde_json::Value>(t.as_str()).unwrap())
            }
            Ok(Some(Ok(_))) => {}
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(got, b"fast then slow");
    answers
}

/// One HTTP request on loopback (`Connection: close`): its status and body.
fn http(
    port: u16,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> (u16, String) {
    let mut c = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    c.write_all(req.as_bytes()).unwrap();
    c.write_all(body).unwrap();
    let mut out = String::new();
    c.read_to_string(&mut out).unwrap();
    let status = out[9..12].parse().unwrap();
    let body = out
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_owned())
        .unwrap_or_default();
    (status, body)
}

#[test]
fn a_machines_display_api_through_the_site_manager_with_the_links_keys() {
    use idn_open_protocol::trust::token::Scope;
    use idn_web::{Request, Response, TokenCheck};
    let d = dir("streams-display");
    let hub = Hub::start(&d.join("hub"), |_| {});
    let stick = Arc::new(hub.join(&d, "STICK", "display"));
    let fp = hub.fp("STICK");
    // Its settings carried the site's options: the keys to check tokens with, no trust
    // connection needed.
    wait("keys", 20, || stick.site_keys().is_some());
    let k = stick.site_keys().unwrap();
    assert_eq!(k.machine, fp);
    let ls = Arc::downgrade(&stick);
    let tokens = TokenCheck::builder("display")
        .keys(move || ls.upgrade()?.site_keys())
        .build();
    idn_link::http::serve(
        stick.streams(),
        "display.api",
        Arc::new(move |r: Request| match tokens.who(&r) {
            Some(Ok(w)) => Response::ok(
                "application/json",
                serde_json::json!({
                    "user": w.user, "method": r.method, "path": r.path, "query": r.query,
                    "body": String::from_utf8_lossy(&r.body),
                    "display": r.header("x-idn-display"),
                    "cookie": r.header("cookie"),
                })
                .to_string(),
            ),
            Some(Err(e)) => idn_web::auth::refused(&e),
            None => Response::json_err("401 Unauthorized", "a token"),
        }),
    )
    .unwrap();
    let (tok, _) = hub
        .sm
        .authority()
        .issue_token("ann", "ann", "display", &fp, Scope::Control, 300)
        .unwrap();
    let url = format!("/api/machines/{fp}/display/api/v1/identify?s=3");
    let auth = ("Authorization", "Bearer test-key");
    let (st, body) = http(
        hub.http,
        "POST",
        &url,
        &[
            auth,
            ("X-IDN-Display-Token", &tok),
            ("Content-Type", "application/json"),
            ("X-IDN-Display", "1"),
            ("Cookie", "sm=secret"),
        ],
        b"{\"on\":true}",
    );
    assert_eq!(st, 200, "{body}");
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["user"], "ann");
    assert_eq!(v["method"], "POST");
    assert_eq!(v["path"], "/api/v1/identify");
    assert_eq!(v["query"], "s=3");
    assert_eq!(v["body"], "{\"on\":true}");
    // The display's change header passed on; the Site Manager's cookies not.
    assert_eq!(v["display"], "1");
    assert!(v["cookie"].is_null(), "{v}");
    // A WebSocket can't go this way.
    let (st, _) = http(
        hub.http,
        "GET",
        &url,
        &[auth, ("Upgrade", "websocket"), ("Connection", "Upgrade")],
        b"",
    );
    assert_eq!(st, 501);
    // The Site Manager's own key isn't passed on: no display token, refused there.
    let (st, _) = http(hub.http, "GET", &url, &[auth], b"");
    assert_eq!(st, 401);
    // A token for another engine: refused by the machine.
    let (other, _) = hub
        .sm
        .authority()
        .issue_token("ann", "ann", "desk", &fp, Scope::Control, 300)
        .unwrap();
    let (st, body) = http(
        hub.http,
        "GET",
        &url,
        &[auth, ("X-IDN-Display-Token", &other)],
        b"",
    );
    assert_eq!(st, 401, "{body}");
    // Without the Site Manager's key: refused before anything is forwarded.
    let (st, _) = http(hub.http, "GET", &url, &[("X-IDN-Display-Token", &tok)], b"");
    assert_eq!(st, 401);
    // A machine that serves no display: 404.
    let other_pc = hub.join(&d, "OTHER-PC", "desk");
    let ofp = hub.fp("OTHER-PC");
    let (st, _) = http(
        hub.http,
        "GET",
        &format!("/api/machines/{ofp}/display/api/v1/state"),
        &[auth, ("X-IDN-Display-Token", &tok)],
        b"",
    );
    assert_eq!(st, 404);
    other_pc.stop();
    stick.stop();
    hub.rt.shutdown_timeout(Duration::from_secs(2));
}

/// The site's media library over the link (§E.12.11.2): a library the Site Manager's
/// program serves, used from a machine that has only its link: the catalog, an upload, a
/// fetch, checked; and no longer served once the program lets the library go.
#[test]
fn the_media_library_over_the_link() {
    let d = dir("streams-library");
    let hub = Hub::start(&d.join("hub"), |_| {});
    let server = idn_library::server::LibraryServer::open(&d.join("library"), "MyLibrary").unwrap();
    hub.sm.serve_library(&server).unwrap();
    let n = hub.join(&d, "REMOTE-PC", "remote");
    let lib = idn_node::link::handle::library_on(&n, Duration::from_secs(10)).unwrap();
    assert_eq!(lib.host_name(), "MyLibrary");
    assert!(lib.catalog().unwrap().items.is_empty());

    let bytes: Vec<u8> = (0..900_000u32).map(|i| (i % 253) as u8).collect();
    let local = d.join("Welcome.mp4");
    std::fs::write(&local, &bytes).unwrap();
    let mut seen = 0;
    let (id, existing) = lib.upload(&local, "Sunday", &mut |n, _| seen = n).unwrap();
    assert!(!existing);
    assert_eq!(seen, bytes.len() as u64);
    assert_eq!(
        std::fs::read(d.join("library/Sunday/Welcome.mp4")).unwrap(),
        bytes
    );
    let cat = lib.catalog().unwrap();
    assert_eq!(cat.item(&id).unwrap().path, "Sunday/Welcome.mp4");

    let to = d.join("cache/Welcome.mp4");
    let mut last = (0, 0);
    lib.fetch(&id, &to, &mut |n, t| last = (n, t)).unwrap();
    assert_eq!(std::fs::read(&to).unwrap(), bytes);
    assert_eq!(last, (bytes.len() as u64, bytes.len() as u64));
    // The streams are given back: each operation's ended with it.
    wait("the streams closed", 10, || n.streams().open_now() == 0);

    // The program's last handle gone: no library answers there.
    drop(server);
    assert!(lib.catalog().is_err());
}

/// The same with the library on another machine of the site, not with the Site Manager:
/// the machines' library streams are relayed to that machine's link, which serves it, and
/// the library knows which machine asks (an upload is the machine's that offered it).
#[test]
fn the_media_library_on_another_machine_over_the_link() {
    let d = dir("streams-library-relay");
    let hub = Hub::start(&d.join("hub"), |_| {});
    let holder = hub.join(&d, "MEDIA-PC", "media");
    let server = idn_library::server::LibraryServer::open(&d.join("library"), "MyLibrary").unwrap();
    idn_node::link::handle::serve_library_on(&holder, &server).unwrap();
    hub.sm.serve_library_on(Some("MEDIA-PC")).unwrap();

    let n = hub.join(&d, "REMOTE-PC", "remote");
    let lib = idn_node::link::handle::library_on(&n, Duration::from_secs(10)).unwrap();
    assert_eq!(lib.host_name(), "MyLibrary");
    let bytes: Vec<u8> = (0..400_000u32).map(|i| (i % 249) as u8).collect();
    let local = d.join("Notices.mp4");
    std::fs::write(&local, &bytes).unwrap();
    let (id, existing) = lib.upload(&local, "", &mut |_, _| {}).unwrap();
    assert!(!existing);
    assert_eq!(std::fs::read(d.join("library/Notices.mp4")).unwrap(), bytes);
    let to = d.join("cache/Notices.mp4");
    lib.fetch(&id, &to, &mut |_, _| {}).unwrap();
    assert_eq!(std::fs::read(&to).unwrap(), bytes);

    // No longer pointed there: nothing answers (no library is served in the program).
    hub.sm.serve_library_on(None).unwrap();
    assert!(lib.catalog().is_err());
}

/// The process's CPU time so far (user + system), from `/proc/self/stat` (Linux).
fn cpu_now() -> Duration {
    let s = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
    let f: Vec<&str> = s
        .rsplit(')')
        .next()
        .unwrap_or("")
        .split_whitespace()
        .collect();
    let ticks: u64 = f.get(11).and_then(|v| v.parse().ok()).unwrap_or(0)
        + f.get(12).and_then(|v| v.parse().ok()).unwrap_or(0);
    Duration::from_millis(ticks * 10)
}

/// For profiling (run alone, release, `--ignored --nocapture`): the media library over
/// the link, a large upload and fetch with the library at the Site Manager and on another
/// machine (relayed): throughput and the CPU of both ends (one process) per GB.
/// `IDN_LIBRARY_BENCH_MB` (default 512).
#[test]
#[ignore = "a profile"]
fn library_over_the_link_speed() {
    let mb: usize = std::env::var("IDN_LIBRARY_BENCH_MB")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(512);
    let d = dir("streams-library-speed");
    let bytes: Vec<u8> = (0..mb * 1_048_576).map(|i| (i % 251) as u8).collect();
    let local = d.join("Big.mp4");
    std::fs::write(&local, &bytes).unwrap();
    drop(bytes);
    let report = |what: &str, f: &mut dyn FnMut()| {
        let (t0, c0) = (std::time::Instant::now(), cpu_now());
        f();
        let (t, c) = (t0.elapsed(), cpu_now() - c0);
        let gb = mb as f64 / 1024.0;
        println!(
            "library {what}: {mb} MB in {:.2} s ({:.0} MB/s), CPU {:.2} s ({:.2} s per GB, {:.0}% of a core)",
            t.as_secs_f64(),
            mb as f64 / t.as_secs_f64(),
            c.as_secs_f64(),
            c.as_secs_f64() / gb,
            c.as_secs_f64() / t.as_secs_f64() * 100.0
        );
    };
    for relayed in [false, true] {
        let w = if relayed {
            "relayed"
        } else {
            "at the Site Manager"
        };
        let hub = Hub::start(&d.join(format!("hub-{relayed}")), |_| {});
        let server = idn_library::server::LibraryServer::open(
            &d.join(format!("library-{relayed}")),
            "Bench",
        )
        .unwrap();
        // (Each round's machines in folders of their own: the last round's are still
        // running in this process.)
        let m = d.join(format!("machines-{relayed}"));
        let _holder = if relayed {
            let h = hub.join(&m, "MEDIA-PC", "media");
            idn_node::link::handle::serve_library_on(&h, &server).unwrap();
            hub.sm.serve_library_on(Some("MEDIA-PC")).unwrap();
            Some(h)
        } else {
            hub.sm.serve_library(&server).unwrap();
            None
        };
        let n = hub.join(&m, "REMOTE-PC", "remote");
        let lib = idn_node::link::handle::library_on(&n, Duration::from_secs(10)).unwrap();
        let mut id = String::new();
        report(&format!("upload, {w}"), &mut || {
            id = lib.upload(&local, "", &mut |_, _| {}).unwrap().0;
        });
        let to = d.join(format!("cache-{relayed}/Big.mp4"));
        report(&format!("fetch, {w}"), &mut || {
            lib.fetch(&id, &to, &mut |_, _| {}).unwrap();
        });
        assert_eq!(
            std::fs::metadata(&to).unwrap().len(),
            (mb * 1_048_576) as u64
        );
        let _ = std::fs::remove_file(&to);
    }
}
