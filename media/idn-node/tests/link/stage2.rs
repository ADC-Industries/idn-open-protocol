//! Stage 2 (idn-site-manager.md §SM.16) with a Site Manager, a Node and an MQTT 5 client as the application:
//! the local MQTT endpoint bridged both ways; module settings pushed from the Site Manager
//! (a Modbus device polled; a write refused where only a pushed file allowed it, done
//! where the machine's own file does, both reported); actions, HTTP polling, webhooks.

use crate::common;
use common::{dir, free_tcp, free_udp, wait};
use idn_common::sync::LockOk as _;

use bytes::Bytes;
use idn_node::link::client::{LinkClient, LinkConfig};
use idn_node::link::modbus::sim;
use idn_node::link::modules::{MqttConfig, Supervisor};
use idn_site_manager::link::server::{Config, Door, Listen, OffSite, SiteManager};
use rumqttc::v5::mqttbytes::QoS;
use rumqttc::v5::mqttbytes::v5::{Packet, Publish, PublishProperties};
use rumqttc::v5::{AsyncClient, Event, MqttOptions};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

struct Hub {
    rt: tokio::runtime::Runtime,
    sm: SiteManager,
    mqtt: u16,
}

fn hub(d: &Path) -> Hub {
    hub_with(d, true)
}

/// `commands`: whether the broker acts on what is published to a command topic
/// (`IDN_MQTT_COMMANDS`, idn-site-manager.md §SM.6). Off is the default everywhere else.
fn hub_with(d: &Path, commands: bool) -> Hub {
    hub_changed(d, commands, |_| {})
}

/// As [`hub_with`], with the settings changed by `f` before it starts.
fn hub_changed(d: &Path, commands: bool, f: impl FnOnce(&mut Config)) -> Hub {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let (udp, mqtt) = (free_udp(), free_tcp());
    let mut cfg = Config {
        data_dir: d.join("hub"),
        door: Door::Own(format!("127.0.0.1:{udp}").parse().unwrap()),
        listen: Listen {
            public_urls: vec![format!("idn://127.0.0.1:{udp}")],
            mqtt: Some(format!("127.0.0.1:{mqtt}").parse().unwrap()),
            mqtt_commands: commands,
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
    sm.broker().set_user("app", "password123").unwrap();
    Hub { rt, sm, mqtt }
}

/// An MQTT client (the application, or a local device with `login` None).
struct Client {
    rt: tokio::runtime::Runtime,
    c: AsyncClient,
    got: mpsc::UnboundedReceiver<Publish>,
    subacks: mpsc::UnboundedReceiver<()>,
    /// Publishes taken while waiting for another topic, in order (a machine's audit
    /// record comes before its command's answer, and must still be there after it).
    held: std::collections::VecDeque<Publish>,
}

impl Client {
    fn connect(port: u16, login: Option<(&str, &str)>) -> Client {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let mut o = MqttOptions::new(format!("c{}", free_tcp()), "127.0.0.1", port);
        if let Some((u, p)) = login {
            o.set_credentials(u, p);
        }
        let (c, mut el) = AsyncClient::new(o, 100);
        let (tx, got) = mpsc::unbounded_channel();
        let (stx, subacks) = mpsc::unbounded_channel();
        rt.spawn(async move {
            loop {
                match el.poll().await {
                    Ok(Event::Incoming(Packet::Publish(p))) => {
                        let _ = tx.send(p);
                    }
                    Ok(Event::Incoming(Packet::SubAck(_))) => {
                        let _ = stx.send(());
                    }
                    Ok(_) => {}
                    Err(_) => tokio::time::sleep(Duration::from_millis(200)).await,
                }
            }
        });
        Client {
            rt,
            c,
            got,
            subacks,
            held: Default::default(),
        }
    }

    /// Subscribes, and waits for the broker's answer (a login is checked off the broker's
    /// threads and takes a while in a debug build: a machine can be sending before it).
    fn sub(&mut self, f: &str) {
        let (c, f) = (self.c.clone(), f.to_owned());
        self.rt
            .block_on(async move { c.subscribe(f, QoS::AtLeastOnce).await })
            .unwrap();
        let acks = &mut self.subacks;
        let ok = self.rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(10), acks.recv())
                .await
                .ok()
                .flatten()
                .is_some()
        });
        assert!(ok, "no SUBACK");
    }

    fn publish(&self, topic: &str, payload: &[u8], retain: bool, props: PublishProperties) {
        let (c, t, p) = (self.c.clone(), topic.to_owned(), payload.to_vec());
        self.rt
            .block_on(async move {
                c.publish_with_properties(t, QoS::AtLeastOnce, retain, p, props)
                    .await
            })
            .unwrap();
    }

    fn next_on(&mut self, topic: &str, secs: u64) -> Publish {
        if let Some(i) = self.held.iter().position(|p| p.topic == topic.as_bytes()) {
            return self.held.remove(i).unwrap();
        }
        let end = Instant::now() + Duration::from_secs(secs);
        loop {
            let left = end.saturating_duration_since(Instant::now());
            let p = self
                .rt
                .block_on(async {
                    tokio::time::timeout(left, self.got.recv())
                        .await
                        .ok()
                        .flatten()
                })
                .unwrap_or_else(|| panic!("nothing on {topic}"));
            if p.topic == topic.as_bytes() {
                return p;
            }
            self.held.push_back(p);
        }
    }

    /// A command to the machine; its answer's (status, payload).
    fn command(
        &mut self,
        machine: &str,
        kind_path: &str,
        body: serde_json::Value,
    ) -> (String, String) {
        let rt = format!("app/answers/{}", free_tcp());
        self.sub(&rt);
        self.publish(
            &format!("idn/{machine}/cmd/{kind_path}"),
            &serde_json::to_vec(&body).unwrap(),
            false,
            PublishProperties {
                response_topic: Some(rt.clone()),
                correlation_data: Some(Bytes::from_static(b"1")),
                ..Default::default()
            },
        );
        let a = self.next_on(&rt, 20);
        let st = a
            .properties
            .unwrap()
            .user_properties
            .into_iter()
            .find(|(k, _)| k == "status")
            .map(|(_, v)| v)
            .unwrap_or_default();
        (st, String::from_utf8_lossy(&a.payload).into_owned())
    }
}

/// What a new subscriber gets on `topic` (a retained message).
fn retained(h: &Hub, topic: &str, secs: u64) -> Publish {
    let mut c = Client::connect(h.mqtt, Some(("app", "password123")));
    c.sub(topic);
    c.next_on(topic, secs)
}

fn node(d: &Path, h: &Hub, name: &str) -> LinkClient {
    let n = LinkClient::start(LinkConfig {
        state_dir: d.join("node"),
        name: name.into(),
        version: "test".into(),
        sites: None,
        settings: None,
        carrier: None,
    })
    .unwrap();
    let mut tags = std::collections::BTreeMap::new();
    tags.insert("plant".into(), "PD".into());
    n.enrol(
        &h.sm
            .mint_token(None, tags, Duration::from_secs(60))
            .unwrap()
            .0,
    )
    .unwrap();
    wait("online", 20, || n.status().connected);
    n
}

#[test]
fn local_mqtt_is_bridged_both_ways() {
    let d = dir("bridge");
    let h = hub(&d);
    let mut app = Client::connect(h.mqtt, Some(("app", "password123")));
    app.sub("idn/+/local/#");
    let n = node(&d, &h, "Batch");
    let port = free_tcp();
    idn_node::link::bridge::start(
        &n,
        &d.join("node"),
        &MqttConfig {
            loopback: Some(format!("127.0.0.1:{port}")),
            ..Default::default()
        },
    )
    .unwrap();
    // A device on the machine, no login on loopback.
    let mut dev = Client::connect(port, None);
    dev.sub("setpoint/#");
    dev.publish("plc/temp", b"21.5", true, PublishProperties::default());
    let up = app.next_on("idn/batch/local/plc/temp", 15);
    assert_eq!(&up.payload[..], b"21.5");
    // Retained at the Site Manager, as the device published it.
    let r = retained(&h, "idn/batch/local/plc/temp", 10);
    assert!(r.retain && &r.payload[..] == b"21.5");
    app.publish(
        "idn/batch/to/setpoint/silo3",
        b"80",
        false,
        PublishProperties::default(),
    );
    let down = dev.next_on("setpoint/silo3", 15);
    assert_eq!(&down.payload[..], b"80");
    n.stop();
    h.rt.shutdown_timeout(Duration::from_secs(2));
}

/// With MQTT commands off (the default, idn-site-manager.md §SM.6), publishing to `idn/<machine>/to/<topic>`
/// does nothing — the message is carried, nobody acts on it. `POST /api/machines/{fp}/to`
/// is the way: it reaches the machine's own broker just the same.
#[test]
fn the_api_publishes_to_a_machines_own_broker() {
    const KEY: &str = "test-api-key";
    let d = dir("to-api");
    let h = hub_with(&d, false);
    let http = free_tcp();
    let router = h.sm.router(KEY.into());
    let l =
        h.rt.block_on(tokio::net::TcpListener::bind(("127.0.0.1", http)))
            .unwrap();
    h.rt.spawn(async move {
        axum::serve(
            l,
            router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap();
    });
    let n = node(&d, &h, "Batch");
    let port = free_tcp();
    idn_node::link::bridge::start(
        &n,
        &d.join("node"),
        &MqttConfig {
            loopback: Some(format!("127.0.0.1:{port}")),
            ..Default::default()
        },
    )
    .unwrap();
    let mut dev = Client::connect(port, None);
    dev.sub("setpoint/#");
    let mut app = Client::connect(h.mqtt, Some(("app", "password123")));
    app.sub("idn/+/to/#");
    // Over MQTT: carried to whoever subscribed, and nothing sent down. A payload of its
    // own, so a late delivery can't be mistaken for the API's below.
    app.publish(
        "idn/batch/to/setpoint/silo3",
        b"42",
        false,
        PublishProperties::default(),
    );
    assert_eq!(
        &app.next_on("idn/batch/to/setpoint/silo3", 10).payload[..],
        b"42",
        "the publish didn't even land"
    );
    std::thread::sleep(Duration::from_secs(2));
    assert!(
        dev.got.try_recv().is_err(),
        "an MQTT publish reached the machine with commands off"
    );
    // Over the API: it does.
    let fp =
        h.sm.machines()
            .unwrap()
            .into_iter()
            .find(|m| m.name == "Batch")
            .unwrap()
            .fingerprint;
    let body = serde_json::json!({"topic": "setpoint/silo3", "payload": "80"})
        .to_string()
        .into_bytes();
    let (st, out) = idn_web::httpc::request(
        "POST",
        &format!("http://127.0.0.1:{http}/api/machines/{fp}/to"),
        &[
            ("Authorization".into(), format!("Bearer {KEY}")),
            ("Content-Type".into(), "application/json".into()),
        ],
        Some(&body),
        false,
        Duration::from_secs(10),
    )
    .unwrap();
    assert_eq!(st, 200, "{}", String::from_utf8_lossy(&out));
    let down = dev.next_on("setpoint/silo3", 15);
    assert_eq!(
        &down.payload[..],
        b"80",
        "the API's message, not the MQTT one"
    );
    n.stop();
    h.rt.shutdown_timeout(Duration::from_secs(2));
}

#[test]
fn pushed_modbus_settings_poll_but_only_the_machines_own_files_allow_writes() {
    let d = dir("modbus");
    let h = hub(&d);
    let mut app = Client::connect(h.mqtt, Some(("app", "password123")));
    app.sub("idn/+/v/#");
    app.sub("idn/+/m/audit.modbus");
    let s = Arc::new(sim::Sim::default());
    s.regs.lock_ok().insert(100, 725);
    let addr = sim::start(s.clone());
    let n = node(&d, &h, "Batch");
    let sup = Supervisor::start(n.clone(), d.join("node"));
    let _cmds = idn_node::link::modules::dispatch(&n, sup.clone());
    let fp = h.sm.machines().unwrap()[0].fingerprint.clone();
    // Pushed for this machine (by its tag): a device, a point it tries to make writable.
    let warnings = h
        .rt
        .block_on(h.sm.put_module(
            "tag:plant=PD",
            "plc",
            &format!(
                "[[modbus]]\nenabled = true\nname = \"plc\"\naddress = \"{addr}\"\nevery_ms = 200\n[[modbus.points]]\nname = \"level\"\naddress = 100\nscale = 0.1\nwritable = true\n"
            ),
        ))
        .unwrap();
    assert!(
        warnings.iter().any(|w| w.contains("writable is ignored")),
        "{warnings:?}"
    );
    // Actions can't be pushed at all.
    let e =
        h.rt.block_on(h.sm.put_module(
            &format!("machine:{fp}"),
            "x",
            "[[action]]\nname = \"a\"\nrun = [\"true\"]\n",
        ))
        .unwrap_err();
    assert!(e.to_string().contains("actions can only"), "{e}");
    let v = app.next_on("idn/batch/v/plc/level", 20);
    let v: serde_json::Value = serde_json::from_slice(&v.payload).unwrap();
    assert_eq!(v["value"], 72.5);
    s.regs.lock_ok().insert(100, 730);
    let v = app.next_on("idn/batch/v/plc/level", 20);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&v.payload).unwrap()["value"],
        73.0
    );
    // A write the pushed file "allowed": refused, reported.
    let (st, why) = app.command(
        "batch",
        "modbus/write",
        serde_json::json!({"device": "plc", "point": "level", "value": 80}),
    );
    assert_ne!(st, "0", "{why}");
    assert!(why.contains("isn't writable"), "{why}");
    let audit = app.next_on("idn/batch/m/audit.modbus", 10);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&audit.payload).unwrap()["ok"],
        false
    );
    assert_eq!(s.regs.lock_ok()[&100], 730);
    // The machine's own file: written.
    std::fs::create_dir_all(d.join("node/modules")).unwrap();
    std::fs::write(
        d.join("node/modules/local.toml"),
        format!(
            "[[modbus]]\nenabled = true\nname = \"line\"\naddress = \"{addr}\"\n[[modbus.points]]\nname = \"setpoint\"\naddress = 101\nwritable = true\nmin = 0\nmax = 500\n"
        ),
    )
    .unwrap();
    sup.reload();
    let (st, why) = app.command(
        "batch",
        "modbus/write",
        serde_json::json!({"device": "line", "point": "setpoint", "value": 50}),
    );
    assert_eq!(st, "0", "{why}");
    assert_eq!(s.regs.lock_ok()[&101], 50);
    let (st, _) = app.command(
        "batch",
        "modbus/write",
        serde_json::json!({"device": "line", "point": "setpoint", "value": 900}),
    );
    assert_ne!(st, "0", "over max");
    n.stop();
    h.rt.shutdown_timeout(Duration::from_secs(2));
}

#[cfg(unix)]
#[test]
fn actions_polls_and_webhooks() {
    let d = dir("actions");
    let h = hub(&d);
    let mut app = Client::connect(h.mqtt, Some(("app", "password123")));
    app.sub("idn/+/v/#");
    app.sub("idn/+/m/#");
    // A web service to poll.
    let web = free_tcp();
    idn_node::link::client::runtime().spawn(async move {
        let r = axum::Router::new().route(
            "/now",
            axum::routing::get(|| async {
                axum::Json(serde_json::json!({"current": {"temp": 12.5}}))
            }),
        );
        let l = tokio::net::TcpListener::bind(("127.0.0.1", web))
            .await
            .unwrap();
        axum::serve(
            l,
            r.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap();
    });
    std::fs::create_dir_all(d.join("node/modules")).unwrap();
    std::fs::write(
        d.join("node/modules/local.toml"),
        format!(
            r#"
            [[action]]
            name = "greet"
            run = ["sh", "-c", "printf 'hello %s' \"$IDN_PARAM_WHO\""]
            params = {{ who = "[a-z]{{1,10}}" }}

            [[http]]
            enabled = true
            name = "weather"
            url = "http://127.0.0.1:{web}/now"
            every_s = 1
            values = [ {{ name = "outside/temp_c", pointer = "/current/temp" }} ]

            [[webhook]]
            enabled = true
            name = "scale"
            type = "scale.weight"
            token = "scale-secret"

            [[webhook]]
            enabled = true
            name = "blank"
            type = "scale.weight"
            token = ""
            "#
        ),
    )
    .unwrap();
    let n = node(&d, &h, "Batch");
    let sup = Supervisor::start(n.clone(), d.join("node"));
    let cmds = idn_node::link::modules::dispatch(&n, sup.clone());
    let (st, out) = app.command(
        "batch",
        "action/run",
        serde_json::json!({"name": "greet", "params": {"who": "plant"}}),
    );
    assert_eq!(st, "0", "{out}");
    assert!(out.contains("hello plant"), "{out}");
    let (st, out) = app.command(
        "batch",
        "action/run",
        serde_json::json!({"name": "greet", "params": {"who": "x; reboot"}}),
    );
    assert_ne!(st, "0");
    assert!(out.contains("isn't allowed"), "{out}");
    let v = retained(&h, "idn/batch/v/outside/temp_c", 15);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&v.payload).unwrap()["value"],
        12.5
    );
    // The webhook through the local API.
    let port = free_tcp();
    let router = idn_node::link::local_api::router_with(n.clone(), "api".into(), cmds, Some(sup));
    idn_node::link::client::runtime().spawn(async move {
        let l = tokio::net::TcpListener::bind(("127.0.0.1", port))
            .await
            .unwrap();
        idn_node::link::local_api::serve(l, router, std::future::pending())
            .await
            .unwrap();
    });
    std::thread::sleep(Duration::from_millis(200));
    let post_to = |hook: &str, token: &str| {
        let (st, _) = idn_web::httpc::request(
            "POST",
            &format!("http://127.0.0.1:{port}/webhooks/{hook}?token={token}"),
            &[("Content-Type".into(), "application/json".into())],
            Some(br#"{"kg": 9100}"#),
            false,
            Duration::from_secs(5),
        )
        .unwrap();
        st
    };
    let post = |token: &str| post_to("scale", token);
    // A webhook whose token is empty takes no empty `?token=`.
    assert_ne!(post_to("blank", ""), 200);
    assert_eq!(post("wrong"), 401);
    assert_eq!(post("scale-secret"), 200);
    let m = app.next_on("idn/batch/m/scale.weight", 15);
    assert_eq!(&m.payload[..], br#"{"kg": 9100}"#);
    n.stop();
    h.rt.shutdown_timeout(Duration::from_secs(2));
}

/// The hold for messages no application has taken (idn-site-manager.md §SM.6.3): 7 days unless set, kept on
/// the volume across a restart, 0 = until taken, out of range refused.
#[test]
fn the_hold_is_a_site_setting() {
    let d = dir("hold");
    {
        let h = hub(&d);
        assert_eq!(h.sm.hold_days(), 7);
        h.sm.set_hold_days(0).unwrap();
        assert!(h.sm.set_hold_days(4000).is_err());
        assert_eq!(h.sm.hold_days(), 0);
    }
    let h = hub(&d);
    assert_eq!(h.sm.hold_days(), 0, "kept across a restart");
    h.sm.set_hold_days(30).unwrap();
    assert_eq!(h.sm.hold_days(), 30);
    drop(h);
}

/// A stand-in for the LAN way of the one update manager: its machines (fingerprint, name;
/// all carried by example-player), what it was sent, or one refusal for all.
struct FakeLan {
    machines: std::sync::Mutex<Vec<(String, String)>>,
    sent: std::sync::Mutex<Vec<String>>,
    refuse: Option<String>,
}

impl FakeLan {
    fn new(machines: &[(&str, &str)], refuse: Option<&str>) -> FakeLan {
        FakeLan {
            machines: std::sync::Mutex::new(
                machines
                    .iter()
                    .map(|(fp, n)| (fp.to_string(), n.to_string()))
                    .collect(),
            ),
            sent: Default::default(),
            refuse: refuse.map(str::to_owned),
        }
    }
}

impl idn_site_manager::updates::UpdateWay for FakeLan {
    fn name(&self) -> &'static str {
        "lan"
    }
    fn machines(&self) -> Vec<(String, idn_site_manager::updates::UpdateFacts)> {
        self.machines
            .lock_ok()
            .iter()
            .map(|(fp, n)| {
                let facts = idn_site_manager::updates::UpdateFacts {
                    name: n.clone(),
                    carrier: "example-player".into(),
                    ..Default::default()
                };
                (fp.clone(), facts)
            })
            .collect()
    }
    fn connected(&self, fp: &str) -> bool {
        self.machines.lock_ok().iter().any(|(f, _)| f == fp)
    }
    fn send(
        &self,
        fp: &str,
        _: &idn_open_protocol::release::Release,
        _: &str,
        _: &str,
        _: &str,
    ) -> idn_site_manager::updates::Tried<()> {
        if let Some(why) = &self.refuse {
            return idn_site_manager::updates::Tried::Refused(why.clone());
        }
        self.sent.lock_ok().push(fp.to_owned());
        idn_site_manager::updates::Tried::Taken(())
    }
    fn rollback(&self, _: &str, _: &str) -> std::io::Result<()> {
        Ok(())
    }
}

/// An update end to end up to installing (idn-site-manager.md §SM.9): a release of the
/// application carrying the machine (registered with its key: no test key trusted), kept
/// by the Site Manager once it trusts that key, offered to the machine for its next start;
/// the Node fetches its package over the link in pieces, checks it, and stages it, and
/// says so (`node/update`). Another application's release isn't offered to it; a pinned
/// machine isn't offered one for every machine.
#[test]
fn an_update_reaches_the_machine_and_is_staged() {
    use idn_open_protocol::release;
    let d = dir("update");
    let h = hub(&d);
    // A package bigger than one piece (1 MiB).
    let pkg = d.join("example-player-linux.deb");
    let body: Vec<u8> = (0..2_500_000u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(&pkg, &body).unwrap();
    let key = d.join("carrier.key");
    let public = release::keygen(&key, None).unwrap();
    // The machine's carrier registered before it links (its hello says it).
    idn_node::update::set_carrier(
        &d.join("node"),
        Some(&idn_node::update::Carrier {
            product: "example-player".into(),
            key: idn_common::hex::hex(&public),
            run: "/opt/example/install {package}".into(),
            version: "1.0".into(),
        }),
    )
    .unwrap();
    let n = node(&d, &h, "Update test");
    let sup = Supervisor::start(n.clone(), d.join("node"));
    let _cmds = idn_node::link::modules::dispatch(&n, sup.clone());
    let make = |product: &str, version: &str, out: &Path| {
        release::make(
            &key,
            None,
            product,
            version,
            "a test",
            &[(release::platform(), pkg.clone())],
            out,
        )
        .unwrap()
    };
    let (good, other, beta) = (
        d.join("good.idnrelease"),
        d.join("other.idnrelease"),
        d.join("beta.idnrelease"),
    );
    make("example-player", "2.0.0-Test9", &good);
    make("other-app", "3.0.0-TestM", &other);
    make("example-player@beta", "2.1.0-Beta1", &beta);
    // The carrier's key not trusted by the Site Manager yet: refused.
    let up = d.join("upload.part");
    std::fs::copy(&good, &up).unwrap();
    // (Releases, keys, offers and pins: the site's one update manager, E7.)
    let u = h.sm.updates().clone();
    assert!(u.add_release(&up, "test").is_err());
    let hex = idn_common::hex::hex(&public);
    assert!(
        u.set_release_keys(&[("example-player".into(), "abcd".into())], "test")
            .is_err()
    );
    assert!(
        u.set_release_keys(&[("Bad Name".into(), hex.clone())], "test")
            .is_err()
    );
    u.set_release_keys(&[("example-player".into(), hex.clone())], "test")
        .unwrap();
    assert_eq!(
        u.release_keys().unwrap(),
        [("example-player".to_owned(), hex.clone())]
    );
    std::fs::copy(&good, &up).unwrap();
    u.add_release(&up, "test").unwrap();
    std::fs::copy(&beta, &up).unwrap();
    u.add_release(&up, "test").unwrap();
    // The key is example-player's only: another product's release signed with it refused.
    std::fs::copy(&other, &up).unwrap();
    let e = u.add_release(&up, "test").unwrap_err();
    assert!(e.to_string().contains("another product's key"), "{e}");
    u.set_release_keys(
        &[
            ("example-player".into(), hex.clone()),
            ("other-app".into(), hex.clone()),
        ],
        "test",
    )
    .unwrap();
    std::fs::copy(&other, &up).unwrap();
    u.add_release(&up, "test").unwrap();
    assert_eq!(u.releases().len(), 3);
    let fp = h.sm.machines().unwrap()[0].fingerprint.clone();
    wait("the carrier on the machine's record", 10, || {
        h.sm.machines().unwrap()[0].carrier == "example-player"
    });
    let _g = h.rt.enter();
    let whom = |to: &str| idn_site_manager::updates::To::from_json(&to.into()).unwrap();
    let offer = |product: &str, version: &str, to: &str| {
        u.send(product, version, &whom(to), "restart", false, "test")
            .map(|(offered, _)| offered)
    };
    // Another application's release: not for this machine (named, refused with why).
    let o = offer("other-app", "3.0.0-TestM", "all").unwrap();
    assert!(o.machines.is_empty() && o.refused.len() == 1, "{o:?}");
    let e = offer("other-app", "3.0.0-TestM", &format!("machine:{fp}")).unwrap_err();
    assert!(e.to_string().contains("carried by example-player"), "{e}");
    // A beta release: not to a machine on the stable track (its update.track unset).
    assert!(
        offer("example-player", "2.1.0-Beta1", "all")
            .unwrap()
            .machines
            .is_empty()
    );
    let e = offer("example-player", "2.1.0-Beta1", &format!("machine:{fp}")).unwrap_err();
    assert!(e.to_string().contains("stable track"), "{e}");
    // Pinned: not offered to every machine; named, it is.
    u.set_pin(&fp, true, "test").unwrap();
    assert!(
        offer("example-player", "2.0.0-Test9", "all")
            .unwrap()
            .machines
            .is_empty()
    );
    let to = offer("example-player", "2.0.0-Test9", &format!("machine:{fp}")).unwrap();
    assert_eq!(to.machines, ["Update test"]);
    // One rollout either way: machines reporting on the LAN are sent it there
    // (here a stand-in for the LAN way), the rest held for the link.
    let lan = Arc::new(FakeLan::new(&[("ffff", "LAN-ffff")], None));
    u.set_lan(lan.clone());
    // A machine only on the LAN, named: there.
    let to = offer("example-player", "2.0.0-Test9", "machine:ffff").unwrap();
    assert_eq!(to.machines, ["LAN-ffff"]);
    // Neither way: nothing.
    assert_eq!(
        offer("example-player", "2.0.0-Test9", "machine:eeee").unwrap(),
        idn_site_manager::updates::Offered::default()
    );
    // `all` (the linked machine pinned): the LAN's only.
    let to = offer("example-player", "2.0.0-Test9", "all").unwrap();
    assert_eq!(to.machines, ["LAN-ffff"]);
    assert_eq!(*lan.sent.lock_ok(), ["ffff", "ffff"]);
    // The linked machine reporting on the LAN too (a link record it doesn't
    // use): named, sent there, under its name on the LAN; nothing held for the
    // link.
    lan.machines
        .lock_ok()
        .push((fp.clone(), format!("LAN-{fp}")));
    let to = offer("example-player", "2.0.0-Test9", &format!("machine:{fp}")).unwrap();
    assert_eq!(to.machines, [format!("LAN-{fp}")]);
    assert_eq!(lan.sent.lock_ok().last(), Some(&fp));
    // A machine of the scope refused on the LAN: in the answer's `refused`.
    let busy = "the carrier is installing one: wait until it is done";
    u.set_lan(Arc::new(FakeLan::new(&[("abcd", "PC-9")], Some(busy))));
    let o = offer("example-player", "2.0.0-Test9", "all").unwrap();
    assert!(o.machines.is_empty(), "{o:?}");
    assert_eq!(o.refused, [("PC-9".to_owned(), busy.to_owned())]);
    // Offered from a thread with no runtime (the panel's rollout): held for the
    // link as from the API.
    let (u2, to) = (u.clone(), whom(&format!("machine:{fp}")));
    let (to, _) = std::thread::spawn(move || {
        u2.send(
            "example-player",
            "2.0.0-Test9",
            &to,
            "restart",
            false,
            "test",
        )
    })
    .join()
    .expect("no panic")
    .unwrap();
    assert_eq!(to.machines, ["Update test"]);
    // The machine fetches it, checks it, and keeps it for its next start.
    let staged = d.join("node").join("updates").join("staged.json");
    wait("staged", 60, || staged.exists());
    let s: serde_json::Value = serde_json::from_slice(&std::fs::read(&staged).unwrap()).unwrap();
    assert_eq!(s["version"], "2.0.0-Test9");
    let got = std::fs::read(s["package"].as_str().unwrap()).unwrap();
    assert_eq!(got, body, "the package as it was signed");
    let topic = h.sm.machines().unwrap()[0].topic.clone();
    let mut said = String::new();
    wait("node/update staged", 20, || {
        let p = retained(&h, &format!("idn/{topic}/v/node/update"), 5);
        said = String::from_utf8_lossy(&p.payload).into_owned();
        said.contains("\"staged\"")
    });
    assert!(said.contains("2.0.0-Test9"), "{said}");
    // The offer is answered (in the audit) and no longer held.
    wait("released", 10, || h.sm.held_commands().is_empty());
    // Pieces only of the release offered to this machine: not another version kept, not
    // another product's.
    let piece = |product: &str, version: &str| {
        let ask = serde_json::json!({
            "product": product, "version": version, "platform": release::platform(),
            "offset": 0, "len": 16,
        });
        n.request(
            "idn.update.piece",
            serde_json::to_vec(&ask).unwrap(),
            Duration::from_secs(10),
        )
        .unwrap()
    };
    let (ok, b) = piece("example-player", "2.1.0-Beta1");
    assert!(
        !ok && String::from_utf8_lossy(&b).contains("isn't offered"),
        "{b:?}"
    );
    let (ok, b) = piece("other-app", "3.0.0-TestM");
    assert!(
        !ok && String::from_utf8_lossy(&b).contains("carried by"),
        "{b:?}"
    );
    let (ok, b) = piece("example-player", "2.0.0-Test9");
    assert!(ok && b == body[..16], "the offered release's piece");
    // "Send me the logs": the Node's logs come back, the carrier's install log among them
    // once it has one.
    let (st, body) =
        h.rt.block_on(h.sm.command(&fp, "idn.logs", b"{}".to_vec(), Duration::from_secs(20)))
            .unwrap();
    assert_eq!(st, 0);
    let logs: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(logs["files"].is_object(), "{logs}");
    n.stop();
}

/// What the Site Manager kept for a machine while its Node was stopped goes down at once
/// as the link connects, before the Node's local MQTT endpoint has started: with the
/// endpoint on in the machine's settings it waits for it (idn-node.md §N.47.5) and
/// reaches the device; it was answered "nothing takes it" and dropped.
#[test]
fn a_message_sent_down_before_the_local_endpoint_starts_waits_for_it() {
    let d = dir("down-early");
    let h = hub_with(&d, false);
    std::fs::create_dir_all(d.join("node")).unwrap();
    std::fs::write(d.join("node").join("node.toml"), "[mqtt]\nenabled = true\n").unwrap();
    let n = node(&d, &h, "Batch");
    let fp =
        h.sm.machines()
            .unwrap()
            .into_iter()
            .find(|m| m.name == "Batch")
            .unwrap()
            .fingerprint;
    // Retained: the device subscribing once the endpoint is up still gets it.
    let msg = idn_node::link::mqtt::Msg::new("setpoint/silo3", b"80".to_vec(), 1, true);
    let it = idn_link::wire::Item::new(
        idn_link::wire::OP_MESSAGE,
        "idn.mqtt",
        idn_node::link::mqtt::bridge_encode(&msg),
    );
    h.sm.send_down(&fp, &it).unwrap();
    // Sent, and held by the Node: no endpoint yet, nothing dropped.
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(
        h.sm.waiting_down(&fp),
        1,
        "dropped before the local endpoint started"
    );
    let port = free_tcp();
    idn_node::link::bridge::start(
        &n,
        &d.join("node"),
        &MqttConfig {
            enabled: true,
            loopback: Some(format!("127.0.0.1:{port}")),
            ..Default::default()
        },
    )
    .unwrap();
    wait("taken by the endpoint", 15, || h.sm.waiting_down(&fp) == 0);
    let mut dev = Client::connect(port, None);
    dev.sub("setpoint/#");
    let got = dev.next_on("setpoint/silo3", 15);
    assert_eq!(&got.payload[..], b"80");
    n.stop();
    h.rt.shutdown_timeout(Duration::from_secs(2));
}

/// A message sent down while nothing on the machine takes it (its local MQTT endpoint
/// off when the link came up: answered "nothing takes it") is kept by the Site Manager,
/// not dropped, and goes again after the retry interval: the endpoint turned on and
/// started after the link was up gets it.
#[test]
fn a_message_nothing_took_goes_again_once_the_endpoint_starts_after_the_link() {
    let d = dir("down-later");
    let h = hub_changed(&d, false, |c| {
        c.inbox.downlink_retry = Duration::from_secs(1)
    });
    // No node.toml: the endpoint is off as the Node starts, nothing is waited for.
    let n = node(&d, &h, "Batch");
    let fp =
        h.sm.machines()
            .unwrap()
            .into_iter()
            .find(|m| m.name == "Batch")
            .unwrap()
            .fingerprint;
    let msg = idn_node::link::mqtt::Msg::new("setpoint/silo4", b"55".to_vec(), 1, true);
    let it = idn_link::wire::Item::new(
        idn_link::wire::OP_MESSAGE,
        "idn.mqtt",
        idn_node::link::mqtt::bridge_encode(&msg),
    );
    h.sm.send_down(&fp, &it).unwrap();
    // Answered "nothing takes it" (several times over, a second apart): still kept.
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(
        h.sm.waiting_down(&fp),
        1,
        "dropped while nothing on the machine took it"
    );
    // The endpoint turned on now (the settings changed after the link was up).
    std::fs::create_dir_all(d.join("node")).unwrap();
    std::fs::write(d.join("node").join("node.toml"), "[mqtt]\nenabled = true\n").unwrap();
    let port = free_tcp();
    idn_node::link::bridge::start(
        &n,
        &d.join("node"),
        &MqttConfig {
            enabled: true,
            loopback: Some(format!("127.0.0.1:{port}")),
            ..Default::default()
        },
    )
    .unwrap();
    wait("taken by the endpoint", 15, || h.sm.waiting_down(&fp) == 0);
    let mut dev = Client::connect(port, None);
    dev.sub("setpoint/#");
    let got = dev.next_on("setpoint/silo4", 15);
    assert_eq!(&got.payload[..], b"55");
    n.stop();
    h.rt.shutdown_timeout(Duration::from_secs(2));
}
