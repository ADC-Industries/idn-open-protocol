//! Several Site Managers in one process behind one HTTP listener, routed by `Host`
//! (idn-site-manager-tenants.md): each tenant's machines link to it alone, a machine
//! enrolled with one tenant is refused by another, items and events stay apart, each
//! tenant's API key and trusted proxies are its own, unknown hosts get nothing, and
//! tenants come and go while it serves.
//!
//! The tenants' hosts are `127.0.0.1` and `localhost`: two names for this machine, so the
//! machines' own WebSocket addresses carry the `Host` without a name server.

use crate::common;
use common::{dir, free_tcp, wait};

use idn_node::link::client::{LinkClient, LinkConfig};
use idn_site_manager::link::server::{Config, Listen, SidecarOptions, SiteManager};
use idn_site_manager::link::tenants::{TenantOptions, Tenants};
use idn_web::TrustedProxies;
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const A: &str = "127.0.0.1";
const B: &str = "localhost";
const KEY_A: &str = "key-of-tenant-a";
const KEY_B: &str = "key-of-tenant-b";
/// What the test's proxy says every connection came from.
const FORWARDED: &str = "203.0.113.7";

fn start_sm(rt: &tokio::runtime::Runtime, data: &Path, url: String) -> SiteManager {
    rt.block_on(SiteManager::start(Config {
        data_dir: data.to_owned(),
        listen: Listen {
            public_urls: vec![url],
            ..Listen::default()
        },
        endpoint: Some(SidecarOptions {
            revocations_first: false,
            voice: false,
            messaging: None,
            voice_https: None,
        }),
        ..Config::default()
    }))
    .unwrap()
}

/// A proxy in front of the listener, as a tunnel is: each connection's request head given
/// `X-Forwarded-For: FORWARDED`, then the bytes both ways (the WebSocket after it).
async fn proxy(l: tokio::net::TcpListener, to: u16) {
    loop {
        let Ok((mut c, _)) = l.accept().await else {
            continue;
        };
        tokio::spawn(async move {
            let mut head = Vec::new();
            let mut b = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                if c.read(&mut b).await.ok()? == 0 || head.len() > 16384 {
                    return None;
                }
                head.push(b[0]);
            }
            let text = String::from_utf8_lossy(&head).into_owned();
            let (first, rest) = text.split_once("\r\n")?;
            let mut s = tokio::net::TcpStream::connect(("127.0.0.1", to))
                .await
                .ok()?;
            let head = format!("{first}\r\nX-Forwarded-For: {FORWARDED}\r\n{rest}");
            s.write_all(head.as_bytes()).await.ok()?;
            tokio::io::copy_bidirectional(&mut c, &mut s).await.ok()?;
            Some(())
        });
    }
}

/// A request to the listener with `host` as its `Host`: (status, JSON body or null).
fn call(port: u16, host: &str, key: Option<&str>, path: &str) -> (u16, Value) {
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let auth = key.map_or(String::new(), |k| format!("Authorization: Bearer {k}\r\n"));
    write!(
        s,
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n{auth}\r\n"
    )
    .unwrap();
    let mut out = Vec::new();
    let _ = s.read_to_end(&mut out);
    let text = String::from_utf8_lossy(&out).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head
        .split(' ')
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    let body = if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        dechunk(body)
    } else {
        body.to_owned()
    };
    (status, serde_json::from_str(&body).unwrap_or(Value::Null))
}

fn dechunk(mut s: &str) -> String {
    let mut out = String::new();
    while let Some((size, rest)) = s.split_once("\r\n") {
        let n = usize::from_str_radix(size.trim(), 16).unwrap_or(0);
        if n == 0 || rest.len() < n {
            break;
        }
        out.push_str(&rest[..n]);
        s = rest[n..].trim_start_matches("\r\n");
    }
    out
}

fn node(d: &Path, name: &str) -> LinkClient {
    LinkClient::start(LinkConfig {
        state_dir: d.join(name),
        name: name.into(),
        version: "test".into(),
        sites: None,
        settings: None,
        carrier: None,
    })
    .unwrap()
}

fn token(sm: &SiteManager) -> String {
    sm.mint_token(None, BTreeMap::new(), Duration::from_secs(60))
        .unwrap()
        .0
}

fn fingerprint_of(sm: &SiteManager, name: &str) -> String {
    sm.machines()
        .unwrap()
        .into_iter()
        .find(|m| m.name == name)
        .map(|m| m.fingerprint)
        .unwrap_or_else(|| panic!("no machine {name}"))
}

/// Where the machine's link came from, as its Site Manager has it.
fn linked_from(sm: &SiteManager, fp: &str) -> Option<String> {
    sm.machines()
        .unwrap()
        .into_iter()
        .find(|m| m.fingerprint == fp)
        .and_then(|m| m.online)
        .map(|o| o.address)
}

/// A copy of an enrolled machine (its key and site slot, so the same certificate and
/// fingerprint) whose site addresses are `urls`.
fn copy_machine(from: &Path, to: &Path, urls: &[String]) {
    let (fs, ts) = (from.join("sites/site-1"), to.join("sites/site-1"));
    std::fs::create_dir_all(&ts).unwrap();
    std::fs::copy(from.join("device.key"), to.join("device.key")).unwrap();
    for f in ["device.key", "ca.crt", "device.crt", "crl.der"] {
        if fs.join(f).exists() {
            std::fs::copy(fs.join(f), ts.join(f)).unwrap();
        }
    }
    let mut site: Value =
        serde_json::from_slice(&std::fs::read(fs.join("link.json")).unwrap()).unwrap();
    site["urls"] = serde_json::json!(urls);
    std::fs::write(ts.join("link.json"), serde_json::to_vec(&site).unwrap()).unwrap();
}

#[test]
fn tenants_are_routed_by_host_and_kept_apart() {
    let d = dir("tenants");
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let (http, front) = (free_tcp(), free_tcp());
    let url = |host: &str| format!("ws://{host}:{front}/idn/link");
    let sm_a = start_sm(&rt, &d.join("a"), url(A));
    let sm_b = start_sm(&rt, &d.join("b"), url(B));
    let tenants = Tenants::new();
    // A believes the proxy on this machine (the default); B believes no one.
    tenants
        .add(
            A,
            sm_a.clone(),
            TenantOptions {
                api_key: KEY_A.into(),
                trust: TrustedProxies::default(),
            },
        )
        .unwrap();
    tenants
        .add(
            B,
            sm_b.clone(),
            TenantOptions {
                api_key: KEY_B.into(),
                trust: TrustedProxies {
                    loopback: false,
                    addrs: Vec::new(),
                },
            },
        )
        .unwrap();
    // Refused: a host taken (any case), a volume another tenant has, a host with a port.
    let opts = |k: &str| TenantOptions {
        api_key: k.into(),
        trust: TrustedProxies::default(),
    };
    assert!(
        tenants
            .add("LocalHost", sm_b.clone(), opts("other"))
            .is_err()
    );
    assert!(
        tenants
            .add("c.example", sm_a.clone(), opts("other"))
            .is_err()
    );
    assert!(
        tenants
            .add("c.example:8080", sm_a.clone(), opts("other"))
            .is_err()
    );
    assert_eq!(tenants.hosts(), vec![A.to_owned(), B.to_owned()]);
    let router = tenants.router();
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
    let p = rt
        .block_on(tokio::net::TcpListener::bind(("127.0.0.1", front)))
        .unwrap();
    rt.spawn(proxy(p, http));

    // A host no tenant has: nothing, not the API, not a link; /healthz for any host.
    let (st, v) = call(http, "nobody.example", Some(KEY_A), "/api/machines");
    assert_eq!(st, 404, "{v}");
    assert_eq!(v["ok"], false);
    assert_eq!(call(http, "nobody.example", None, "/idn/link").0, 404);
    assert_eq!(call(http, "", Some(KEY_A), "/api/machines").0, 404);
    assert_eq!(call(http, "nobody.example", None, "/healthz").0, 200);
    // Each key at its own tenant only; the host in any case, with a port.
    assert_eq!(call(http, A, Some(KEY_A), "/api/machines").0, 200);
    assert_eq!(call(http, B, Some(KEY_A), "/api/machines").0, 401);
    let b_shouted = format!("LOCALHOST:{http}");
    assert_eq!(call(http, &b_shouted, Some(KEY_B), "/api/machines").0, 200);
    assert_eq!(call(http, A, Some(KEY_B), "/api/machines").0, 401);

    // A machine for each, through the proxy.
    let na = node(&d, "machine-a");
    na.enrol(&token(&sm_a)).unwrap();
    let nb = node(&d, "machine-b");
    nb.enrol(&token(&sm_b)).unwrap();
    wait("both online", 20, || {
        na.status().connected && nb.status().connected
    });
    let fp_a = fingerprint_of(&sm_a, "machine-a");
    let fp_b = fingerprint_of(&sm_b, "machine-b");
    assert_eq!(sm_a.machines().unwrap().len(), 1);
    assert_eq!(sm_b.machines().unwrap().len(), 1);
    // Each tenant's own trusted proxies: A takes the proxy's word, B the connection's.
    assert_eq!(linked_from(&sm_a, &fp_a).as_deref(), Some(FORWARDED));
    assert_eq!(linked_from(&sm_b, &fp_b).as_deref(), Some("127.0.0.1"));

    // Items and events stay with their tenant.
    for i in 0..2 {
        na.send("test.a", format!("{{\"n\":{i}}}").into_bytes())
            .unwrap();
    }
    nb.send("test.b", b"{}".to_vec()).unwrap();
    wait("stored", 20, || {
        sm_a.inbox(0, 100).unwrap().len() == 2 && sm_b.inbox(0, 100).unwrap().len() == 1
    });
    let only = |sm: &SiteManager, fp: &str, kind: &str| {
        sm.inbox(0, 100)
            .unwrap()
            .iter()
            .all(|(_, from, _, it)| from == fp && it.kind == kind)
    };
    assert!(only(&sm_a, &fp_a, "test.a"));
    assert!(only(&sm_b, &fp_b, "test.b"));
    let (_, ev_a) = call(http, A, Some(KEY_A), "/api/events?after=0");
    let (_, ev_b) = call(http, B, Some(KEY_B), "/api/events?after=0");
    let (ev_a, ev_b) = (ev_a["events"].to_string(), ev_b["events"].to_string());
    assert!(ev_a.contains(&fp_a) && !ev_a.contains(&fp_b), "{ev_a}");
    assert!(ev_b.contains(&fp_b) && !ev_b.contains(&fp_a), "{ev_b}");

    // A's machine sent to B's host: B's CA never signed it, so no link, and B doesn't
    // know it. The same copy sent to A's host links (the copy itself is sound).
    na.stop();
    wait("a offline", 10, || !na.status().connected);
    copy_machine(&d.join("machine-a"), &d.join("a-at-b"), &[url(B)]);
    copy_machine(&d.join("machine-a"), &d.join("a-at-a"), &[url(A)]);
    let wrong = node(&d, "a-at-b");
    std::thread::sleep(Duration::from_secs(5));
    assert!(!wrong.status().connected, "a machine of A's linked to B");
    assert!(
        sm_b.machines()
            .unwrap()
            .iter()
            .all(|m| m.fingerprint != fp_a)
    );
    let right = node(&d, "a-at-a");
    wait("the copy at A", 20, || right.status().connected);
    assert!(!wrong.status().connected);
    wrong.stop();
    right.stop();

    // B removed while serving: its host answers nothing, its machine's link closed and
    // not taken again.
    let gone = rt
        .block_on(tenants.remove("LOCALHOST"))
        .expect("B was there");
    assert_eq!(gone.data_dir(), sm_b.data_dir());
    assert_eq!(call(http, B, Some(KEY_B), "/api/machines").0, 404);
    wait("b offline", 10, || !nb.status().connected);
    std::thread::sleep(Duration::from_secs(3));
    assert!(
        !nb.status().connected,
        "a removed tenant's machine linked again"
    );
    // Another tenant at that host, added while serving: its own key, nothing of B's.
    let sm_c = start_sm(&rt, &d.join("c"), url(B));
    // (Not with A's key, nor with none.)
    assert!(tenants.add(B, sm_c.clone(), opts(KEY_A)).is_err());
    assert!(tenants.add(B, sm_c.clone(), opts(" ")).is_err());
    tenants
        .add(
            B,
            sm_c.clone(),
            TenantOptions {
                api_key: "key-of-tenant-c".into(),
                trust: TrustedProxies::default(),
            },
        )
        .unwrap();
    assert_eq!(call(http, B, Some(KEY_B), "/api/machines").0, 401);
    let (st, list) = call(http, B, Some("key-of-tenant-c"), "/api/machines");
    assert_eq!(st, 200);
    assert_eq!(list, serde_json::json!([]));
    // A untouched throughout.
    let (_, list) = call(http, A, Some(KEY_A), "/api/machines");
    assert_eq!(list.as_array().map(Vec::len), Some(1));
    nb.stop();
    rt.block_on(tenants.shutdown());
    rt.shutdown_timeout(Duration::from_secs(2));
}
