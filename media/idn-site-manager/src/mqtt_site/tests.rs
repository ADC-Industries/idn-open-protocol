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

/// The broker's settings not readable now (a folder where the file is): told with why, and
/// not written over; read again, they are as they were.
#[test]
fn mqtt_settings_that_cant_be_read_are_not_off() {
    let dir = idn_common::testing::TempDir::new("idn-site-mqtt-unread");
    let m = opened(&dir);
    m.set(true, "127.0.0.1:0").unwrap();
    let file = settings_path(&dir);
    let bytes = std::fs::read(&file).unwrap();
    std::fs::remove_file(&file).unwrap();
    std::fs::create_dir(&file).unwrap();
    let now = m.settings();
    assert_eq!(now["on"], true, "as it runs: {now}");
    assert!(now["error"].is_string(), "{now}");
    let e = m.set(false, "").unwrap_err();
    assert_eq!(idn_common::code::code_of(&e), idn_common::code::Code::Busy);
    assert!(m.running() && file.is_dir());
    std::fs::remove_dir(&file).unwrap();
    std::fs::write(&file, &bytes).unwrap();
    let now = m.settings();
    assert!(now["error"].is_null() && now["on"] == true, "{now}");
    m.set(false, "").unwrap();
    assert!(!m.running());
}

/// The list as the Site Manager publishes it: each machine's name and its topic.
fn levels(m: &SiteMqtt, machines: Value) -> Vec<(String, String)> {
    m.publish_machines(&json!({ "machines": machines }));
    let said = m.said.lock_ok();
    let list: Value = serde_json::from_slice(said.list.as_ref().unwrap()).unwrap();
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
    assert!(m.said.lock_ok().list.is_none() && reports(&m).is_empty());
    assert_eq!(m.level_of("ab12").as_deref(), Some("lobby"));
    assert!(m.level_of("cd34").is_none());
    m.set_link();
    assert!(m.publishes());
    m.publish_machines(&machine(false));
    assert!(m.said.lock_ok().list.is_some(), "the list published");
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

/// A machine's report is published at once when something changed, and once a minute while
/// only its running numbers move; one kept from before a start is replaced at once.
#[test]
fn a_report_whose_numbers_alone_move_goes_once_a_minute() {
    use std::time::Duration;
    let dir = idn_common::testing::TempDir::new("idn-site-mqtt-quiet");
    let m = opened(&dir);
    m.set_link();
    let start = Instant::now();
    let site = |online: bool, n: u64| {
        let machine = |name: &str, fp: &str, online: bool| {
            json!({"name": name, "fingerprint": fp, "kind": "node", "online": online,
                "version": "1", "node": {"last_seen_s": n},
                "health": {"health/cpu/percent": {"value": n, "time_ms": n}},
                "link": {"online": {"rtt_ms": n, "bandwidth": {"at_ms": n, "slow": []}}}})
        };
        json!({"machines": [machine("Booth", "ab12", online), machine("Lobby", "cd34", true)]})
    };
    let seen = |m: &SiteMqtt, level: &str| -> Value {
        let r = m.broker().retained_matching(&topic::report(level));
        serde_json::from_slice(&r[0].payload).unwrap()
    };
    let at = |s: u64| start + Duration::from_secs(s);
    // The list and both reports.
    assert_eq!(m.publish_at(&site(true, 0), at(0)), 3);
    // Ten minutes of rounds, every number moving at each.
    let sent: Vec<usize> = (1..=120u64)
        .map(|r| m.publish_at(&site(true, r), at(r * 5)))
        .collect();
    assert_eq!(sent.iter().filter(|n| **n > 0).count(), 10, "{sent:?}");
    assert_eq!(sent.iter().sum::<usize>(), 20, "{sent:?}");
    assert_eq!(seen(&m, "booth")["node"]["last_seen_s"], 120);
    // Offline: at the next round, with the list, the other machine's not again.
    assert_eq!(m.publish_at(&site(false, 121), at(605)), 2);
    let booth = seen(&m, "booth");
    assert_eq!(
        (&booth["online"], &booth["node"]["last_seen_s"]),
        (&json!(false), &json!(121))
    );
    assert_eq!(seen(&m, "lobby")["node"]["last_seen_s"], 120);
    // Started again: every report once in full, though only its numbers are others.
    let again = SiteMqtt::with_broker(
        &dir,
        Some(m.broker().clone()),
        topics(&dir, "again.redb"),
        None,
    )
    .unwrap();
    again.set_link();
    again.publish_at(&site(false, 122), at(610));
    assert_eq!(seen(&again, "lobby")["node"]["last_seen_s"], 122);
    assert_eq!(again.publish_at(&site(false, 123), at(615)), 0);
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

/// A port another program holds at the start is tried again until it can be had, the
/// settings saying why meanwhile; turned off, it isn't tried any more.
#[test]
fn a_port_held_by_another_is_tried_again() {
    let dir = idn_common::testing::TempDir::new("idn-site-mqtt-held");
    let m = opened(&dir);
    let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = held.local_addr().unwrap();
    m.turn_on(addr).unwrap();
    let s = m.settings();
    assert!(!m.running() && s["on"] == true, "{s}");
    assert!(s["error"].as_str().is_some_and(|e| !e.is_empty()), "{s}");
    drop(held);
    let end = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while !m.running() {
        assert!(std::time::Instant::now() < end, "{}", m.settings());
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let s = m.settings();
    assert!(
        s["error"].is_null() && s["listening"] == addr.to_string(),
        "{s}"
    );
    m.set(false, "127.0.0.1:0").unwrap();
    let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    m.turn_on(held.local_addr().unwrap()).unwrap();
    m.set(false, "127.0.0.1:0").unwrap();
    let s = m.settings();
    assert!(s["error"].is_null() && s["on"] == false, "{s}");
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
    let journal = crate::journal::Journal::open(&store, &dir, None).unwrap();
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
