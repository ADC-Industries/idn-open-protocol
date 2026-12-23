//! A link's bandwidth (idn-link.md §L.4.9), a Site Manager and a machine linked in one
//! process over loopback: the sampled figures, a link test each way within its byte cap
//! (on the WebSocket and on QUIC) and within its time limit, a second test refused while
//! one runs, and a test under what the site needs telling `site_link_slow` and its end.

use crate::common;
use common::{dir, free_tcp, free_udp, wait};

use idn_node::link::client::{LinkClient, LinkConfig};
use idn_site_manager::link::server::{
    Config, Door, LinkNeedChange, LinkTest, Listen, Machine, OffSite, SiteManager, TestRefused,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

/// A Site Manager on its own runtime, as a separate process would be.
struct Hub {
    rt: tokio::runtime::Runtime,
    sm: SiteManager,
}

impl Hub {
    /// Reached by QUIC (`quic`) or the WebSocket, its settings changed by `f`.
    fn start(dir: &Path, quic: bool, f: impl FnOnce(&mut Config)) -> Hub {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (http, udp) = (free_tcp(), free_udp());
        let mut cfg = Config {
            data_dir: dir.to_owned(),
            door: if quic {
                Door::Own(format!("127.0.0.1:{udp}").parse().unwrap())
            } else {
                Door::None
            },
            listen: Listen {
                public_urls: vec![if quic {
                    format!("idn://127.0.0.1:{udp}")
                } else {
                    format!("ws://127.0.0.1:{http}/idn/link")
                }],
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
        Hub { rt, sm }
    }

    /// A machine joined by token and linked; its fingerprint.
    fn join(&self, d: &Path, name: &str) -> (LinkClient, String) {
        let token = self
            .sm
            .mint_token(None, BTreeMap::new(), Duration::from_secs(60))
            .unwrap()
            .0;
        let n = LinkClient::start(LinkConfig {
            state_dir: d.join(name),
            name: name.into(),
            version: "test".into(),
            sites: None,
            settings: None,
            carrier: None,
        })
        .unwrap();
        n.enrol(&token).unwrap();
        wait("linked", 20, || n.status().connected);
        let fp = self
            .machines()
            .into_iter()
            .find(|m| m.name == name)
            .unwrap()
            .fingerprint;
        wait("online at the Site Manager", 10, || {
            self.machine(&fp).online.is_some()
        });
        (n, fp)
    }

    fn machines(&self) -> Vec<Machine> {
        self.sm.machines().unwrap()
    }

    fn machine(&self, fp: &str) -> Machine {
        self.machines()
            .into_iter()
            .find(|m| m.fingerprint == fp)
            .unwrap()
    }

    /// The machine's last link test, as its status says.
    fn test(&self, fp: &str) -> Option<LinkTest> {
        self.machine(fp).online.and_then(|o| o.bandwidth.test)
    }

    /// Waits for the machine's link test to end; it, ended.
    fn ended(&self, fp: &str, secs: u64) -> LinkTest {
        let mut t = None;
        wait("the link test to end", secs, || {
            t = self.test(fp).filter(|t| t.state != "running");
            t.is_some()
        });
        t.unwrap()
    }

    /// The site's events of type `name` so far, oldest first.
    fn events(&self, name: &str) -> Vec<Value> {
        self.sm
            .journal_after(0, 100_000)
            .unwrap()
            .into_iter()
            .filter(|e| e["event"] == name)
            .collect()
    }

    fn stop(self) {
        self.rt.shutdown_timeout(Duration::from_secs(2));
    }
}

/// Both ways measured over loopback, each within the byte cap: all of it arrived, a rate
/// far over a megabit, `limited_by` the bytes; told as `site_link_tested`; then the
/// sampled figures (traffic each way, the round trip) come.
fn both_ways_within_the_byte_cap(quic: bool) {
    let d = dir(if quic { "bw-cap-quic" } else { "bw-cap-ws" });
    let hub = Hub::start(&d.join("hub"), quic, |c| {
        c.link.test_mb = 1;
        c.link.test_time = Duration::from_secs(10);
        c.link.sample = Duration::from_secs(2);
    });
    let (n, fp) = hub.join(&d, "FAR-PC");
    assert_eq!(
        n.status().transport,
        Some(if quic { "quic" } else { "websocket" })
    );

    let started = hub.sm.link_test(&fp, &json!({})).unwrap();
    assert_eq!(started["ok"], true);
    assert_eq!(started["max_bytes"], 1 << 20);
    assert_eq!(started["max_ms"], 10_000);
    let t = hub.ended(&fp, 30);
    assert_eq!(t.state, "done", "{t:?}");
    assert_eq!(
        (t.error.as_deref(), t.enough),
        (None, None),
        "nothing needed"
    );
    for (way, leg) in [("up", &t.up), ("down", &t.down)] {
        let leg = leg.as_ref().unwrap_or_else(|| panic!("{way}: {t:?}"));
        assert_eq!(leg.bytes, 1 << 20, "{way}: the cap, all of it");
        assert_eq!(leg.limited_by, "bytes", "{way}");
        // (All of it within a millisecond, on a fast machine: too short a span to
        // say a rate, and none is said.)
        match leg.kbps {
            Some(kbps) => assert!(kbps > 1000, "{way}: {kbps} kbit/s over loopback"),
            None => assert_eq!(leg.ms, 0, "{way}: no rate: {leg:?}"),
        }
        assert!(leg.ms < 10_000, "{way}: {leg:?}");
    }
    wait("the test told", 10, || {
        !hub.events("site_link_tested").is_empty()
    });
    let ev = &hub.events("site_link_tested")[0];
    assert_eq!(
        (ev["level"].as_str(), ev["fingerprint"].as_str()),
        (Some("info"), Some(fp.as_str()))
    );
    assert_eq!(ev["machine"], "FAR-PC");
    assert_eq!(ev["test"]["up"]["bytes"], 1 << 20);
    assert!(
        hub.events("site_link_slow").is_empty(),
        "nothing needed: not slow"
    );

    // The sampled figures: the first round and the one the test overlapped are dropped.
    let mut seen = None;
    wait("a sample", 30, || {
        seen = hub.machine(&fp).online.filter(|o| o.bandwidth.at_ms > 0);
        seen.is_some()
    });
    let o = seen.unwrap();
    let b = &o.bandwidth;
    assert!(o.rtt_ms.is_some_and(|r| r < 1000.0), "{o:?}");
    assert!(b.up_kbps.is_some() && b.down_kbps.is_some(), "{b:?}");
    assert!(b.sample_ms >= 1000, "{b:?}");
    assert!(b.slow.is_empty(), "{b:?}");
    if !quic {
        assert_eq!(
            (b.up_loss_pct, b.down_loss_pct),
            (None, None),
            "TCP says no loss"
        );
    }
    n.stop();
    hub.stop();
}

#[test]
fn a_link_test_on_the_websocket_keeps_to_its_byte_cap() {
    both_ways_within_the_byte_cap(false);
}

#[test]
fn a_link_test_on_quic_keeps_to_its_byte_cap() {
    both_ways_within_the_byte_cap(true);
}

/// A test with room for far more bytes than loopback carries in its time ends on time
/// each way; a second asked while it runs is refused, and one asked after it starts.
#[test]
fn a_link_test_keeps_to_its_time_limit_and_runs_once_at_a_time() {
    let d = dir("bw-time");
    let hub = Hub::start(&d.join("hub"), false, |c| {
        c.link.test_mb = 1024;
        c.link.test_time = Duration::from_millis(300);
    });
    let (n, fp) = hub.join(&d, "FAR-PC");
    // No such machine, and one that isn't on the link.
    assert_eq!(
        hub.sm.link_test(&"0".repeat(64), &json!({})),
        Err(TestRefused::NoSuchMachine)
    );
    assert!(matches!(
        hub.sm.link_test(&fp, &json!({"need_up_kbps": "fast"})),
        Err(TestRefused::Bad(_))
    ));
    let t0 = Instant::now();
    hub.sm.link_test(&fp, &json!({})).unwrap();
    match hub.sm.link_test(&fp, &json!({})) {
        Err(TestRefused::Busy(why)) => assert!(why.contains("runs already"), "{why}"),
        other => panic!("a second test at once: {other:?}"),
    }
    let t = hub.ended(&fp, 30);
    let took = t0.elapsed();
    assert_eq!(t.state, "done", "{t:?}");
    for (way, leg) in [("up", &t.up), ("down", &t.down)] {
        let leg = leg.as_ref().unwrap();
        assert!(leg.ms <= 300 + 2000, "{way}: past its time: {leg:?}");
        assert!(leg.bytes <= 1 << 30, "{way}: {leg:?}");
        if leg.limited_by == "time" {
            assert!(leg.bytes < 1 << 30, "{way}: {leg:?}");
        }
        assert!(leg.kbps.is_some_and(|k| k > 1000), "{way}: {leg:?}");
    }
    assert!(took < Duration::from_secs(15), "the whole test: {took:?}");
    // Ended: another may start.
    hub.sm.link_test(&fp, &json!({})).unwrap();
    hub.ended(&fp, 30);
    n.stop();
    hub.stop();
}

/// The site needs more than the link carries: the test says so (`enough` false, a
/// warning) and the link counts as slow (`site_link_slow`, in its status and as a
/// problem); a test that needs nothing ends it (`site_link_slow` with `over`).
#[test]
fn a_test_under_what_is_needed_tells_site_link_slow() {
    let d = dir("bw-slow");
    let hub = Hub::start(&d.join("hub"), false, |c| {
        c.link.test_mb = 1;
        c.link.test_time = Duration::from_secs(2);
    });
    let (n, fp) = hub.join(&d, "FAR-PC");
    let need = hub
        .sm
        .set_link_need(&LinkNeedChange {
            up_kbps: Some(100_000_000),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(
        (need.up_kbps, need.down_kbps, need.rtt_ms),
        (100_000_000, 0, 500)
    );
    assert_eq!(hub.sm.link_need(), need, "kept");

    let started = hub.sm.link_test(&fp, &json!({})).unwrap();
    assert_eq!(started["need_up_kbps"], 100_000_000, "the site's");
    let t = hub.ended(&fp, 30);
    assert_eq!((t.state.as_str(), t.enough), ("done", Some(false)), "{t:?}");
    let o = hub.machine(&fp).online.unwrap();
    assert_eq!(o.bandwidth.slow, ["test_up"]);
    assert!(o.bandwidth.slow_since_ms.is_some());
    wait("slow told", 10, || !hub.events("site_link_slow").is_empty());
    let slow = &hub.events("site_link_slow")[0];
    assert_eq!(slow["level"], "warning");
    assert_eq!(slow["reasons"], json!(["test_up"]));
    assert!(slow["text"].as_str().unwrap().contains("needed"), "{slow}");
    wait("the test told", 10, || {
        !hub.events("site_link_tested").is_empty()
    });
    assert_eq!(hub.events("site_link_tested")[0]["level"], "warning");

    // A test that needs nothing up: no longer slow.
    hub.sm.link_test(&fp, &json!({"need_up_kbps": 0})).unwrap();
    let t = hub.ended(&fp, 30);
    assert_eq!((t.state.as_str(), t.enough), ("done", None), "{t:?}");
    wait("the end told", 10, || {
        hub.events("site_link_slow").len() == 2
    });
    let over = &hub.events("site_link_slow")[1];
    assert_eq!(
        (over["level"].as_str(), over["over"].as_bool()),
        (Some("ok"), Some(true))
    );
    assert!(hub.machine(&fp).online.unwrap().bandwidth.slow.is_empty());
    n.stop();
    hub.stop();
}
