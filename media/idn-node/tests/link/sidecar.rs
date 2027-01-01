//! The Site Manager as an application's endpoint (idn-site-manager-sidecar.md): the event
//! stream (items with frozen tags, acknowledged one by one, sent again after a reconnect,
//! refused into dead letters; the journal of events), revocations applied before links,
//! snapshots and a restore that recovers machines enrolled after the snapshot, a
//! machine's version compatibility, and a clean stop.

use crate::common;
use common::{dir, free_tcp, wait};

use futures::{SinkExt, StreamExt};
use idn_node::link::client::{LinkClient, LinkConfig};
use idn_site_manager::link::server::{Config, Listen, SidecarOptions, SiteManager};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

const KEY: &str = "test-key";

struct Hub {
    rt: tokio::runtime::Runtime,
    sm: SiteManager,
    http: u16,
}

impl Hub {
    /// A sidecar on WebSocket links only, at `http`.
    fn start(data: &Path, http: u16, revocations_first: bool, snapshots: &Path) -> Hub {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        std::fs::create_dir_all(snapshots).unwrap();
        let until = std::time::Instant::now() + Duration::from_secs(5);
        let sm = loop {
            match rt.block_on(SiteManager::start(Config {
                data_dir: data.to_owned(),
                listen: Listen {
                    public_urls: vec![format!("ws://127.0.0.1:{http}/idn/link")],
                    ..Listen::default()
                },
                endpoint: Some(SidecarOptions {
                    revocations_first,
                    voice: false,
                    voice_elsewhere: false,
                    messaging: None,
                    voice_https: None,
                }),
                snapshot_dirs: vec![snapshots.to_owned()],
                ..Config::default()
            })) {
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
        let router = sm.router(KEY.into());
        // Bound before it returns (bound in the task, a first call could come before it
        // and be refused); a restart's port may still be held a moment by the last one.
        let until = std::time::Instant::now() + Duration::from_secs(5);
        let l = loop {
            match rt.block_on(tokio::net::TcpListener::bind(("127.0.0.1", http))) {
                Ok(l) => break l,
                Err(e) if std::time::Instant::now() < until => {
                    let _ = e;
                    std::thread::sleep(Duration::from_millis(50))
                }
                Err(e) => panic!("the API's port {http}: {e}"),
            }
        };
        rt.spawn(async move {
            axum::serve(
                l,
                router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap();
        });
        Hub { rt, sm, http }
    }

    fn token(&self) -> String {
        let mut tags = BTreeMap::new();
        tags.insert("plant".to_owned(), "PD".to_owned());
        self.sm
            .mint_token(None, tags, Duration::from_secs(60))
            .unwrap()
            .0
    }

    /// An API call: (status, JSON body or null).
    fn call(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        let b = body.map(|b| b.to_string().into_bytes());
        let (st, out) = idn_web::httpc::request(
            method,
            &format!("http://127.0.0.1:{}{path}", self.http),
            &[
                ("Authorization".into(), format!("Bearer {KEY}")),
                ("Content-Type".into(), "application/json".into()),
            ],
            b.as_deref(),
            false,
            Duration::from_secs(10),
        )
        .unwrap();
        (st, serde_json::from_slice(&out).unwrap_or(Value::Null))
    }

    fn apply(&self, fps: &[&str]) -> Value {
        let (st, v) = self.call(
            "POST",
            "/api/revocations/apply",
            Some(json!({ "fingerprints": fps })),
        );
        assert_eq!(st, 200, "{v}");
        v
    }

    fn fingerprint_of(&self, name: &str) -> String {
        self.sm
            .machines()
            .unwrap()
            .into_iter()
            .find(|m| m.name == name)
            .map(|m| m.fingerprint)
            .unwrap_or_else(|| panic!("no machine {name}"))
    }

    fn stop(self) {
        self.rt.shutdown_timeout(Duration::from_secs(2));
    }
}

fn node(d: &Path, name: &str) -> LinkClient {
    node_at(d, name, "test")
}

/// A machine that says it runs `version`.
fn node_at(d: &Path, name: &str, version: &str) -> LinkClient {
    LinkClient::start(LinkConfig {
        state_dir: d.join(name),
        name: name.into(),
        version: version.into(),
        sites: None,
        settings: None,
        carrier: None,
    })
    .unwrap()
}

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// The application's end of the event stream.
struct Stream {
    rt: tokio::runtime::Runtime,
    ws: Ws,
}

impl Stream {
    fn connect(http: u16, query: &str) -> Stream {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let ws = rt.block_on(async {
            let mut req = format!("ws://127.0.0.1:{http}/api/stream?{query}")
                .into_client_request()
                .unwrap();
            req.headers_mut()
                .insert("authorization", format!("Bearer {KEY}").parse().unwrap());
            tokio_tungstenite::connect_async(req).await.unwrap().0
        });
        Stream { rt, ws }
    }

    /// The next message the stream sends (pings skipped).
    fn next(&mut self, secs: u64) -> Value {
        let ws = &mut self.ws;
        self.rt.block_on(async {
            loop {
                let m = tokio::time::timeout(Duration::from_secs(secs), ws.next())
                    .await
                    .expect("a stream message in time")
                    .expect("the stream open")
                    .unwrap();
                if m.is_text() {
                    return serde_json::from_str(m.to_text().unwrap()).unwrap();
                }
            }
        })
    }

    /// Reads until a message `f` takes.
    fn until(&mut self, secs: u64, f: impl Fn(&Value) -> bool) -> Value {
        let end = std::time::Instant::now() + Duration::from_secs(secs);
        loop {
            let left = end.saturating_duration_since(std::time::Instant::now());
            let v = self.next(left.as_secs().max(1));
            if f(&v) {
                return v;
            }
        }
    }

    fn items(&mut self, n: usize) -> Vec<Value> {
        (0..n)
            .map(|_| self.until(20, |v| v["msg"] == "item"))
            .collect()
    }

    fn send(&mut self, v: Value) {
        let ws = &mut self.ws;
        self.rt.block_on(async {
            ws.send(tokio_tungstenite::tungstenite::Message::Text(
                v.to_string().into(),
            ))
            .await
            .unwrap()
        });
    }
}

#[test]
fn the_stream_delivers_items_in_order_with_acks_and_after_a_reconnect() {
    let d = dir("sidecar-stream");
    let hub = Hub::start(&d.join("hub"), free_tcp(), false, &d.join("snaps"));
    // The web UI is off and the MQTT routes are gone; the API answers.
    assert_eq!(hub.call("GET", "/", None).0, 404);
    assert_eq!(hub.call("GET", "/mqtt", None).0, 404);
    assert_eq!(hub.call("GET", "/api/health", None).1["sidecar"], true);
    // A sidecar is never on a LAN: its site is named by its public address's host.
    assert_eq!(hub.sm.site_name(), "127.0.0.1");
    let n = node(&d, "batch-1");
    n.enrol(&hub.token()).unwrap();
    wait("online", 20, || n.status().connected);
    for i in 0..5 {
        let p = json!({ "type": "scada.silos", "version": 2, "n": i });
        n.send("scada.silos", p.to_string().into_bytes()).unwrap();
    }
    wait("stored", 20, || hub.sm.inbox(0, 100).unwrap().len() == 5);
    // A re-tag after arrival doesn't change the items' tags.
    let fp = hub.fingerprint_of("batch-1");
    let (st, _) = hub.call(
        "PUT",
        &format!("/api/machines/{fp}/tags"),
        Some(json!({ "plant": "HQ" })),
    );
    assert_eq!(st, 204);

    let mut s = Stream::connect(hub.http, "window=3");
    let hello = s.next(10);
    assert_eq!(hello["msg"], "hello", "{hello}");
    let stream_id = hello["stream"].as_str().unwrap().to_owned();
    let first = s.items(3);
    for (i, it) in first.iter().enumerate() {
        assert_eq!(it["payload"]["n"], i, "in order: {it}");
        assert_eq!(it["type"], "scada.silos");
        assert_eq!(it["version"], 2);
        assert_eq!(it["tags"]["plant"], "PD", "tags as they were at arrival");
        assert_eq!(it["fingerprint"], fp.as_str());
        assert!(it["time_ms"].as_i64().unwrap() > 0 && it["arrived_ms"].as_i64().unwrap() > 0);
    }
    // The window is full: nothing more until an acknowledgement.
    let seqs: Vec<u64> = first.iter().map(|i| i["seq"].as_u64().unwrap()).collect();
    s.send(json!({ "msg": "ack", "seqs": [seqs[0], seqs[1]] }));
    let acked = s.until(10, |v| v["msg"] == "acked");
    assert_eq!(acked["seqs"], json!([seqs[0], seqs[1]]));
    let more = s.items(2);
    assert_eq!(more[0]["payload"]["n"], 3);
    assert_eq!(more[1]["payload"]["n"], 4);
    // The journal: the join and the link.
    let events_seen: Vec<Value> = {
        let (_, v) = hub.call("GET", "/api/events?after=0", None);
        v["events"].as_array().cloned().unwrap_or_default()
    };
    assert!(
        events_seen.iter().any(|e| e["event"] == "joined"),
        "{events_seen:?}"
    );
    assert!(events_seen.iter().any(|e| e["event"] == "online"));
    let last_event = events_seen.last().unwrap()["n"].as_u64().unwrap();
    drop(s);

    // Back again: what wasn't acknowledged comes again, in order; the events it had
    // don't.
    let mut s = Stream::connect(
        hub.http,
        &format!("window=10&stream={stream_id}&events_after={last_event}"),
    );
    assert_eq!(s.next(10)["msg"], "hello");
    let again = s.items(3);
    let ns: Vec<i64> = again
        .iter()
        .map(|i| i["payload"]["n"].as_i64().unwrap())
        .collect();
    assert_eq!(ns, vec![2, 3, 4]);
    // One refused: a dead letter, out of the inbox, and an event.
    let refused = again[0]["seq"].as_u64().unwrap();
    s.send(
        json!({ "msg": "reject", "seq": refused, "code": "unsupported_version",
        "reason": "version 2 of scada.silos" }),
    );
    let r = s.until(10, |v| v["msg"] == "rejected");
    assert!(r["dead_letter"].as_u64().is_some(), "{r}");
    let ev = s.until(10, |v| v["msg"] == "event" && v["event"] == "dead_letter");
    assert_eq!(ev["code"], "unsupported_version");
    let (_, dead) = hub.call("GET", "/api/dead-letters", None);
    assert_eq!(dead.as_array().map(Vec::len), Some(1));
    // Sent again from the dead letter: back on the stream with its id and `retry`.
    let n_dead = r["dead_letter"].as_u64().unwrap();
    let (st, _) = hub.call("POST", &format!("/api/dead-letters/{n_dead}/retry"), None);
    assert_eq!(st, 204);
    let retried = s.until(10, |v| v["msg"] == "item" && v["retry"] == 1);
    assert_eq!(retried["id"], again[0]["id"]);
    assert_eq!(retried["payload"], again[0]["payload"]);
    // A second stream takes over; the first is told.
    let mut s2 = Stream::connect(hub.http, "window=10");
    assert_eq!(s2.next(10)["msg"], "hello");
    assert_eq!(s.until(10, |v| v["msg"] == "closing")["msg"], "closing");
    n.stop();
    hub.stop();
}

#[test]
fn links_wait_for_the_revocations_and_revoked_machines_stay_out() {
    let d = dir("sidecar-revocations");
    let hub = Hub::start(&d.join("hub"), free_tcp(), true, &d.join("snaps"));
    let n = node(&d, "batch-1");
    // Joining doesn't wait; linking does.
    n.enrol(&hub.token()).unwrap();
    std::thread::sleep(Duration::from_secs(3));
    assert!(
        !n.status().connected,
        "held until the revocations are applied"
    );
    assert_eq!(
        hub.call("GET", "/api/health", None).1["revocations_applied"],
        false
    );
    let unknown = "ab".repeat(32);
    let v = hub.apply(&[&unknown]);
    assert_eq!(
        (v["added"].as_u64(), v["already"].as_u64()),
        (Some(1), Some(0))
    );
    wait("online once applied", 40, || n.status().connected);
    // Idempotent and add-only.
    let v = hub.apply(&[&unknown]);
    assert_eq!(
        (v["added"].as_u64(), v["already"].as_u64()),
        (Some(0), Some(1))
    );
    let v = hub.apply(&[]);
    assert_eq!(v["added"].as_u64(), Some(0));
    // A long list goes in bulk (one commit, not two per fingerprint): quick, and a second
    // time all already there.
    let many: Vec<String> = (0..5000u32).map(|i| format!("{i:064x}")).collect();
    let refs: Vec<&str> = many.iter().map(String::as_str).collect();
    let began = std::time::Instant::now();
    assert_eq!(hub.apply(&refs)["added"].as_u64(), Some(5000));
    assert!(
        began.elapsed() < Duration::from_secs(10),
        "{:?}",
        began.elapsed()
    );
    assert_eq!(hub.apply(&refs)["already"].as_u64(), Some(5000));
    let (_, list) = hub.call("GET", "/api/revocations", None);
    assert!(
        list.as_array()
            .unwrap()
            .iter()
            .any(|r| r["fingerprint"] == unknown.as_str())
    );
    // Not a fingerprint: refused, nothing applied.
    let (st, _) = hub.call(
        "POST",
        "/api/revocations/apply",
        Some(json!({ "fingerprints": ["nope"] })),
    );
    assert_eq!(st, 400);
    // The machine's own fingerprint: cut off, and it stays out.
    let fp = hub.fingerprint_of("batch-1");
    assert_eq!(hub.apply(&[&fp])["added"].as_u64(), Some(1));
    wait("disconnected", 10, || !n.status().connected);
    std::thread::sleep(Duration::from_secs(3));
    assert!(!n.status().connected, "a revoked machine stays out");
    assert!(hub.sm.machines().unwrap()[0].revoked);
    n.stop();
    hub.stop();
}

#[test]
fn a_restored_snapshot_recovers_machines_enrolled_after_it() {
    let d = dir("sidecar-snapshot");
    let http = free_tcp();
    let snaps: PathBuf = d.join("snaps");
    let hub = Hub::start(&d.join("hub"), http, true, &snaps);
    hub.apply(&[]);
    let a = node(&d, "batch-a");
    a.enrol(&hub.token()).unwrap();
    wait("a online", 20, || a.status().connected);
    // A token still unused at the snapshot: voided by the restore (it may have been used
    // after it).
    let _unused = hub.token();
    let (_, before) = hub.call("GET", "/api/events?after=0", None);
    let (st, snap) = hub.call(
        "POST",
        "/api/snapshot",
        Some(json!({ "path": snaps.join("one").display().to_string() })),
    );
    assert_eq!(st, 200, "{snap}");
    assert!(snaps.join("one/snapshot.json").is_file());
    assert!(snaps.join("one/site.redb").is_file());
    assert!(snaps.join("one/authority").is_dir());
    // Not again at the same place, and nowhere outside the snapshot folder.
    let (st, _) = hub.call(
        "POST",
        "/api/snapshot",
        Some(json!({ "path": snaps.join("one").display().to_string() })),
    );
    assert_eq!(st, 409);
    let (st, _) = hub.call(
        "POST",
        "/api/snapshot",
        Some(json!({ "path": d.join("elsewhere").display().to_string() })),
    );
    assert_eq!(st, 403);
    // Directly inside the snapshot folder only, not in a folder below it.
    std::fs::create_dir_all(snaps.join("sub")).unwrap();
    let (st, _) = hub.call(
        "POST",
        "/api/snapshot",
        Some(json!({ "path": snaps.join("sub/two").display().to_string() })),
    );
    assert_eq!(st, 403);
    // A name starting with a dot (the partial folders' own): refused.
    let (st, _) = hub.call(
        "POST",
        "/api/snapshot",
        Some(json!({ "path": snaps.join(".hidden").display().to_string() })),
    );
    assert_eq!(st, 400);
    // No partial folder left behind.
    let left: Vec<_> = std::fs::read_dir(&snaps)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with('.'))
        .collect();
    assert!(left.is_empty(), "{left:?}");
    // After the snapshot: one is revoked that no list of the application's names, b joins
    // (with the revocation list that names it), a is revoked.
    let forgotten = "cd".repeat(32);
    hub.apply(&[&forgotten]);
    let b = node(&d, "batch-b");
    b.enrol(&hub.token()).unwrap();
    wait("b online", 20, || b.status().connected);
    let fp_a = hub.fingerprint_of("batch-a");
    let fp_b = hub.fingerprint_of("batch-b");
    let (st, _) = hub.call("POST", &format!("/api/machines/{fp_a}/revoke"), None);
    assert_eq!(st, 204);
    hub.stop();

    // The restore, into a fresh folder, then a start at the same address.
    let restored = d.join("restored");
    let files = idn_site_manager::link::server::sidecar::restore_snapshot(
        &snaps.join("one"),
        &restored,
        false,
    )
    .unwrap();
    assert!(files > 1);
    let hub = Hub::start(&restored, http, true, &snaps);
    let (_, events) = hub.call("GET", "/api/events?after=0", None);
    // Another stream id at every restore: neither the one before nor the snapshot's.
    assert_ne!(events["stream"], snap["stream"]);
    assert_ne!(events["stream"], before["stream"]);
    // The tokens unused at the snapshot are void.
    assert!(hub.sm.tokens().unwrap().iter().all(|t| t.used_by.is_some()));
    // A cursor beyond the journal (from after the restored moment): from the start, said.
    let (_, ahead) = hub.call("GET", "/api/events?after=1000000", None);
    assert_eq!(ahead["events_reset"], true, "{ahead}");
    let id = events["stream"].as_str().unwrap().to_owned();
    let mut s = Stream::connect(http, &format!("stream={id}&events_after=1000000"));
    let hello = s.next(10);
    assert_eq!(hello["events_reset"], true, "{hello}");
    assert_eq!(hello["events_after"], 0);
    drop(s);
    // b isn't known here; a is, unrevoked: the application applies what it knows.
    assert!(
        hub.sm
            .machines()
            .unwrap()
            .iter()
            .all(|m| m.name != "batch-b")
    );
    hub.apply(&[&fp_a]);
    wait("b back", 40, || b.status().connected);
    let m = hub.sm.machines().unwrap();
    let rb = m
        .iter()
        .find(|m| m.fingerprint == fp_b)
        .expect("b recovered");
    assert_eq!(rb.name, "batch-b");
    assert!(!rb.revoked);
    // What the snapshot lacked came back from the list b holds.
    assert!(
        hub.sm
            .revocations()
            .unwrap()
            .iter()
            .any(|r| r["fingerprint"] == forgotten.as_str() && r["source"] == "machine.list")
    );
    // a revoked again by the apply, as the Site Manager's own record says (a offline in
    // its backoff showed nothing either way).
    assert!(
        m.iter().any(|m| m.fingerprint == fp_a && m.revoked),
        "a's revocation applied again"
    );
    let audit = hub.sm.audit_log(0, 1000).unwrap();
    assert!(
        audit
            .iter()
            .any(|(_, a)| a["action"] == "machine.recovered")
    );
    let (_, events) = hub.call("GET", "/api/events?after=0", None);
    assert!(
        events["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["event"] == "recovered" && e["fingerprint"] == fp_b.as_str())
    );
    std::thread::sleep(Duration::from_secs(2));
    assert!(
        !a.status().connected,
        "revoked after the snapshot, applied again: out"
    );
    a.stop();
    b.stop();
    hub.stop();
}

#[test]
fn a_machine_too_old_or_too_new_stays_linked_and_says_so() {
    let d = dir("sidecar-compat");
    let hub = Hub::start(&d.join("hub"), free_tcp(), false, &d.join("snaps"));
    let old = node_at(&d, "old-1", "0.2.5");
    let new = node_at(&d, "new-1", "9.0.0");
    old.enrol(&hub.token()).unwrap();
    new.enrol(&hub.token()).unwrap();
    // Linked all the same: its update would come over this link.
    wait("old online", 20, || old.status().connected);
    wait("new online", 20, || new.status().connected);
    let (st, list) = hub.call("GET", "/api/machines", None);
    assert_eq!(st, 200);
    let compat = |name: &str| {
        list.as_array()
            .unwrap()
            .iter()
            .find(|m| m["name"] == name)
            .map(|m| m["compat"].clone())
            .unwrap_or_else(|| panic!("no machine {name}: {list}"))
    };
    let c = compat("old-1");
    assert_eq!(c["status"], "too_old", "{c}");
    assert_eq!(c["machine"], "0.2.5");
    assert_eq!(c["engine"], env!("CARGO_PKG_VERSION"));
    assert!(c["min"].is_string() && c["max"].is_string() && c["reason"].is_string());
    assert_eq!(compat("new-1")["status"], "too_new");
    // The journal says so, on its own event (once per change) and on the link's.
    let fp_old = hub.fingerprint_of("old-1");
    let mut events = Vec::new();
    wait("compat_changed events", 20, || {
        events = hub.call("GET", "/api/events?after=0", None).1["events"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        events
            .iter()
            .filter(|e| e["event"] == "compat_changed")
            .count()
            >= 2
            && events
                .iter()
                .any(|e| e["event"] == "online" && e["fingerprint"] == fp_old.as_str())
    });
    let v = events
        .iter()
        .find(|e| e["event"] == "compat_changed" && e["fingerprint"] == fp_old.as_str())
        .unwrap();
    assert_eq!(v["to"], "too_old", "{v}");
    assert_eq!(v["engine"], env!("CARGO_PKG_VERSION"));
    assert_eq!(v["version"], "0.2.5");
    assert_eq!(v["name"], "old-1");
    let on = events
        .iter()
        .find(|e| e["event"] == "online" && e["fingerprint"] == fp_old.as_str())
        .unwrap();
    assert_eq!(on["compat"]["status"], "too_old", "{on}");
    // The stream's hello gives the range.
    let mut s = Stream::connect(hub.http, "window=1");
    let hello = s.next(10);
    assert_eq!(
        hello["compat"]["engine"],
        env!("CARGO_PKG_VERSION"),
        "{hello}"
    );
    drop(s);
    old.stop();
    new.stop();
    hub.stop();
}

/// A machine's health and its SQL queries' state reach the machine list of an
/// application's endpoint (whose inbox goes to the application, not to a broker); the
/// machine's other values don't.
#[test]
fn the_machine_list_shows_a_machines_health_and_sql_queries() {
    let d = dir("sidecar-listed-values");
    let hub = Hub::start(&d.join("hub"), free_tcp(), false, &d.join("snaps"));
    let n = node(&d, "batch-1");
    n.enrol(&hub.token()).unwrap();
    wait("online", 20, || n.status().connected);
    let value = |name: &str, value: Value| idn_link::Value {
        name: name.into(),
        value,
        time_ms: 0,
        quality: "good".into(),
    };
    n.send_values(&[
        value("health/cpu/percent", json!(12.5)),
        value("sql/silos/state", json!("ok")),
        value("sql/silos/error", Value::Null),
        value(
            "sql/silos/run",
            json!({"last_run_ms": 7, "last_ok_ms": 7, "rows": 3}),
        ),
        value("silo/3/level", json!(72.5)),
    ])
    .unwrap();
    let mine = || {
        let (st, list) = hub.call("GET", "/api/machines", None);
        assert_eq!(st, 200);
        list.as_array().unwrap()[0].clone()
    };
    wait("listed", 20, || mine()["sql"]["silos"]["state"] == "ok");
    let m = mine();
    assert_eq!(m["sql"]["silos"]["rows"], 3, "{m}");
    assert_eq!(m["sql"]["silos"]["last_ok_ms"], 7, "{m}");
    assert_eq!(m["health"]["health/cpu/percent"]["value"], 12.5, "{m}");
    assert!(!m.to_string().contains("silo/3"), "{m}");
    // The application still gets every value in its inbox.
    assert_eq!(hub.sm.inbox(0, 100).unwrap().len(), 1);
    n.stop();
    hub.stop();
}

#[test]
fn a_stop_closes_the_links_and_takes_no_new_ones() {
    let d = dir("sidecar-stop");
    let hub = Hub::start(&d.join("hub"), free_tcp(), false, &d.join("snaps"));
    let n = node(&d, "batch-1");
    n.enrol(&hub.token()).unwrap();
    wait("online", 20, || n.status().connected);
    let began = std::time::Instant::now();
    hub.rt.block_on(hub.sm.shutdown());
    assert!(began.elapsed() < Duration::from_secs(5));
    wait("disconnected", 10, || !n.status().connected);
    std::thread::sleep(Duration::from_secs(3));
    assert!(!n.status().connected, "no new link while stopping");
    assert_eq!(hub.call("GET", "/api/health", None).1["stopping"], true);
    n.stop();
    hub.stop();
}
