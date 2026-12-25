//! Large files over the link (idn-link.md §L.9.2, §L.9.4 test 2, smaller), on the
//! WebSocket link: a 20 MiB file from a machine to the Site Manager (offered, fetched,
//! checked, then its event in the inbox and the machine's copy gone), one from the Site
//! Manager to the machine, and a fetch cut off by the Node stopping and resumed after it
//! starts again.

use crate::common;
use common::{dir, free_tcp, wait};

use idn_node::link::client::{LinkClient, LinkConfig};
use idn_site_manager::link::server::{Config, Listen, OffSite, SiteManager};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

struct Hub {
    rt: tokio::runtime::Runtime,
    sm: SiteManager,
}

impl Hub {
    fn start(dir: &Path) -> (Hub, String) {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let http = free_tcp();
        let cfg = Config {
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
        let sm = rt.block_on(SiteManager::start(cfg)).unwrap();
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
        let token = sm
            .mint_token(None, BTreeMap::new(), Duration::from_secs(60))
            .unwrap()
            .0;
        (Hub { rt, sm }, token)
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

    /// An application's upload of `bytes` as `id`.
    fn put(&self, id: &str, bytes: &[u8]) -> idn_link::files::FileInfo {
        let body = futures::stream::iter(
            bytes
                .chunks(1 << 20)
                .map(|c| Ok::<_, std::io::Error>(c.to_vec()))
                .collect::<Vec<_>>(),
        );
        self.rt
            .block_on(
                self.sm
                    .put_file(id, "show.bin", Some(bytes.len() as u64), body),
            )
            .unwrap_or_else(|e| panic!("{e}"))
    }
}

fn start_node(state: &Path, name: &str) -> LinkClient {
    LinkClient::start(LinkConfig {
        state_dir: state.to_owned(),
        name: name.into(),
        version: "test".into(),
        sites: None,
        settings: None,
        carrier: None,
    })
    .unwrap()
}

/// 20 MiB that differ along their length.
fn data(seed: u32) -> Vec<u8> {
    (0..(20u32 << 20))
        .map(|i| (i.wrapping_mul(2_654_435_761).wrapping_add(seed) >> 24) as u8)
        .collect()
}

fn sha(b: &[u8]) -> String {
    idn_open_protocol::hash::sha256_hex(b)
}

#[test]
fn a_large_file_each_way_and_a_resumed_fetch() {
    let d = dir("files");
    let (hub, token) = Hub::start(&d.join("hub"));
    let state = d.join("press");
    std::fs::create_dir_all(&state).unwrap();
    // Slow enough that the third transfer can be cut off part way.
    std::fs::write(state.join("node.toml"), "[files]\nmax_rate = 4194304\n").unwrap();
    let n = start_node(&state, "press");
    n.enrol(&token).unwrap();
    wait("linked", 20, || n.status().connected);
    let fp = hub.fp("press");

    // Machine to Site Manager: offered, fetched, checked; the event only once whole.
    let up = data(1);
    let id = n.files().offer_bytes(&n, "report.bin", up.clone()).unwrap();
    wait("the Site Manager has the file", 60, || {
        hub.sm.file(&id).is_some()
    });
    let (path, info) = hub.sm.file(&id).unwrap();
    assert_eq!(info.size, up.len() as u64);
    assert_eq!(info.sha256, sha(&up));
    assert_eq!(info.from.as_deref(), Some(fp.as_str()));
    assert_eq!(std::fs::read(path).unwrap(), up);
    wait("its event in the inbox", 10, || {
        hub.sm.inbox(0, 1000).unwrap().iter().any(|(_, f, _, it)| {
            f == &fp
                && it.kind == idn_link::files::KIND
                && serde_json::from_slice::<serde_json::Value>(&it.payload)
                    .is_ok_and(|v| v["id"] == id.as_str() && v["sha256"] == info.sha256.as_str())
        })
    });
    wait("the machine's copy removed", 10, || {
        !state.join("files").join("out").join(&id).exists()
    });

    // Site Manager to machine: uploaded, offered, fetched into files/in.
    let down = data(2);
    let put = hub.put("show-1", &down);
    assert_eq!(put.sha256, sha(&down));
    hub.sm
        .offer_file(&fp, "show-1", Some("show 1.bin"))
        .unwrap();
    wait("the machine has the file", 60, || {
        n.files().get("show-1").is_some()
    });
    let (p, got) = n.files().get("show-1").unwrap();
    assert_eq!(
        (got.name.as_str(), got.sha256.as_str()),
        ("show 1.bin", put.sha256.as_str())
    );
    assert_eq!(std::fs::read(p).unwrap(), down);

    // Cut off part way (the Node stopped), then resumed from what it held.
    let third = data(3);
    hub.put("show-2", &third);
    hub.sm.offer_file(&fp, "show-2", None).unwrap();
    let part = state.join("files").join("in").join("show-2.part");
    wait("part of it fetched", 30, || {
        std::fs::metadata(&part).is_ok_and(|m| m.len() > 4 << 20)
    });
    n.stop();
    drop(n);
    std::thread::sleep(Duration::from_millis(500));
    let held = std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
    assert!(held > 4 << 20 && held < third.len() as u64, "held {held}");
    // (The outbox is free once the stopped client's tasks have ended.)
    let mut again = None;
    wait("the Node started again", 20, || {
        again = LinkClient::start(LinkConfig {
            state_dir: state.clone(),
            name: "press".into(),
            version: "test".into(),
            sites: None,
            settings: None,
            carrier: None,
        })
        .ok();
        again.is_some()
    });
    let n = again.unwrap();
    wait("linked again", 20, || n.status().connected);
    // Resumed, not started over: the part never goes below what was held while the rest
    // comes (one started over is discarded and grows again from 0). Watched throughout,
    // not once before the offer came again.
    let mut least = u64::MAX;
    wait("the resumed file whole", 60, || {
        if let Ok(m) = std::fs::metadata(&part) {
            least = least.min(m.len());
        }
        n.files().get("show-2").is_some()
    });
    assert!(
        least >= held,
        "started over: the part went down to {least} of {held}"
    );
    let (p, got) = n.files().get("show-2").unwrap();
    assert_eq!(got.sha256, sha(&third));
    assert_eq!(std::fs::read(p).unwrap(), third);
    assert!(!part.exists());
    // A program deletes what it has taken.
    assert!(n.files().delete("show-1").unwrap());
    assert!(n.files().get("show-1").is_none());
    n.stop();
}

/// The Node stopped and started while the Site Manager fetches a file it offered (the offer
/// itself taken, and gone from the outbox): its copy is still there, and the file arrives.
#[test]
fn an_offered_file_survives_a_restart() {
    let d = dir("files-restart");
    let (hub, token) = Hub::start(&d.join("hub"));
    let state = d.join("press");
    std::fs::create_dir_all(&state).unwrap();
    // Slow enough to be stopped part way.
    std::fs::write(state.join("node.toml"), "[files]\nmax_rate = 4194304\n").unwrap();
    let n = start_node(&state, "press");
    n.enrol(&token).unwrap();
    wait("linked", 20, || n.status().connected);
    let up = data(4);
    let id = n.files().offer_bytes(&n, "report.bin", up.clone()).unwrap();
    wait("the offer taken", 20, || n.status().queued == 0);
    n.stop();
    n.close_outbox();
    drop(n);
    assert!(hub.sm.file(&id).is_none(), "not whole there yet");
    let n = start_node(&state, "press");
    assert!(state.join("files").join("out").join(&id).exists());
    wait("the Site Manager has the file", 90, || {
        hub.sm.file(&id).is_some()
    });
    assert_eq!(hub.sm.file(&id).unwrap().1.sha256, sha(&up));
    wait("the machine's copy removed", 10, || {
        !state.join("files").join("out").join(&id).exists()
    });
    n.stop();
}

/// A machine joining with a waiting token is no machine of the site until an
/// administrator admits it: no record, no certificate, its link down; admitted, it joins
/// by itself at its next asking. One refused is told so and the token is spent; a second
/// machine can't use a waiting token another holds.
#[test]
fn a_waiting_token_joins_only_once_admitted() {
    let d = dir("waiting");
    let (hub, _) = Hub::start(&d.join("hub"));
    let mint = || {
        hub.sm
            .mint_token_waiting(
                Some("Lobby".into()),
                BTreeMap::new(),
                Duration::from_secs(60),
            )
            .unwrap()
    };
    let (token, rec) = mint();
    assert!(rec.waiting && rec.asked.is_none());
    let state = d.join("lobby");
    std::fs::create_dir_all(&state).unwrap();
    let n = start_node(&state, "lobby-pc");
    let st = n.enrol(&token).unwrap();
    assert!(st.waiting.is_some() && !st.enrolled, "{st:?}");
    let waiting = hub.sm.waiting().unwrap();
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].id, rec.id);
    assert_eq!(waiting[0].asked.as_ref().unwrap().name, "Lobby");
    assert!(hub.sm.machines().unwrap().is_empty(), "no machine yet");
    // Another machine with the same token: refused.
    let other = d.join("other");
    std::fs::create_dir_all(&other).unwrap();
    let o = start_node(&other, "other-pc");
    assert!(o.enrol(&token).is_err());
    assert!(!n.status().enrolled && !n.status().connected);
    // Admitted: joined at its next asking, under the token's name.
    assert!(hub.sm.admit_waiting(&rec.id).unwrap());
    assert!(!hub.sm.admit_waiting(&rec.id).unwrap(), "decided once");
    wait("joined once admitted", 40, || n.status().connected);
    let st = n.status();
    assert!(
        st.enrolled && st.waiting.is_none() && st.waiting_error.is_none(),
        "{st:?}"
    );
    assert_eq!(hub.sm.machines().unwrap().len(), 1);
    assert!(hub.sm.waiting().unwrap().is_empty());
    // The token is spent: its own machine can't enrol with it again.
    assert!(n.enrol(&token).is_err());

    // One refused.
    let (token, rec) = mint();
    let st = o.enrol(&token).unwrap();
    assert!(st.waiting.is_some(), "{st:?}");
    assert!(hub.sm.refuse_waiting(&rec.id).unwrap());
    wait("told it was refused", 40, || o.status().waiting.is_none());
    let st = o.status();
    assert!(!st.enrolled, "{st:?}");
    assert!(st.waiting_error.is_some_and(|e| e.contains("refused")));
    assert!(o.enrol(&token).is_err());
    assert_eq!(hub.sm.machines().unwrap().len(), 1);
    // Each asking and its end were told as events, once (what a host prompts on).
    let events = hub.sm.journal_after(0, 1000).unwrap();
    let of = |name: &str| -> Vec<&serde_json::Value> {
        events.iter().filter(|e| e["event"] == name).collect()
    };
    let asked = of("join_waiting");
    assert_eq!(asked.len(), 2, "{events:?}");
    assert_eq!(asked[0]["machine"], "Lobby");
    assert!(asked[0]["token"].is_string() && asked[0]["fingerprint"].is_string());
    assert_eq!(asked[1]["token"], rec.id.as_str());
    let ended = of("join_waiting_ended");
    assert_eq!(ended.len(), 2, "{events:?}");
    assert_eq!(ended[0]["admitted"], true);
    assert_eq!(ended[1]["admitted"], false);
    assert_eq!(ended[1]["token"], rec.id.as_str());
    n.stop();
    o.stop();
}
