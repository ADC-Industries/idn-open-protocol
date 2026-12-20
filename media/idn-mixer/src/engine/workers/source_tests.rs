use super::super::{Console, ConsoleConfig};
use super::*;
use idn_open_protocol::node::routing::AudioOrigin;
use std::time::{Duration, Instant};

/// Who is talking, from a Voice channel's metadata (§M.28.3): the names in order,
/// escaped ones read back, blank ones left out; each one's id where given (escaped
/// ones read back; none from an older sender, a blank or an over-long one); an empty
/// element is nobody; metadata without it says nothing.
#[test]
fn talkers_from_metadata() {
    let named = |n: &str| (n.to_owned(), None);
    let with_id = |n: &str, id: &str| (n.to_owned(), Some(id.to_owned()));
    assert_eq!(
        talkers_of(
            r#"<idn_talkers><talker name="Alice"/><talker name="Bob &amp; Co"/><talker name=" "/></idn_talkers>"#
        ),
        Some(vec![named("Alice"), named("Bob & Co")])
    );
    assert_eq!(
        talkers_of(
            r#"<idn_talkers><talker name="Alice" id="alice"/><talker name="Phone" id="handset:7&lt;&amp;&quot;"/><talker name="Guest" id=" "/><talker name=" " id="driver:1"/></idn_talkers>"#
        ),
        Some(vec![
            with_id("Alice", "alice"),
            with_id("Phone", "handset:7<&\""),
            named("Guest"),
        ])
    );
    let long = "x".repeat(MAX_TALKER_ID + 1);
    assert_eq!(
        talkers_of(&format!(
            r#"<idn_talkers><talker name="Eve" id="{long}"/></idn_talkers>"#
        )),
        Some(vec![named("Eve")])
    );
    assert_eq!(talkers_of("<idn_talkers/>"), Some(vec![]));
    assert_eq!(
        talkers_of(r#"<meta><idn_talkers><talker name="Carol"/></idn_talkers></meta>"#),
        Some(vec![named("Carol")])
    );
    assert_eq!(talkers_of("<idn_site_time t=\"1\"/>"), None);
    assert_eq!(talkers_of("<idn_talkers><talker"), None);
    let many: String = (0..40)
        .map(|k| format!("<talker name=\"P{k}\"/>"))
        .collect();
    let list = talkers_of(&format!("<idn_talkers>{many}</idn_talkers>")).unwrap();
    assert_eq!(list.len(), MAX_TALKERS);
}

/// A transmitter's channel as a desk input's origin (§M.28.3): a device's own labels,
/// or a pool's `DEVICE/CHANNEL`; nothing where a pool's channel is unsubscribed.
#[test]
fn origins_from_a_transmitters_channels() {
    let card = AudioOrigin {
        kind: "sound_card".into(),
        device: "Focusrite 18i20".into(),
        channels: vec!["In 1".into(), "In 2".into()],
    };
    let o = origin_of(&card, 1).unwrap();
    assert_eq!(
        (o.kind.as_str(), o.device.as_str(), o.channel.as_str()),
        ("sound_card", "Focusrite 18i20", "In 2")
    );
    let pool = AudioOrigin {
        kind: "network_device".into(),
        device: String::new(),
        channels: vec!["Stage Box Left/Mic 5".into(), String::new()],
    };
    let o = origin_of(&pool, 0).unwrap();
    assert_eq!(
        (o.device.as_str(), o.channel.as_str()),
        ("Stage Box Left", "Mic 5")
    );
    assert!(origin_of(&pool, 1).is_none());
    assert!(origin_of(&pool, 9).is_none());
    // A network-audio device's `device.json`: each receive channel's subscription.
    let v = serde_json::json!({"rx": [
        {"name": "RX 1", "from": {"device": "Stage Box Left", "channel": "Mic 5"}},
        {"name": "RX 2", "from": null},
    ]});
    assert_eq!(
        ring_subs_of(&v),
        vec![Some(("Stage Box Left".into(), "Mic 5".into())), None]
    );
}

/// A route kept from before, from a switcher's output to the desk: its channels are
/// parked, not placed (a desk started anew with the Node's
/// routes kept put them on, and the sound went round); another source's go on, and
/// one the user brought on stays.
#[test]
fn channels_on_a_switchers_kept_routes_are_parked() {
    let c = Console::start(ConsoleConfig {
        name: "Kept routes test".into(),
        channels: 4,
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let sh = &c.shared;
    let route = |ch: u16, tx: &str| idn_open_protocol::node::routing::Route {
        ch,
        tx: tx.into(),
        tx_ch: 0,
    };
    sh.switchers_here.lock_ok().insert("HOST (SW)".into());
    *sh.test_routes.lock_ok() = Some(vec![
        route(0, "HOST (Stage box)"),
        route(1, "HOST (SW)"),
        route(2, "HOST (SW)"),
    ]);
    let _ = change_settings(sh, false, |s| {
        s.channels[2].shown = Some(true);
        Ok(())
    });
    update_routed(sh);
    let shown = || -> Vec<Option<bool>> {
        let d = sh.desk.lock_ok();
        d.settings().channels.iter().map(|c| c.shown).collect()
    };
    assert_eq!(shown(), [Some(true), Some(false), Some(true), None]);
    // The switcher gone from the network, the route still there: it stays parked.
    sh.switchers_here.lock_ok().clear();
    update_routed(sh);
    assert_eq!(shown()[1], Some(false));
}

/// A source by name that the network's list doesn't have yet waits (neither placed nor
/// parked): a switcher's output started after the desk is heard before it is listed.
/// Listed as a switcher's, it is parked; a listed ordinary source goes on at once.
#[test]
fn a_named_source_not_listed_yet_waits() {
    let c = Console::start(ConsoleConfig {
        name: "Unlisted test".into(),
        channels: 4,
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let sh = &c.shared;
    let route = |ch: u16, tx: &str| idn_open_protocol::node::routing::Route {
        ch,
        tx: tx.into(),
        tx_ch: 0,
    };
    *sh.listed.lock_ok() = Some(["HOST (Stage box)".to_owned()].into());
    // (The third by the same name in another case: the network takes it as the same.)
    *sh.test_routes.lock_ok() = Some(vec![
        route(0, "HOST (Stage box)"),
        route(1, "HOST (SW)"),
        route(2, "host (sw)"),
    ]);
    for tx in ["HOST (SW)", "host (sw)"] {
        sh.heard.lock_ok().insert(tx.into(), Instant::now());
    }
    let shown = || -> Vec<Option<bool>> {
        let d = sh.desk.lock_ok();
        d.settings().channels.iter().map(|c| c.shown).collect()
    };
    update_routed(sh);
    assert_eq!(shown()[..3], [Some(true), None, None]);
    update_routed(sh);
    assert_eq!(shown()[1..3], [None, None], "still waiting");
    sh.switchers_here.lock_ok().insert("HOST (SW)".into());
    update_routed(sh);
    assert_eq!(shown()[1..3], [Some(false), Some(false)]);
}

/// A Voice channel's talkers on the desk (§M.28.3), end to end from the router's
/// metadata: the input's source and name say who talks, the state's version grows,
/// and they are forgotten with the transmitter (its route and `Gone`) and when not
/// said again within `TALKERS_FORGET`.
#[test]
fn talkers_name_the_input_until_forgotten() {
    let c = Console::start(ConsoleConfig {
        name: "Talkers test".into(),
        channels: 4,
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let sh = &c.shared;
    let tx = "HOST (Voice 1)";
    *sh.test_routes.lock_ok() = Some(vec![idn_open_protocol::node::routing::Route {
        ch: 0,
        tx: tx.into(),
        tx_ch: 0,
    }]);
    update_routed(sh);
    let first = || sh.input_sources.lock_ok()[0].clone();
    let plain = first().label;
    assert_eq!(plain, "Voice 1 1");
    assert_eq!(first().talkers, None, "never said");

    let v = c.version();
    note_talkers(
        &sh.talkers,
        tx,
        r#"<idn_talkers><talker name="Alice" id="alice"/><talker name="Bob"/></idn_talkers>"#,
    );
    // Metadata of another kind says nothing about talkers.
    note_talkers(&sh.talkers, tx, r#"<idn_site_time t="1"/>"#);
    update_routed(sh);
    assert_eq!(
        first().talkers,
        Some(vec!["Alice".to_owned(), "Bob".to_owned()])
    );
    // Their ids beside them, null where none was given.
    assert_eq!(
        first().talkers_ids,
        Some(vec![Some("alice".to_owned()), None])
    );
    assert_eq!(first().label, "Voice 1 1: Alice, Bob");
    assert_eq!(sh.input_names.lock_ok()[0], "Voice 1 1: Alice, Bob");
    assert!(c.version() > v, "a new state version");

    // Nobody now: the usual name, an empty list.
    let v = c.version();
    note_talkers(&sh.talkers, tx, "<idn_talkers/>");
    update_routed(sh);
    assert_eq!(
        (first().label, first().talkers),
        (plain.clone(), Some(Vec::new()))
    );
    assert_eq!(first().talkers_ids, Some(Vec::new()));
    assert!(c.version() > v);

    // Renamed mid-service: the name changes, the id stays.
    note_talkers(
        &sh.talkers,
        tx,
        r#"<idn_talkers><talker name="Alice (FOH)" id="alice"/></idn_talkers>"#,
    );
    update_routed(sh);
    assert_eq!(first().label, "Voice 1 1: Alice (FOH)");
    assert_eq!(first().talkers_ids, Some(vec![Some("alice".to_owned())]));

    // Not said again for longer than TALKERS_FORGET (the program died without its
    // last element): forgotten.
    note_talkers(
        &sh.talkers,
        tx,
        r#"<idn_talkers><talker name="Carol"/></idn_talkers>"#,
    );
    update_routed(sh);
    assert_eq!(first().label, "Voice 1 1: Carol");
    let stale = Instant::now()
        .checked_sub(TALKERS_FORGET + Duration::from_secs(1))
        .unwrap();
    sh.talkers.lock_ok().get_mut(tx).unwrap().1 = stale;
    update_routed(sh);
    assert_eq!((first().label, first().talkers), (plain.clone(), None));
    assert_eq!(first().talkers_ids, None);
    assert!(!sh.talkers.lock_ok().contains_key(tx));

    // The transmitter gone (its route taken away, `Gone` forgetting its talkers).
    note_talkers(
        &sh.talkers,
        tx,
        r#"<idn_talkers><talker name="Dan"/></idn_talkers>"#,
    );
    update_routed(sh);
    assert_eq!(first().talkers, Some(vec!["Dan".to_owned()]));
    *sh.test_routes.lock_ok() = Some(Vec::new());
    sh.talkers.lock_ok().remove(tx);
    update_routed(sh);
    assert_eq!(first().talkers, None);
    assert_eq!(first().talkers_ids, None);
    assert_eq!(first().kind, None);
}
