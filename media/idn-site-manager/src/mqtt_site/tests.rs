use super::*;

/// The broker's default address is MQTT's port in the port list (idn-ports.md P.5).
#[test]
fn the_default_listen_is_the_mqtt_port() {
    let at: SocketAddr = DEFAULT_LISTEN.parse().unwrap();
    assert_eq!(at.port(), idn_common::ports::MQTT);
}

/// The list as the Site Manager publishes it: each machine's name and its topic.
fn levels(m: &SiteMqtt, machines: Value) -> Vec<(String, String)> {
    m.publish_machines(&json!({ "machines": machines }));
    let said = m.said.lock_ok();
    let list: Value = serde_json::from_str(said.get("").unwrap()).unwrap();
    list.as_array()
        .unwrap()
        .iter()
        .map(|x| {
            (
                x["name"].as_str().unwrap().to_owned(),
                x["topic"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

/// Two machines whose names give one topic level get one each, and the same one
/// however the site lists them (so neither moves across a restart). A name with
/// nothing a level can keep still gets one, of its own.
#[test]
fn two_machines_are_never_under_one_topic() {
    let dir = idn_common::testing::TempDir::new("idn-site-mqtt-levels");
    let m = SiteMqtt::new(&dir, None).unwrap();
    // (Nothing is published while the broker is off.)
    m.set(true, "127.0.0.1:0").unwrap();
    let booth = |name: &str, fp: &str| {
        json!({"name": name, "fingerprint": fp, "kind": "node", "online": true,
                "revoked": false})
    };
    let a = booth("Booth/2", "aa11bb22cc33");
    let b = booth("Booth 2", "ff99ee88dd77");
    let one = levels(&m, json!([a, b]));
    assert_eq!(
        one,
        vec![
            ("Booth/2".to_owned(), "booth-2".to_owned()),
            ("Booth 2".to_owned(), "booth-2-ff99ee".to_owned()),
        ]
    );
    // The site listing them the other way round: the same topics.
    assert_eq!(levels(&m, json!([b, a])), one);
    // Nothing of either name kept: still apart, and never an empty level.
    let two = levels(
        &m,
        json!([booth("  ", "aa11bb22cc33"), booth("#", "ff99ee88dd77")]),
    );
    assert_eq!(
        two.iter().map(|(_, t)| t.as_str()).collect::<Vec<_>>(),
        ["machine-aa11bb22", "machine-ff99ee88"]
    );
}

/// With the TCP broker off but the link component beside it, the machines are still
/// published (the link's clients and journal take them), and their events reach the
/// site's journal.
#[test]
fn machines_published_with_the_link_and_no_tcp_broker() {
    let dir = idn_common::testing::TempDir::new("idn-site-mqtt-link-only");
    let m = SiteMqtt::new(&dir, None).unwrap();
    assert!(!m.running() && !m.publishes());
    use std::sync::Arc;
    let store = idn_store::Store::open_redb(&dir.join("site.redb")).unwrap();
    let journal = crate::journal::Journal::open(&store, None).unwrap();
    m.set_journal(journal.clone());
    m.set_link(Arc::new(|_fp: &str| -> Option<String> { None }));
    assert!(m.publishes());
    let machine = |online: bool| {
        json!({"machines": [{"name": "Lobby", "fingerprint": "ab12", "kind": "node",
                "online": online, "revoked": false}]})
    };
    m.publish_machines(&machine(true));
    assert!(m.said.lock_ok().contains_key(""), "the list published");
    m.publish_machines(&machine(false));
    let events = journal.after(0, 100).unwrap();
    assert!(events.iter().any(|e| e["event"] == "offline"), "{events:?}");
}

/// The machines' reports retained on `m`'s broker now, by topic.
fn reports(m: &SiteMqtt) -> Vec<String> {
    let mut t: Vec<String> = m
        .broker()
        .retained_matching("idn/+/report")
        .into_iter()
        .filter(|x| !x.payload.is_empty())
        .map(|x| x.topic)
        .collect();
    t.sort();
    t
}

/// A machine removed while the Site Manager was down: its retained report is cleared
/// at the next start too, not left showing it for good.
#[test]
fn a_report_kept_from_before_a_start_goes_with_its_machine() {
    use std::sync::Arc;
    let dir = idn_common::testing::TempDir::new("idn-site-mqtt-restart");
    let m = SiteMqtt::new(&dir, None).unwrap();
    m.set_link(Arc::new(|_fp: &str| -> Option<String> { None }));
    let machine = |name: &str, fp: &str| {
        json!({"name": name, "fingerprint": fp, "kind": "node", "online": true,
                "revoked": false})
    };
    let lobby = machine("Lobby", "cd34");
    m.publish_machines(&json!({ "machines": [machine("Booth", "ab12"), lobby] }));
    assert_eq!(reports(&m), ["idn/booth/report", "idn/lobby/report"]);
    // Started again on the same broker (its store kept), Booth removed meanwhile.
    let again = SiteMqtt::with_broker(&dir, Some(m.broker().clone()), None).unwrap();
    again.set_link(Arc::new(|_fp: &str| -> Option<String> { None }));
    again.publish_machines(&json!({ "machines": [lobby] }));
    assert_eq!(reports(&again), ["idn/lobby/report"]);
}

/// A machine renamed is not told as having left: only its old topic is cleared (bug
/// run 2026-12).
#[test]
fn a_renamed_machine_has_not_left() {
    use std::sync::Arc;
    let dir = idn_common::testing::TempDir::new("idn-site-mqtt-rename");
    let m = SiteMqtt::new(&dir, None).unwrap();
    let store = idn_store::Store::open_redb(&dir.join("site.redb")).unwrap();
    let journal = crate::journal::Journal::open(&store, None).unwrap();
    m.set_journal(journal.clone());
    m.set_link(Arc::new(|_fp: &str| -> Option<String> { None }));
    let booth = |name: &str| {
        json!({"machines": [{"name": name, "fingerprint": "ab12", "kind": "node",
                "online": true, "revoked": false}]})
    };
    m.publish_machines(&booth("Booth"));
    m.publish_machines(&booth("Booth 2"));
    assert_eq!(reports(&m), ["idn/booth-2/report"]);
    let events = journal.after(0, 100).unwrap();
    assert!(!events.iter().any(|e| e["event"] == "left"), "{events:?}");
    // Gone from the site for real: it has.
    m.publish_machines(&json!({ "machines": [] }));
    let events = journal.after(0, 100).unwrap();
    assert!(events.iter().any(|e| e["event"] == "left"), "{events:?}");
}

/// The broker on loopback: a program connects without a login, gets the machines
/// (retained) and the events; `idn/site/…` is the Site Manager's alone; other topics
/// pass between clients.
#[test]
fn the_sites_broker_carries_machines_and_programs_topics() {
    use rumqttc::v5::mqttbytes::QoS;
    use rumqttc::v5::{AsyncClient, Event, Incoming, MqttOptions};
    let dir = idn_common::testing::TempDir::new("idn-site-mqtt");
    let m = SiteMqtt::new(&dir, None).unwrap();
    m.set(true, "127.0.0.1:0").unwrap();
    let addr: SocketAddr = m.settings()["listening"].as_str().unwrap().parse().unwrap();
    m.publish_machines(&json!({"machines": [
            {"name": "Sanctuary PC", "fingerprint": "ab", "kind": "node", "online": true, "revoked": false}
        ]}));
    let rt = tokio::runtime::Runtime::new().unwrap();
    let got = rt.block_on(async {
        let mut o = MqttOptions::new("test-program", "127.0.0.1", addr.port());
        o.set_keep_alive(std::time::Duration::from_secs(5));
        let (c, mut el) = AsyncClient::new(o, 20);
        c.subscribe("idn/#", QoS::AtLeastOnce).await.unwrap();
        // Not the Site Manager's: dropped. An outside system's own: passed on.
        c.publish("idn/site/machines", QoS::AtLeastOnce, false, "forged")
            .await
            .unwrap();
        c.publish(
            "idn/sanctuary-pc/lights/aisle",
            QoS::AtLeastOnce,
            true,
            "on",
        )
        .await
        .unwrap();
        let mut got = Vec::new();
        let end = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while tokio::time::Instant::now() < end && got.len() < 3 {
            if let Ok(Ok(Event::Incoming(Incoming::Publish(p)))) =
                tokio::time::timeout(std::time::Duration::from_millis(500), el.poll()).await
            {
                got.push((
                    String::from_utf8_lossy(&p.topic).into_owned(),
                    String::from_utf8_lossy(&p.payload).into_owned(),
                ));
            }
        }
        got
    });
    assert!(
        got.iter()
            .any(|(t, p)| t == "idn/site/machines" && p.contains("sanctuary-pc")),
        "{got:?}"
    );
    assert!(
        got.iter().any(|(t, _)| t == "idn/sanctuary-pc/report"),
        "{got:?}"
    );
    assert!(
        got.iter()
            .any(|(t, p)| t == "idn/sanctuary-pc/lights/aisle" && p == "on"),
        "{got:?}"
    );
    assert!(!got.iter().any(|(_, p)| p == "forged"), "{got:?}");
    // Off, then on again from its settings.
    m.set(false, "127.0.0.1:0").unwrap();
    assert!(m.settings()["listening"].is_null());
}

/// The trust connection tells a change once, and only for a machine the link doesn't
/// tell it for (a Node on both logged "offline" and "online" twice).
#[test]
fn the_trust_connection_tells_only_what_the_link_does_not() {
    assert_eq!(
        trust_event(None, true, false),
        None,
        "first seen: no change"
    );
    assert_eq!(trust_event(Some(true), true, false), None);
    assert_eq!(trust_event(Some(true), false, false), Some("offline"));
    assert_eq!(trust_event(Some(false), true, false), Some("online"));
    assert_eq!(
        trust_event(Some(true), false, true),
        None,
        "the link's to tell"
    );
    assert_eq!(
        trust_event(Some(false), true, true),
        None,
        "the link's to tell"
    );
}

/// A machine with a record on the link: its online and offline come from the link's
/// journal only, none from here.
#[test]
fn a_linked_machine_gets_no_trust_events() {
    let dir = idn_common::testing::TempDir::new("idn-site-mqtt-linked");
    let m = SiteMqtt::new(&dir, None).unwrap();
    use std::sync::Arc;
    let store = idn_store::Store::open_redb(&dir.join("site.redb")).unwrap();
    let journal = crate::journal::Journal::open(&store, None).unwrap();
    m.set_journal(journal.clone());
    m.set_link(Arc::new(|_fp: &str| -> Option<String> { None }));
    let machine = |online: bool| {
        json!({"machines": [{"name": "Lobby", "fingerprint": "ab12", "kind": "node",
                "online": online, "revoked": false, "link": {"topic": "lobby"}}]})
    };
    m.publish_machines(&machine(true));
    m.publish_machines(&machine(false));
    m.publish_machines(&machine(true));
    let events = journal.after(0, 100).unwrap();
    assert!(
        !events
            .iter()
            .any(|e| e["event"] == "offline" || e["event"] == "online"),
        "{events:?}"
    );
}

/// With nothing published (no broker listening, no link component) the trust
/// connection's `offline` and `online` are still told, once each: a machine on the LAN
/// only has no others.
#[test]
fn trust_events_without_publishing() {
    let dir = idn_common::testing::TempDir::new("idn-site-mqtt-unpublished");
    let m = SiteMqtt::new(&dir, None).unwrap();
    let store = idn_store::Store::open_redb(&dir.join("site.redb")).unwrap();
    let journal = crate::journal::Journal::open(&store, None).unwrap();
    m.set_journal(journal.clone());
    assert!(!m.publishes());
    let machine = |online: bool| {
        json!({"machines": [{"name": "Lobby", "fingerprint": "ab12", "kind": "node",
                "online": online, "revoked": false}]})
    };
    m.publish_machines(&machine(true));
    m.publish_machines(&machine(false));
    m.publish_machines(&machine(true));
    let events: Vec<String> = journal
        .after(0, 100)
        .unwrap()
        .iter()
        .map(|e| e["event"].as_str().unwrap_or("").to_owned())
        .collect();
    assert_eq!(events, ["offline", "online"]);
    assert!(reports(&m).is_empty(), "nothing published");
    assert!(m.said.lock_ok().is_empty());
}

/// A machine that goes away and comes back: "offline", then "online".
#[test]
fn events_for_a_machine_going_and_coming_back() {
    use rumqttc::v5::mqttbytes::QoS;
    use rumqttc::v5::{AsyncClient, Event, Incoming, MqttOptions};
    let dir = idn_common::testing::TempDir::new("idn-site-mqtt-ev");
    let m = SiteMqtt::new(&dir, None).unwrap();
    m.set(true, "127.0.0.1:0").unwrap();
    let addr: SocketAddr = m.settings()["listening"].as_str().unwrap().parse().unwrap();
    let machine = |online: bool| {
        json!({"machines": [{"name": "Booth", "fingerprint": "ab", "kind": "app",
                "online": online, "revoked": false}]})
    };
    m.publish_machines(&machine(true));
    let rt = tokio::runtime::Runtime::new().unwrap();
    let got = rt.block_on(async {
        let (c, mut el) = AsyncClient::new(MqttOptions::new("ev", "127.0.0.1", addr.port()), 20);
        c.subscribe(crate::journal::EVENTS_TOPIC, QoS::AtLeastOnce)
            .await
            .unwrap();
        let mut got = Vec::new();
        let mut step = 0;
        let end = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while tokio::time::Instant::now() < end && got.len() < 2 {
            match tokio::time::timeout(std::time::Duration::from_millis(200), el.poll()).await {
                Ok(Ok(Event::Incoming(Incoming::SubAck(_)))) => {
                    m.publish_machines(&machine(false));
                    step = 1;
                }
                Ok(Ok(Event::Incoming(Incoming::Publish(p)))) => {
                    got.push(String::from_utf8_lossy(&p.payload).into_owned());
                    if step == 1 {
                        m.publish_machines(&machine(true));
                        step = 2;
                    }
                }
                _ => {}
            }
        }
        got
    });
    assert_eq!(got.len(), 2, "{got:?}");
    assert!(got[0].contains(r#""event":"offline""#), "{got:?}");
    assert!(got[1].contains(r#""event":"online""#), "{got:?}");
}

/// Off ends the connected clients too, not only new connections.
#[test]
fn off_disconnects_the_connected() {
    use rumqttc::v5::mqttbytes::QoS;
    use rumqttc::v5::{AsyncClient, Event, Incoming, MqttOptions};
    let dir = idn_common::testing::TempDir::new("idn-site-mqtt-off");
    let m = SiteMqtt::new(&dir, None).unwrap();
    m.set(true, "127.0.0.1:0").unwrap();
    let addr: SocketAddr = m.settings()["listening"].as_str().unwrap().parse().unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let ended = rt.block_on(async {
        let (c, mut el) = AsyncClient::new(MqttOptions::new("off", "127.0.0.1", addr.port()), 20);
        c.subscribe("x/#", QoS::AtLeastOnce).await.unwrap();
        let end = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while tokio::time::Instant::now() < end {
            match tokio::time::timeout(std::time::Duration::from_millis(200), el.poll()).await {
                Ok(Ok(Event::Incoming(Incoming::SubAck(_)))) => {
                    m.set(false, "127.0.0.1:0").unwrap();
                }
                Ok(Ok(Event::Incoming(Incoming::Disconnect(_)))) | Ok(Err(_)) => return true,
                _ => {}
            }
        }
        false
    });
    assert!(ended, "still connected after off");
    std::thread::sleep(std::time::Duration::from_millis(200));
    assert!(m.settings()["clients"].as_array().unwrap().is_empty());
}
