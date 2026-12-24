//! A Site Manager and a Node linked in one process (idn-link.md; the link's stage 1):
//! token enrolment (good, used, expired, another site's), QUIC and
//! WebSocket links, store and forward across a Site Manager restart (every item once),
//! commands to the machine's program, revocation; a WebSocket link moving to QUIC at an
//! offered address or by hole punching, and back when QUIC is blocked or lost (idn-link.md §L.4.4).

use crate::common;
use common::{dir, free_tcp, free_udp, wait};

use idn_node::link::client::{LinkClient, LinkConfig};
use idn_site_manager::link::server::{Config, Door, Listen, OffSite, SiteManager};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

/// A Site Manager on its own runtime, as a separate process would be.
struct Hub {
    rt: tokio::runtime::Runtime,
    sm: SiteManager,
    udp: u16,
}

impl Hub {
    fn start(dir: &Path, http: u16, udp: u16, quic: bool, ws: bool) -> Hub {
        Self::start_with(dir, http, udp, quic, ws, |_| {})
    }

    /// With the settings changed by `f` before it starts.
    fn start_with(
        dir: &Path,
        http: u16,
        udp: u16,
        quic: bool,
        ws: bool,
        f: impl FnOnce(&mut Config),
    ) -> Hub {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let mut urls = Vec::new();
        if quic {
            urls.push(format!("idn://127.0.0.1:{udp}"));
        }
        if ws {
            urls.push(format!("ws://127.0.0.1:{http}/idn/link"));
        }
        let mut cfg = Config {
            data_dir: dir.to_owned(),
            door: if quic {
                Door::Own(format!("127.0.0.1:{udp}").parse().unwrap())
            } else {
                Door::None
            },
            listen: Listen {
                public_urls: urls,
                ..Listen::default()
            },
            off_site: OffSite {
                // No STUN server on the internet asked from tests.
                stun: Vec::new(),
                ..OffSite::default()
            },
            ..Config::default()
        };
        f(&mut cfg);
        // Started again in the same folder right after a stop, the one before may still
        // hold the database for a moment (its tasks end with the runtime, in their own
        // time): tried again for up to 5 s ("Database already open", seen once in a
        // loaded release run, 2026-11-16).
        let until = std::time::Instant::now() + Duration::from_secs(5);
        let sm = loop {
            match rt.block_on(SiteManager::start(cfg.clone())) {
                Ok(sm) => break sm,
                Err(e)
                    if e.to_string().contains("already open")
                        && std::time::Instant::now() < until =>
                {
                    std::thread::sleep(Duration::from_millis(50))
                }
                Err(e) => panic!("the Site Manager didn't start: {e}"),
            }
        };
        let router = sm.router("test-key".into());
        // Bound before anything may connect: a listener bound inside the task can come
        // after the first caller.
        let l = rt
            .block_on(tokio::net::TcpListener::bind(("127.0.0.1", http)))
            .unwrap();
        rt.spawn(async move {
            axum::serve(
                l,
                router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap();
        });
        Hub { rt, sm, udp }
    }

    fn token(&self, name: Option<&str>, ttl: Duration) -> String {
        let mut tags = BTreeMap::new();
        tags.insert("plant".to_owned(), "PD".to_owned());
        self.sm
            .mint_token(name.map(str::to_owned), tags, ttl)
            .unwrap()
            .0
    }

    /// Item types stored so far, in arrival order.
    fn kinds(&self) -> Vec<String> {
        self.sm
            .inbox(0, 100_000)
            .unwrap()
            .into_iter()
            .map(|(_, _, _, it)| it.kind)
            .collect()
    }

    fn stop(self) {
        self.rt.shutdown_timeout(Duration::from_secs(2));
    }
}

fn node(d: &Path) -> LinkClient {
    LinkClient::start(LinkConfig {
        state_dir: d.join("node"),
        name: "BATCH-PC".into(),
        version: "test".into(),
        sites: None,
        settings: None,
        carrier: None,
    })
    .unwrap()
}

/// A machine of the site that joins again with a second token keeps its tags and gets the
/// new token's too (the new one wins a key both have); its record is still one.
#[test]
fn a_second_token_adds_its_tags() {
    let d = dir("retag");
    let hub = Hub::start(&d.join("hub"), free_tcp(), free_udp(), false, true);
    let n = node(&d);
    let tags = |kv: &[(&str, &str)]| -> BTreeMap<String, String> {
        kv.iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    };
    let mint = |t: BTreeMap<String, String>| {
        hub.sm
            .mint_token(None, t, Duration::from_secs(60))
            .unwrap()
            .0
    };
    n.enrol(&mint(tags(&[("role", "display"), ("room", "a")])))
        .unwrap();
    n.enrol(&mint(tags(&[("pc", "control"), ("room", "b")])))
        .unwrap();
    let want = tags(&[("role", "display"), ("pc", "control"), ("room", "b")]);
    assert_eq!(n.tags(), want, "what the Node was told");
    let all = hub.sm.machines().unwrap();
    assert_eq!(all.len(), 1, "{all:?}");
    assert_eq!(all[0].tags, want);
    // A token with no tags takes none away.
    n.enrol(&mint(BTreeMap::new())).unwrap();
    assert_eq!(hub.sm.machines().unwrap()[0].tags, want);
    n.stop();
    hub.stop();
}

fn messages_cross(quic: bool, ws: bool, want: &str) {
    let d = dir(want);
    let hub = Hub::start(&d.join("hub"), free_tcp(), free_udp(), quic, ws);
    let n = node(&d);
    let st = n
        .enrol(&hub.token(Some("Plant 1 batch"), Duration::from_secs(60)))
        .unwrap();
    // The machine's own name, not the token's (that is only the enrolment's label, N15).
    assert_eq!(st.name, "BATCH-PC");
    assert_eq!(n.tags().get("plant").map(String::as_str), Some("PD"));
    // The site's name machines are given at the join (`site`) is the one it is announced
    // by on the LAN, not its link's host.
    assert_eq!(hub.sm.site_name(), idn_open_protocol::discovery::hostname());
    for i in 0..200 {
        n.send("batch.ticket", format!("{{\"n\":{i}}}").into_bytes())
            .unwrap();
    }
    wait("200 messages stored", 20, || hub.kinds().len() >= 200);
    wait("the outbox empty", 10, || n.status().queued == 0);
    let st = n.status();
    assert!(st.connected, "{st:?}");
    assert_eq!(
        st.transport,
        Some(match want {
            "quic" => "quic",
            _ => "websocket",
        })
    );
    let m = hub.sm.machines().unwrap();
    assert_eq!(m.len(), 1);
    assert_eq!(
        m[0].online.as_ref().map(|o| o.transport.as_str()),
        Some(st.transport.unwrap())
    );
    // The link's round trip, measured by the Site Manager on either transport.
    wait("the link's rtt_ms", 10, || {
        hub.sm.machines().unwrap()[0]
            .online
            .as_ref()
            .and_then(|o| o.rtt_ms)
            .is_some_and(|r| r >= 0.0)
    });
    // Its record took its own name at the hello.
    assert_eq!(m[0].name, "BATCH-PC");
    assert_eq!(hub.kinds().len(), 200, "each once");
    // In the order sent.
    let order: Vec<String> = hub
        .sm
        .inbox(0, 1000)
        .unwrap()
        .into_iter()
        .map(|(_, _, _, it)| String::from_utf8(it.payload).unwrap())
        .collect();
    assert_eq!(
        order,
        (0..200)
            .map(|i| format!("{{\"n\":{i}}}"))
            .collect::<Vec<_>>()
    );
    n.stop();
    hub.stop();
}

#[test]
fn messages_cross_over_quic() {
    messages_cross(true, false, "quic");
}

#[test]
fn messages_cross_over_the_websocket() {
    messages_cross(false, true, "websocket");
}

/// The addresses in the slot's `link.json`.
fn kept_urls(d: &Path) -> Vec<String> {
    let f = d.join("node/sites/site-1/link.json");
    let v: serde_json::Value = serde_json::from_slice(&std::fs::read(f).unwrap()).unwrap();
    serde_json::from_value(v["urls"].clone()).unwrap()
}

/// The Site Manager's addresses follow it (idn-link.md §L.4.5): its hello gives the
/// machine its addresses now, which the machine keeps in place of its token's, the link
/// in use staying up; an address that moves is reached at the next connection.
#[test]
fn a_machine_keeps_the_site_managers_new_addresses() {
    let d = dir("urls");
    let (p, q) = (free_tcp(), free_tcp());
    let at = |port: u16| format!("ws://127.0.0.1:{port}/idn/link");
    let hub = Hub::start(&d.join("hub"), p, free_udp(), false, true);
    let n = node(&d);
    n.enrol(&hub.token(None, Duration::from_secs(60))).unwrap();
    wait("linked", 20, || n.status().connected);
    assert_eq!(kept_urls(&d), [at(p)]);
    hub.stop();
    // Started again on the same port, saying it will be at Q from now on (only): the
    // address the link came in at (P) is kept last beside the new list, as a list that
    // doesn't reach the Site Manager from here can't take away the one that does.
    let hub = Hub::start_with(&d.join("hub"), p, free_udp(), false, true, |c| {
        c.listen.public_urls = vec![at(q)];
    });
    wait("linked again", 60, || n.status().connected);
    wait("the new addresses kept", 20, || {
        kept_urls(&d) == [at(q), at(p)]
    });
    // The link as it was: still up, still carrying.
    std::thread::sleep(Duration::from_millis(2500));
    assert!(n.status().connected, "{:?}", n.status());
    n.send("a.same", b"1".to_vec()).unwrap();
    wait("stored", 20, || hub.kinds().contains(&"a.same".to_owned()));
    hub.stop();
    // Moved to Q only: found there.
    let hub = Hub::start_with(&d.join("hub"), q, free_udp(), false, true, |c| {
        c.listen.public_urls = vec![at(q)];
    });
    wait("linked at the new address", 90, || n.status().connected);
    n.send("a.moved", b"2".to_vec()).unwrap();
    wait("stored there", 20, || {
        hub.kinds().contains(&"a.moved".to_owned())
    });
    wait("only the new address kept", 20, || kept_urls(&d) == [at(q)]);
    n.stop();
    hub.stop();
}

#[test]
fn tokens_work_once_and_only_for_their_site_and_time() {
    let d = dir("tokens");
    let hub = Hub::start(&d.join("hub"), free_tcp(), free_udp(), true, true);
    let tok = hub.token(None, Duration::from_secs(60));
    let a = node(&d.join("a"));
    a.enrol(&tok).unwrap();
    // Used.
    let b = node(&d.join("b"));
    let e = b.enrol(&tok).unwrap_err().to_string();
    assert!(e.contains("already used"), "{e}");
    // Expired.
    let old = hub.token(None, Duration::from_millis(1));
    std::thread::sleep(Duration::from_millis(20));
    let e = b.enrol(&old).unwrap_err().to_string();
    assert!(e.contains("expired"), "{e}");
    // Another site's token pointed at this Site Manager: the CA doesn't match.
    let other = Hub::start(&d.join("other"), free_tcp(), free_udp(), true, false);
    let mut t =
        idn_link::token::Token::decode(&other.token(None, Duration::from_secs(60))).unwrap();
    t.urls = vec![format!("idn://127.0.0.1:{}", hub.udp)];
    let e = b.enrol(&t.encode()).unwrap_err().to_string();
    assert!(
        e.contains("another CA") || e.contains("not the site"),
        "{e}"
    );
    // Withdrawn.
    let w = hub.token(None, Duration::from_secs(60));
    let id = idn_link::token::Token::decode(&w).unwrap().id_hex();
    assert!(hub.sm.revoke_token(&id).unwrap());
    let e = b.enrol(&w).unwrap_err();
    assert_eq!(
        idn_common::code::code_of(&e),
        idn_common::code::Code::CodeRevoked
    );
    let e = e.to_string();
    assert!(e.contains("unknown token"), "{e}");
    a.stop();
    b.stop();
    other.stop();
    hub.stop();
}

#[test]
fn nothing_is_lost_or_doubled_across_a_site_manager_restart() {
    let d = dir("restart");
    let (http, udp) = (free_tcp(), free_udp());
    let hub = Hub::start(&d.join("hub"), http, udp, true, true);
    let n = node(&d);
    n.enrol(&hub.token(None, Duration::from_secs(60))).unwrap();
    for i in 0..50 {
        n.send("a.before", vec![i]).unwrap();
    }
    wait("the first 50", 20, || hub.kinds().len() == 50);
    hub.stop();
    // Offline: kept on disk.
    for i in 0..50 {
        n.send("a.during", vec![i]).unwrap();
    }
    assert!(n.status().queued >= 50);
    let hub = Hub::start(&d.join("hub"), http, udp, true, true);
    wait("the other 50", 40, || hub.kinds().len() >= 100);
    std::thread::sleep(Duration::from_millis(300));
    let k = hub.kinds();
    assert_eq!(k.len(), 100, "each once");
    assert_eq!(k.iter().filter(|k| *k == "a.during").count(), 50);
    n.stop();
    hub.stop();
}

#[test]
fn commands_reach_the_program_and_revocation_cuts_the_machine_off() {
    let d = dir("commands");
    let hub = Hub::start(&d.join("hub"), free_tcp(), free_udp(), true, true);
    let n = node(&d);
    n.enrol(&hub.token(None, Duration::from_secs(60))).unwrap();
    let mut cmds = n.commands().unwrap();
    // The machine's program: echoes in capitals.
    idn_node::link::client::runtime().spawn(async move {
        while let Some(c) = cmds.recv().await {
            let p = c.payload.to_ascii_uppercase();
            c.answer(true, p);
        }
    });
    wait("online", 20, || n.status().connected);
    let fp = hub.sm.machines().unwrap()[0].fingerprint.clone();
    let (st, p) = hub
        .rt
        .block_on(hub.sm.command(
            &fp,
            "plant.scan",
            b"customers".to_vec(),
            Duration::from_secs(5),
        ))
        .unwrap();
    assert_eq!(
        (st, p.as_slice()),
        (idn_link::wire::ST_OK, b"CUSTOMERS".as_slice())
    );
    hub.sm.revoke(&fp).unwrap();
    wait("disconnected", 10, || !n.status().connected);
    std::thread::sleep(Duration::from_secs(3));
    assert!(!n.status().connected, "a revoked machine stays out");
    assert!(hub.sm.machines().unwrap()[0].revoked);
    n.stop();
    hub.stop();
}

/// A Node that stops closes its link: the Site Manager lists it offline at once, not
/// when the link times out (about 32 s).
fn offline_at_once_after_a_stop(quic: bool, ws: bool, name: &str) {
    let d = dir(name);
    let hub = Hub::start(&d.join("hub"), free_tcp(), free_udp(), quic, ws);
    let n = node(&d);
    n.enrol(&hub.token(None, Duration::from_secs(60))).unwrap();
    wait("online at the Site Manager", 20, || {
        hub.sm.machines().unwrap()[0].online.is_some()
    });
    let at = std::time::Instant::now();
    n.stop();
    wait("offline at the Site Manager", 3, || {
        hub.sm.machines().unwrap()[0].online.is_none()
    });
    assert!(at.elapsed() < Duration::from_secs(3), "{:?}", at.elapsed());
    hub.stop();
}

#[test]
fn a_stopped_node_is_offline_at_once_over_quic() {
    offline_at_once_after_a_stop(true, false, "stop-quic");
}

#[test]
fn a_stopped_node_is_offline_at_once_over_the_websocket() {
    offline_at_once_after_a_stop(false, true, "stop-ws");
}

#[test]
fn a_program_sends_through_the_local_api_and_needs_the_token() {
    let d = dir("localapi");
    let hub = Hub::start(&d.join("hub"), free_tcp(), free_udp(), true, false);
    let n = node(&d);
    n.enrol(&hub.token(None, Duration::from_secs(60))).unwrap();
    let token = idn_node::link::local_api::token(&d.join("node")).unwrap();
    let port = free_tcp();
    let router = idn_node::link::local_api::router(n.clone(), token.clone());
    idn_node::link::client::runtime().spawn(async move {
        let l = tokio::net::TcpListener::bind(("127.0.0.1", port))
            .await
            .unwrap();
        idn_node::link::local_api::serve(l, router, std::future::pending())
            .await
            .unwrap();
    });
    std::thread::sleep(Duration::from_millis(200));
    let call_at = |host: &str, auth: &str, body: &str| -> String {
        use std::io::{Read, Write};
        let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        write!(
            s,
            "POST /messages HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {auth}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        out
    };
    let local_host = format!("127.0.0.1:{port}");
    let call = |auth: &str, body: &str| call_at(&local_host, auth, body);
    assert!(call("wrong", r#"{"type":"a.b","payload":1}"#).starts_with("HTTP/1.1 401"));
    // A name that isn't loopback: refused for the Host, whatever the token.
    let foreign = call_at("example.com", &token, r#"{"type":"a.b","payload":1}"#);
    assert!(foreign.starts_with("HTTP/1.1 403"), "{foreign}");
    assert!(
        foreign.contains("Host must be a loopback name"),
        "{foreign}"
    );
    assert!(call(&token, r#"{"type":"Bad Type","payload":1}"#).starts_with("HTTP/1.1 400"));
    // The Node's own audit records: refused, never stored (the wait below sees only the
    // ticket).
    let forged = call(
        &token,
        r#"{"type":"audit.action","payload":{"command":"action.run","ok":true}}"#,
    );
    assert!(forged.starts_with("HTTP/1.1 403"), "{forged}");
    assert!(forged.contains("audit."), "{forged}");
    let ok = call(&token, r#"{"type":"batch.ticket","payload":{"ticket":7}}"#);
    assert!(ok.starts_with("HTTP/1.1 200"), "{ok}");
    wait("stored", 20, || hub.kinds() == ["batch.ticket"]);
    n.stop();
    hub.stop();
}

// ---- a WebSocket link moving to QUIC (idn-link.md §L.4.4)

/// The stored payloads, in arrival order.
fn payloads(hub: &Hub) -> Vec<String> {
    hub.sm
        .inbox(0, 100_000)
        .unwrap()
        .into_iter()
        .map(|(_, _, _, it)| String::from_utf8(it.payload).unwrap())
        .collect()
}

/// The machine's link as the Site Manager sees it: (transport, via, error).
fn online(hub: &Hub) -> Option<(String, Option<String>, Option<String>)> {
    let m = hub.sm.machines().unwrap().pop()?;
    m.online.map(|o| (o.transport, o.quic_via, o.quic_error))
}

/// Machines given the WebSocket only, QUIC listening: first offered an address where
/// nothing answers (QUIC blocked: the link stays on the WebSocket and says why), then the
/// real one (it moves to QUIC at once, nothing lost, doubled or out of order across the
/// move); the QUIC link lost (the Site Manager restarted without QUIC): back on the
/// WebSocket.
#[test]
fn a_websocket_link_moves_to_quic_at_the_address_offered_and_back() {
    let d = dir("upgrade");
    let (http, udp, dead) = (free_tcp(), free_udp(), free_udp());
    let hub = Hub::start_with(&d.join("hub"), http, udp, true, true, |c| {
        c.listen.public_urls.retain(|u| u.starts_with("ws://"));
        c.off_site.quic_public = vec![format!("127.0.0.1:{dead}")];
        c.link.timings.quic_timeout_s = 1;
    });
    let n = node(&d);
    n.enrol(&hub.token(None, Duration::from_secs(60))).unwrap();
    for i in 0..100 {
        n.send("a.ws", format!("{i}").into_bytes()).unwrap();
    }
    wait("QUIC tried and failed", 20, || {
        n.status()
            .quic_error
            .is_some_and(|e| e.contains(&format!("127.0.0.1:{dead}")))
    });
    let st = n.status();
    assert_eq!(st.transport, Some("websocket"), "{st:?}");
    wait("the failure shown at the Site Manager", 10, || {
        online(&hub).is_some_and(|(t, _, e)| t == "websocket" && e.is_some())
    });
    // The real address: moved at once, while items are on their way.
    hub.sm
        .set_quic_public(&[format!("127.0.0.1:{udp}")])
        .unwrap();
    for i in 100..300 {
        n.send("a.move", format!("{i}").into_bytes()).unwrap();
    }
    wait("on QUIC", 20, || n.status().transport == Some("quic"));
    let st = n.status();
    assert_eq!(
        (st.quic_via, st.quic_error.as_deref()),
        (Some("direct"), None)
    );
    wait("on QUIC at the Site Manager", 10, || {
        online(&hub) == Some(("quic".to_owned(), Some("direct".to_owned()), None))
    });
    wait("all 300 stored", 20, || hub.kinds().len() >= 300);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        payloads(&hub),
        (0..300).map(|i| i.to_string()).collect::<Vec<_>>(),
        "each once, in order"
    );
    // The QUIC link lost: the Site Manager comes back without QUIC (its idle timeout,
    // 30 s, tells the machine).
    hub.stop();
    let hub = Hub::start_with(&d.join("hub"), http, udp, false, true, |_| {});
    wait("back on the WebSocket", 60, || {
        let st = n.status();
        st.transport == Some("websocket")
            && st.quic_error.is_some_and(|e| e.contains("QUIC link ended"))
    });
    n.send("a.back", b"300".to_vec()).unwrap();
    wait("stored over the WebSocket", 20, || hub.kinds().len() >= 301);
    n.stop();
    hub.stop();
}

/// A stand-in STUN server on loopback: answers each Binding request with the address it
/// came from, or (`skew`) that address's port plus one for every asker but the Site
/// Manager's QUIC port (a router that maps each destination anew: a symmetric NAT).
fn stun_server(rt: &tokio::runtime::Runtime, skew_but: Option<u16>) -> String {
    use idn_nat::stun;
    let sock = rt
        .block_on(tokio::net::UdpSocket::bind("127.0.0.1:0"))
        .unwrap();
    let at = sock.local_addr().unwrap();
    rt.spawn(async move {
        let mut buf = [0u8; 1500];
        loop {
            let Ok((n, from)) = sock.recv_from(&mut buf).await else {
                return;
            };
            let Some(tx) = stun::txid_of(&buf[..n]) else {
                continue;
            };
            let mut seen = from;
            if let Some(sm) = skew_but
                && from.port() != sm
            {
                seen.set_port(from.port().wrapping_add(1).max(1));
            }
            let _ = sock.send_to(&stun::success(&tx, seen), from).await;
        }
    });
    at.to_string()
}

/// No address forwarded: the Site Manager learns its QUIC socket's address by STUN
/// (through the QUIC socket itself), the machine its own, they swap them over the
/// WebSocket, both punch, and the link moves to QUIC.
#[test]
fn a_websocket_link_moves_to_quic_by_hole_punching() {
    let d = dir("punch");
    let stun_rt = tokio::runtime::Runtime::new().unwrap();
    let stun = stun_server(&stun_rt, None);
    let (http, udp) = (free_tcp(), free_udp());
    let hub = Hub::start_with(&d.join("hub"), http, udp, true, true, |c| {
        c.listen.public_urls.retain(|u| u.starts_with("ws://"));
        c.off_site.stun = vec![stun.clone()];
    });
    wait("the Site Manager's address learned", 10, || {
        hub.sm.reach().learned == Some(format!("127.0.0.1:{udp}").parse().unwrap())
    });
    let n = node(&d);
    n.enrol(&hub.token(None, Duration::from_secs(60))).unwrap();
    wait("on QUIC", 30, || n.status().transport == Some("quic"));
    assert_eq!(n.status().quic_via, Some("punched"));
    wait("punched, at the Site Manager", 10, || {
        online(&hub) == Some(("quic".to_owned(), Some("punched".to_owned()), None))
    });
    for i in 0..50 {
        n.send("a.punched", vec![i]).unwrap();
    }
    wait("50 stored", 20, || hub.kinds().len() >= 50);
    n.stop();
    hub.stop();
}

/// Two STUN servers that see the machine at different ports (a symmetric NAT): no
/// punching, the link stays on the WebSocket, and both sides say why.
#[test]
fn a_symmetric_nat_keeps_the_websocket_and_says_so() {
    let d = dir("symmetric");
    let stun_rt = tokio::runtime::Runtime::new().unwrap();
    let (http, udp) = (free_tcp(), free_udp());
    let one = stun_server(&stun_rt, None);
    let two = stun_server(&stun_rt, Some(udp));
    let hub = Hub::start_with(&d.join("hub"), http, udp, true, true, |c| {
        c.listen.public_urls.retain(|u| u.starts_with("ws://"));
        c.off_site.stun = vec![one.clone(), two.clone()];
    });
    wait("the Site Manager's address learned", 10, || {
        hub.sm.reach().learned.is_some()
    });
    let n = node(&d);
    n.enrol(&hub.token(None, Duration::from_secs(60))).unwrap();
    wait("hole punching refused", 20, || {
        n.status()
            .quic_error
            .is_some_and(|e| e.contains("symmetric NAT"))
    });
    assert_eq!(n.status().transport, Some("websocket"));
    wait("said at the Site Manager", 10, || {
        online(&hub).is_some_and(|(_, _, e)| e.is_some_and(|e| e.contains("symmetric NAT")))
    });
    n.send("a.ws", b"1".to_vec()).unwrap();
    wait("stored over the WebSocket", 20, || hub.kinds().len() == 1);
    n.stop();
    hub.stop();
}

/// Snapshots are every Site Manager's, not the sidecar's alone: one without
/// `Config::endpoint` writes one into its snapshot folder.
#[test]
fn a_site_manager_that_is_not_a_sidecar_takes_snapshots() {
    let d = dir("full-snapshot");
    let snaps = d.join("snaps");
    std::fs::create_dir_all(&snaps).unwrap();
    let allowed = snaps.clone();
    let hub = Hub::start_with(&d.join("hub"), free_tcp(), free_udp(), false, true, |c| {
        c.snapshot_dirs = vec![allowed];
    });
    let v = hub.sm.snapshot(&snaps.join("s1")).unwrap();
    assert!(snaps.join("s1").join("snapshot.json").is_file(), "{v}");
    // Outside the folder: refused.
    let e = hub.sm.snapshot(&d.join("elsewhere")).unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied, "{e}");
    hub.stop();
}

/// Remote access is one setting (idn-site-manager.md §SM.17.2): a wrong part changes
/// nothing, a token left out stays and is never shown, and the reach names each service.
#[test]
fn remote_access_is_one_setting_and_the_reach_names_each_service() {
    use idn_site_manager::link::server::{Reached, RemoteAccess, TunnelAccess};
    let d = dir("remote-access");
    let hub = Hub::start(&d.join("hub"), free_tcp(), free_udp(), true, true);
    let r = hub.sm.reach();
    assert_eq!(r.services.machine_link, Reached::ViaWebsocket, "{r:?}");
    assert_eq!(r.services.site_media, Reached::No);
    assert!(!r.site_media.on);
    let mut ra = RemoteAccess {
        quic_public: vec!["10.8.0.1:29206".into(), "127.0.0.1:29206".into()],
        stun: Vec::new(),
        portmap: false,
        tunnel: Some(TunnelAccess {
            mode: "token".into(),
            token: Some("t0ken".into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    // A bad part: nothing changes.
    let mut bad = ra.clone();
    bad.site_media.sound = Some("loud".into());
    assert!(hub.sm.set_remote_access(bad).is_err());
    assert!(hub.sm.remote_access().quic_public.is_empty());
    hub.sm.set_remote_access(ra.clone()).unwrap();
    let got = hub.sm.remote_access();
    assert_eq!(got.quic_public, ["10.8.0.1:29206", "127.0.0.1:29206"]);
    assert_eq!(
        hub.sm.quic_addresses(),
        ["10.8.0.1:29206", "127.0.0.1:29206"],
        "what machines are told, in order"
    );
    // An entry that isn't a host:port refuses the whole setting, and is named.
    let mut bad = ra.clone();
    bad.quic_public.push("hub.example.com".into());
    let e = hub.sm.set_remote_access(bad).unwrap_err();
    assert!(e.to_string().contains("hub.example.com"), "{e}");
    assert_eq!(hub.sm.remote_access().quic_public.len(), 2);
    let t = got.tunnel.clone().unwrap();
    assert!(t.token_set && t.token.is_none(), "{t:?}");
    assert!(!serde_json::to_string(&got).unwrap().contains("t0ken"));
    // Forwarded: the door's services are reached on it.
    let r = hub.sm.reach();
    assert_eq!(r.services.machine_link, Reached::Yes, "{r:?}");
    // The token left out: kept.
    ra.tunnel.as_mut().unwrap().token = None;
    ra.portmap = false;
    hub.sm.set_remote_access(ra).unwrap();
    assert!(hub.sm.remote_access().tunnel.unwrap().token_set);
    hub.stop();
}
