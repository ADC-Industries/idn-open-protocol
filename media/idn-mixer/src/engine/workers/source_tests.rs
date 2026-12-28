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

/// The desk knows switcher output `HOST (SW)`, on the network or not.
fn know_switcher(sh: &Shared) {
    let known = crate::switchers::Known {
        inputs: None,
        seen: 1,
        confirmed: false,
        takes_feed: false,
    };
    let mut switchers = sh.switchers.lock_ok();
    switchers.outputs.insert("HOST (SW)".into(), known);
}

/// No routes, and no channel placed; the first two linked with `link`.
fn unplaced(sh: &Shared, link: bool) {
    *sh.test_routes.lock_ok() = Some(Vec::new());
    let _ = change_settings(sh, false, |s| {
        s.channels.iter_mut().for_each(|c| c.shown = None);
        s.channels[0].link = link;
        Ok(())
    });
}

/// A switcher's output came onto two inputs by itself and parked their channels; another
/// source routed there is heard as on any other input: its channel is on the desk and in
/// the mix, after a restart too. The channel the switcher's other side is on, and one the
/// user parked, stay parked.
#[test]
fn a_source_routed_over_a_switchers_output_is_heard() {
    let dir = idn_common::testing::TempDir::new("mixer-over-switcher");
    let start = || {
        let c = Console::start(ConsoleConfig {
            name: "Over a switcher test".into(),
            channels: 4,
            mdns: Some(false),
            state_dir: Some(dir.path().to_owned()),
            ..Default::default()
        })
        .unwrap();
        know_switcher(&c.shared);
        c
    };
    let route = |ch: u16, tx: &str, tx_ch: u16| idn_open_protocol::node::routing::Route {
        ch,
        tx: tx.into(),
        tx_ch,
    };
    let now = |c: &Console, routes: &[idn_open_protocol::node::routing::Route]| {
        *c.shared.test_routes.lock_ok() = Some(routes.to_vec());
        update_routed(&c.shared);
        let d = c.shared.desk.lock_ok();
        (0..4).map(|i| d.active(i)).collect::<Vec<bool>>()
    };
    let c = start();
    // Before anything is placed: no routes yet, then the output on inputs 1–2 and 3–4.
    unplaced(&c.shared, false);
    assert_eq!(park_for(&c.shared, [0, 1], "HOST (SW)"), [0, 1]);
    let sw = [
        route(0, "HOST (SW)", 0),
        route(1, "HOST (SW)", 1),
        route(2, "HOST (SW)", 0),
        route(3, "HOST (SW)", 1),
    ];
    assert_eq!(now(&c, &sw), [false; 4]);
    // Channel 4 parked by the user meanwhile.
    c.channel(4, &serde_json::json!({"shown": false})).unwrap();
    // Another source onto inputs 1 and 4.
    let mut over = sw.to_vec();
    over[0] = route(0, "HOST (Stage box)", 0);
    over[3] = route(3, "HOST (Stage box)", 3);
    assert_eq!(now(&c, &over), [true, false, false, false]);
    assert_eq!(c.settings().channels[0].shown, Some(true));
    // In the mix: a tone on input 1 comes out of main.
    let peak = {
        let mut d = c.shared.desk.lock_ok();
        let block = d.settings().block;
        let tone = (0..block).map(|k| if k % 32 < 16 { 0.25 } else { -0.25 });
        let mut input = vec![vec![0f32; block]; 4];
        input[0] = tone.collect();
        let mut out = vec![vec![0f32; block]; crate::desk::OUTPUTS];
        for _ in 0..200 {
            d.process(&input, &mut out);
        }
        out[0].iter().fold(0f32, |m, v| m.max(v.abs()))
    };
    assert!(peak > 0.01, "{peak}");
    drop(c);
    // Started again: what the desk parked for the switcher is still told from what the user
    // parked.
    let c = start();
    over[1] = route(1, "HOST (Stage box)", 1);
    assert_eq!(now(&c, &over), [true, true, false, false]);
}

/// A linked pair waits for both its inputs: with the switcher's other side still on one, that
/// would be in the mix too.
#[test]
fn a_linked_pair_stays_parked_until_the_switcher_is_off_both() {
    let c = Console::start(ConsoleConfig {
        name: "Linked over a switcher test".into(),
        channels: 2,
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let sh = &c.shared;
    know_switcher(sh);
    unplaced(sh, true);
    let on = |left: &str, right: &str| {
        let route = |ch: u16, tx: &str| idn_open_protocol::node::routing::Route {
            ch,
            tx: tx.into(),
            tx_ch: ch,
        };
        *sh.test_routes.lock_ok() = Some(vec![route(0, left), route(1, right)]);
        update_routed(sh);
        sh.desk.lock_ok().active(0)
    };
    assert!(!on("HOST (SW)", "HOST (SW)"));
    assert!(!on("HOST (Stage box)", "HOST (SW)"));
    assert!(on("HOST (Stage box)", "HOST (Stage box)"));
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

/// An input a host feeds counts as routed with the routes known too (a desk with a Node):
/// its channel is in use once shown, and one not placed yet goes on the desk as with a route.
#[test]
fn a_fed_input_is_in_use_with_the_routes_known() {
    let c = Console::start(ConsoleConfig {
        name: "Fed with routes test".into(),
        channels: 4,
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let sh = &c.shared;
    *sh.test_routes.lock_ok() = Some(Vec::new());
    c.channel(2, &serde_json::json!({"source": 4, "shown": true}))
        .unwrap();
    let active = || -> Vec<bool> {
        update_routed(sh);
        let d = sh.desk.lock_ok();
        (0..4).map(|i| d.active(i)).collect()
    };
    assert_eq!(active(), [false; 4]);
    c.feed("Tone", 3, 48_000, &[vec![0.0; 480], vec![0.0; 480]])
        .unwrap();
    // Channel 2 plays input 4, channel 3 its own; channel 4's input is channel 2's too.
    assert_eq!(active(), [false, true, true, true]);
    let shown: Vec<Option<bool>> = {
        let d = sh.desk.lock_ok();
        d.settings().channels.iter().map(|c| c.shown).collect()
    };
    assert_eq!(shown[2], Some(true), "placed as with a route");
    c.feed_stop("Tone");
    assert_eq!(active(), [false; 4]);
}
