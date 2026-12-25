use super::*;

/// The machines' levels, in a store of their own in `dir`.
fn topics(dir: &Path, file: &str) -> Topics {
    Topics::open(&idn_store::Store::open_redb(&dir.join(file)).unwrap()).unwrap()
}

/// The site's broker in `dir`, none given.
fn opened(dir: &Path) -> SiteMqtt {
    SiteMqtt::with_broker(dir, None, topics(dir, "topics.redb"), None).unwrap()
}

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
    let m = opened(&dir);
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
    // The first gone, and the site started again on a store without the levels (one from
    // before they were kept there): each under the topic it was published by.
    assert_eq!(levels(&m, json!([b])), one[1..]);
    levels(&m, json!([a, b]));
    let again = SiteMqtt::with_broker(
        &dir,
        Some(m.broker().clone()),
        topics(&dir, "again.redb"),
        None,
    )
    .unwrap();
    again.set_link();
    assert_eq!(levels(&again, json!([b])), one[1..]);
    // Nothing of a name kept: still apart, and never an empty level.
    let two = levels(
        &m,
        json!([booth("  ", "bb11bb22cc33"), booth("#", "ee99ee88dd77")]),
    );
    assert_eq!(
        two.iter().map(|(_, t)| t.as_str()).collect::<Vec<_>>(),
        ["machine-bb11bb22", "machine-ee99ee88"]
    );
}

/// With the TCP broker off but the link component beside it, the machines are still
/// published (the link's clients take them); with neither, each still has its topic level.
#[test]
fn machines_published_with_the_link_and_no_tcp_broker() {
    let dir = idn_common::testing::TempDir::new("idn-site-mqtt-link-only");
    let m = opened(&dir);
    assert!(!m.running() && !m.publishes());
    let machine = |online: bool| {
        json!({"machines": [{"name": "Lobby", "fingerprint": "ab12", "kind": "node",
                "online": online, "revoked": false}]})
    };
    m.publish_machines(&machine(true));
    assert!(m.said.lock_ok().is_empty() && reports(&m).is_empty());
    assert_eq!(m.level_of("ab12").as_deref(), Some("lobby"));
    assert!(m.level_of("cd34").is_none());
    m.set_link();
    assert!(m.publishes());
    m.publish_machines(&machine(false));
    assert!(m.said.lock_ok().contains_key(""), "the list published");
    assert_eq!(reports(&m), ["idn/lobby/report"]);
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
    let dir = idn_common::testing::TempDir::new("idn-site-mqtt-restart");
    let m = opened(&dir);
    m.set_link();
    let machine = |name: &str, fp: &str| {
        json!({"name": name, "fingerprint": fp, "kind": "node", "online": true,
                "revoked": false})
    };
    let lobby = machine("Lobby", "cd34");
    m.publish_machines(&json!({ "machines": [machine("Booth", "ab12"), lobby] }));
    assert_eq!(reports(&m), ["idn/booth/report", "idn/lobby/report"]);
    // Started again on the same broker (its store kept), Booth removed meanwhile.
    let again = SiteMqtt::with_broker(
        &dir,
        Some(m.broker().clone()),
        topics(&dir, "again.redb"),
        None,
    )
    .unwrap();
    again.set_link();
    again.publish_machines(&json!({ "machines": [lobby] }));
    assert_eq!(reports(&again), ["idn/lobby/report"]);
}

/// A machine renamed keeps its topic (its new name in its report); gone from the site, its
/// report is cleared.
#[test]
fn a_renamed_machine_keeps_its_topic() {
    let dir = idn_common::testing::TempDir::new("idn-site-mqtt-rename");
    let m = opened(&dir);
    m.set_link();
    let booth = |name: &str| {
        json!([{"name": name, "fingerprint": "ab12", "kind": "node",
                "online": true, "revoked": false}])
    };
    let named = |name: &str| vec![(name.to_owned(), "booth".to_owned())];
    assert_eq!(levels(&m, booth("Booth")), named("Booth"));
    assert_eq!(levels(&m, booth("Stage")), named("Stage"));
    assert_eq!(reports(&m), ["idn/booth/report"]);
    assert_eq!(m.level_of("ab12").as_deref(), Some("booth"));
    m.publish_machines(&json!({ "machines": [] }));
    assert!(reports(&m).is_empty());
    // (Back again: the same.)
    assert_eq!(levels(&m, booth("Stage")), named("Stage"));
}

/// The broker on loopback: a program connects without a login, gets the machines
/// (retained) and the events; `idn/site/…` is the Site Manager's alone; other topics
/// pass between clients.
#[test]
fn the_sites_broker_carries_machines_and_programs_topics() {
    use rumqttc::v5::mqttbytes::QoS;
    use rumqttc::v5::{AsyncClient, Event, Incoming, MqttOptions};
    let dir = idn_common::testing::TempDir::new("idn-site-mqtt");
    let m = opened(&dir);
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

/// The journal's events reach the broker's clients, on `idn/site/events`.
#[test]
fn the_journals_events_are_published() {
    use rumqttc::v5::mqttbytes::QoS;
    use rumqttc::v5::{AsyncClient, Event, Incoming, MqttOptions};
    let dir = idn_common::testing::TempDir::new("idn-site-mqtt-ev");
    let m = opened(&dir);
    m.set(true, "127.0.0.1:0").unwrap();
    let addr: SocketAddr = m.settings()["listening"].as_str().unwrap().parse().unwrap();
    let store = idn_store::Store::open_redb(&dir.join("site.redb")).unwrap();
    let journal = crate::journal::Journal::open(&store, None).unwrap();
    journal.set_broker(m.broker().clone());
    let rt = tokio::runtime::Runtime::new().unwrap();
    let got = rt.block_on(async {
        let (c, mut el) = AsyncClient::new(MqttOptions::new("ev", "127.0.0.1", addr.port()), 20);
        c.subscribe(crate::journal::EVENTS_TOPIC, QoS::AtLeastOnce)
            .await
            .unwrap();
        let mut got = Vec::new();
        let end = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while tokio::time::Instant::now() < end && got.len() < 2 {
            match tokio::time::timeout(std::time::Duration::from_millis(200), el.poll()).await {
                Ok(Ok(Event::Incoming(Incoming::SubAck(_)))) => {
                    journal.put(json!({"event": "online", "fingerprint": "ab"}));
                    journal.put(json!({"event": "offline", "fingerprint": "ab"}));
                }
                Ok(Ok(Event::Incoming(Incoming::Publish(p)))) => {
                    got.push(String::from_utf8_lossy(&p.payload).into_owned());
                }
                _ => {}
            }
        }
        got
    });
    assert_eq!(got.len(), 2, "{got:?}");
    assert!(got[0].contains(r#""event":"online""#), "{got:?}");
    assert!(got[1].contains(r#""event":"offline""#), "{got:?}");
}

/// Off ends the connected clients too, not only new connections.
#[test]
fn off_disconnects_the_connected() {
    use rumqttc::v5::mqttbytes::QoS;
    use rumqttc::v5::{AsyncClient, Event, Incoming, MqttOptions};
    let dir = idn_common::testing::TempDir::new("idn-site-mqtt-off");
    let m = opened(&dir);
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
