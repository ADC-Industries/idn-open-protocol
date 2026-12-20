use super::*;

fn console(name: &str) -> Console {
    Console::start(ConsoleConfig {
        name: name.into(),
        channels: 8,
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap()
}

/// A caller holding a token of `scope`.
fn holder(scope: &str) -> Who {
    let mut w = Who::host("carol");
    w.scope = Scope::parse(scope).unwrap();
    w
}

#[test]
fn the_scope_names_a_bus() {
    let ok = |s: &str| BusSel::parse(s).unwrap();
    assert_eq!(ok("main"), BusSel::Main);
    assert_eq!(ok("aux:16"), BusSel::Aux(16));
    assert_eq!(ok("group:8"), BusSel::Group(8));
    assert_eq!(ok("matrix:1"), BusSel::Matrix(1));
    assert_eq!(ok("name:Live_Stream"), BusSel::Named("live-stream".into()));
    assert_eq!(ok("stream"), BusSel::Stream);
    assert_eq!(ok("name:stream"), BusSel::Named("stream".into()));
    for bad in [
        "aux:0",
        "aux:17",
        "matrix:9",
        "group:x",
        "fx:1",
        "name:--",
        "headphones:1",
    ] {
        assert!(BusSel::parse(bad).is_err(), "{bad}");
    }
    assert_eq!(name_key(" Live  Stream! "), "live-stream");
}

/// A `bus:aux:N` token changes the sends into aux N and its master, nothing else; a
/// read token nothing; a control token anything.
#[test]
fn a_bus_token_changes_its_bus_alone() {
    let c = console("Bus scope test");
    let who = holder("bus:aux:5");
    let run = |cmd: &str, v: Value| c.command_as(&who, cmd, &v);
    let mut send5 = vec![Value::Null; 4];
    send5.push(json!({"on": true, "level": -6.0, "pre": false}));
    run("channel", json!({"n": 2, "sends": send5})).unwrap();
    run("channels", json!({"n": [3, 4], "sends": send5})).unwrap();
    run(
        "bus",
        json!({"bus": 5, "fader": -3.0, "mute": true, "eq": [{"gain": 2.0}]}),
    )
    .unwrap();
    run(
        "bus",
        json!({"bus": "5", "geq": {"on": true}, "comp": {"ratio": 3.0}}),
    )
    .unwrap();
    let s = c.settings();
    assert_eq!(s.channels[1].sends[4].level, -6.0);
    assert!(s.channels[3].sends[4].on);
    assert_eq!((s.aux[4].fader, s.aux[4].mute), (-3.0, true));
    // Pan only into a stereo aux.
    let pan = {
        let mut p = vec![Value::Null; 4];
        p.push(json!({"pan": -0.5}));
        json!({"n": 1, "sends": p})
    };
    assert!(run("channel", pan.clone()).unwrap_err().contains("mono"));
    Console::bus(&c, "5", &json!({"stereo": true})).unwrap();
    run("channel", pan).unwrap();
    // Everything else: refused, saying so.
    let mut send6 = vec![Value::Null; 5];
    send6.push(json!({"level": 0.0}));
    for (cmd, v) in [
        ("channel", json!({"n": 1, "sends": send6})),
        ("channel", json!({"n": 1, "fader": -10.0})),
        ("channel", json!({"n": 1, "name": "X"})),
        ("channel", json!({"n": 1, "fx_sends": [{"level": 0.0}]})),
        ("bus", json!({"bus": 6, "fader": 0.0})),
        ("bus", json!({"bus": "main", "fader": 0.0})),
        ("bus", json!({"bus": 5, "name": "Mine"})),
        ("bus", json!({"bus": 5, "inserts": []})),
        ("bus", json!({"bus": 5, "listen": true})),
        ("matrix", json!({"matrix": 1, "fader": 0.0})),
        ("group", json!({"group": 1, "mute": true})),
        ("snapshot_recall", json!({"name": "A"})),
        ("snapshot_save", json!({"name": "A"})),
        ("lock", json!({"on": true})),
        ("desk", json!({"automix": true})),
        ("output", json!({"out": 1, "source": ""})),
        ("dca", json!({"dca": 1, "mute": true})),
        ("record_start", json!({})),
        ("record_marker", json!({})),
        ("marker_delete", json!({"recording": "Sunday", "id": 1})),
        ("player_play", json!({})),
        ("player_patch", json!({"role": "click", "channel": 1})),
        ("plugins_scan", json!({})),
        ("insert", json!({"bus": 5, "op": "remove", "index": 0})),
        ("press", json!({"button": 1})),
    ] {
        let e = run(cmd, v.clone()).unwrap_err();
        assert!(
            e.contains("outside this token's bus (aux 5)"),
            "{cmd} {v}: {e}"
        );
    }
    let s = c.settings();
    assert_eq!(s.channels[0].fader, 0.0);
    assert!(!s.channels[0].sends[5].on && s.aux[5].fader == 0.0 && !s.dca[0].mute);
    assert!(!c.locked());
    // Read and control: as before.
    assert_eq!(
        c.permits(&holder("read"), "channel", &json!({"n": 1, "fader": 0.0})),
        Err("read-only".into())
    );
    assert!(c.permits(&holder("control"), "lock", &json!({})).is_ok());
    assert!(
        c.permits(&holder("iem:band"), "channel", &json!({}))
            .unwrap_err()
            .contains("outside this token's IEM mix (band)")
    );
    // A token of several mixes changes each of them, and no other.
    let two = holder("iem:band,keys");
    for m in ["band", "keys"] {
        assert!(c.permits(&two, "iem_mix", &json!({"id": m})).is_ok(), "{m}");
    }
    assert!(
        c.permits(&two, "iem_mix", &json!({"id": "drums"}))
            .unwrap_err()
            .contains("outside this token's IEM mix (band,keys): another mix")
    );
    // Which mix a phone plays is no change of the desk: a read token's phone says it.
    assert!(
        c.permits(&holder("read"), "iem_playing", &json!({}))
            .is_ok()
    );
    // The audit: carol's changes, done and refused.
    let log = c.audit().newest(100);
    assert!(log.iter().any(|l| l["user"] == "carol" && l["ok"] == true));
    assert!(log.iter().any(|l| l["user"] == "carol" && l["ok"] == false));
}

/// `send` (one channel's send into one aux bus): a control token any, a bus token
/// only into its own aux bus (pan only into a stereo one), nothing into a group.
#[test]
fn the_send_command_and_bus_tokens() {
    let c = console("Send test");
    c.command(
        "send",
        &json!({"n": 2, "bus": 3, "level": -12.0, "on": true}),
    )
    .unwrap();
    let s = c.settings();
    assert_eq!(
        (s.channels[1].sends[2].level, s.channels[1].sends[2].on),
        (-12.0, true)
    );
    // Only the keys given change; null `pre` is the bus's again.
    c.command("send", &json!({"n": 2, "bus": "3", "pre": true}))
        .unwrap();
    c.command("send", &json!({"n": 2, "bus": 3, "pre": null}))
        .unwrap();
    let s = c.settings();
    assert_eq!(s.channels[1].sends[2].level, -12.0);
    assert_eq!(s.channels[1].sends[2].pre, None);
    for bad in [
        json!({"n": 2, "bus": 17, "level": 0.0}),
        json!({"n": 2, "bus": 3}),
        json!({"n": 0, "bus": 3, "on": true}),
        json!({"n": 2, "bus": 3, "on": "yes"}),
        json!({"n": 2, "bus": 3, "fader": 0.0}),
    ] {
        assert!(c.command("send", &bad).is_err(), "{bad}");
    }
    let who = holder("bus:aux:5");
    c.command_as(
        &who,
        "send",
        &json!({"n": 1, "bus": 5, "level": -6.0, "on": true}),
    )
    .unwrap();
    assert_eq!(c.settings().channels[0].sends[4].level, -6.0);
    let e = c
        .command_as(&who, "send", &json!({"n": 1, "bus": 6, "level": 0.0}))
        .unwrap_err();
    assert!(e.contains("outside this token's bus (aux 5)"), "{e}");
    let e = c
        .command_as(&who, "send", &json!({"n": 1, "bus": 5, "pan": 0.5}))
        .unwrap_err();
    assert!(e.contains("mono"), "{e}");
    assert!(
        c.command_as(
            &holder("bus:group:1"),
            "send",
            &json!({"n": 1, "bus": 1, "on": true})
        )
        .is_err()
    );
    assert!(
        c.command_as(
            &holder("read"),
            "send",
            &json!({"n": 1, "bus": 1, "on": true})
        )
        .is_err()
    );
}

/// A group's or the main bus's token: its channels' assignment and its master.
#[test]
fn group_main_and_matrix_tokens() {
    let c = console("Bus kinds test");
    let g = holder("bus:group:2");
    c.command_as(&g, "channel", &json!({"n": 1, "groups": [null, true]}))
        .unwrap();
    c.command_as(&g, "group", &json!({"group": 2, "fader": -4.0}))
        .unwrap();
    assert!(
        c.command_as(&g, "channel", &json!({"n": 1, "groups": [true]}))
            .is_err()
    );
    assert!(
        c.command_as(&g, "group", &json!({"group": 2, "to_main": true}))
            .is_err()
    );
    assert!(
        c.command_as(&g, "group", &json!({"group": 2, "geq": {}}))
            .is_err()
    );
    let m = holder("bus:main");
    c.command_as(&m, "channel", &json!({"n": 1, "main": false}))
        .unwrap();
    c.command_as(&m, "bus", &json!({"bus": "main", "fader": -2.0}))
        .unwrap();
    assert!(
        c.command_as(&m, "bus", &json!({"bus": "main", "dim": true}))
            .is_err()
    );
    assert!(
        c.command_as(&m, "channel", &json!({"n": 1, "fader": -2.0}))
            .is_err()
    );
    let x = holder("bus:matrix:3");
    c.command_as(
        &x,
        "matrix",
        &json!({"matrix": 3, "sources": [{"level": -5.0}], "mute": true}),
    )
    .unwrap();
    // (A stray address in the body names another bus: refused.)
    assert!(
        c.command_as(
            &x,
            "matrix",
            &json!({"matrix": 3, "group": 1, "mute": true})
        )
        .is_err()
    );
    assert!(
        c.command_as(&x, "channel", &json!({"n": 1, "main": true}))
            .is_err()
    );
    let s = c.settings();
    assert!(s.channels[0].groups[1] && !s.channels[0].main);
    assert_eq!((s.groups[1].fader, s.main.fader), (-4.0, -2.0));
    assert_eq!(
        (s.matrix[2].sources[0].level, s.matrix[2].mute),
        (-5.0, true)
    );
}

/// A bus token's state, meters and control limits: its bus alone.
#[test]
fn a_bus_tokens_state_is_its_bus_alone() {
    let c = console("Bus state test");
    c.channel(
        1,
        &json!({"name": "Pastor", "color": "#ff0000", "link": true}),
    )
    .unwrap();
    c.channel(
        3,
        &json!({"sends": [null, null, {"on": true, "level": -12.0}]}),
    )
    .unwrap();
    Console::bus(&c, "4", &json!({"fader": -7.0})).unwrap();
    let st = c.state_for(&holder("bus:aux:3"));
    let keys: Vec<&str> = st.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(
        keys.iter()
            .copied()
            .collect::<std::collections::BTreeSet<_>>(),
        [
            "bus", "channels", "error", "locked", "name", "scope", "version"
        ]
        .into()
    );
    assert_eq!(st["scope"], "bus:aux:3");
    let b = &st["bus"];
    assert_eq!(
        (b["kind"].as_str(), b["index"].as_u64()),
        (Some("aux"), Some(3))
    );
    assert_eq!(b["number"], "Aux 3");
    assert_eq!(b["command"], json!({"cmd": "bus", "bus": 3}));
    assert!(b["settings"]["fader"].is_number() && b["settings"]["geq"].is_object());
    assert!(b["settings"]["inserts"].is_null() && b["settings"]["name"].is_null());
    let ch = st["channels"].as_array().unwrap();
    assert_eq!(ch.len(), 8);
    assert_eq!(
        (ch[0]["name"].as_str(), ch[0]["color"].as_str()),
        (Some("Pastor"), Some("#ff0000"))
    );
    assert_eq!(
        (ch[1]["linked"].as_bool(), ch[1]["lead"].as_u64()),
        (Some(true), Some(1))
    );
    assert_eq!(ch[2]["send"]["level"], -12.0);
    assert_eq!(ch[2]["send"]["on"], true);
    // Nothing of the other buses (aux 4's fader of −7 is nowhere).
    let text = st.to_string();
    assert!(
        !text.contains("-7.0") && !text.contains("\"settings\":{\"channels\""),
        "{text}"
    );
    assert!(st["channels"][0].get("fader").is_none());
    // Meters: the channels', the bus's two channels and its reduction.
    let m = c.meters_for(&holder("bus:aux:3"));
    assert_eq!(m["bus"].as_array().map(Vec::len), Some(2));
    assert!(m["ch"].is_array() && m["bus_gr"].is_array());
    assert!(m.get("out").is_none() && m.get("lufs").is_none());
    assert!(c.meters_for(&holder("bus:main")).get("lufs").is_some());
    // Controls: the bus's strip and a send's.
    let t = c.controls_for(&holder("bus:aux:3"));
    assert!(t["bus"]["fader"].is_object() && t["channel"]["sends"]["level"].is_object());
    assert!(
        t["channel"]["sends"].get("pan").is_none(),
        "a mono aux: no pan"
    );
    assert!(t.get("dca").is_none() && t["bus"].get("effect").is_none());
    assert!(c.controls_for(&holder("bus:group:1"))["channel"].is_null());
    // A matrix mix: its sources named, no channel sends.
    let mx = c.state_for(&holder("bus:matrix:2"));
    assert_eq!(mx["bus"]["sources"][0]["name"], "main");
    assert!(mx["bus"]["settings"]["sources"].is_array());
    assert!(mx["channels"][0]["send"].is_null());
    // Read and control tokens: the whole state.
    assert!(c.state_for(&holder("read"))["settings"]["aux"].is_array());
    assert!(c.state_for(&holder("control"))["settings"]["aux"].is_array());
}

/// `bus:name:NAME` (and a bare `bus:NAME`): the bus by that name now, found when
/// checked; none or two: nothing allowed.
#[test]
fn a_bus_is_found_by_name() {
    let c = console("Bus name test");
    let stream = holder("bus:foh");
    let e = c
        .permits(&stream, "bus", &json!({"bus": 4, "fader": 0.0}))
        .unwrap_err();
    assert!(
        e.contains("outside this token's bus") && e.contains("no bus named"),
        "{e}"
    );
    assert!(
        c.state_for(&stream)["error"]
            .as_str()
            .unwrap()
            .contains("no bus named")
    );
    Console::bus(&c, "4", &json!({"name": "FOH"})).unwrap();
    c.command_as(&stream, "bus", &json!({"bus": 4, "fader": -1.0}))
        .unwrap();
    assert!(
        c.permits(&stream, "bus", &json!({"bus": 3, "fader": 0.0}))
            .is_err()
    );
    assert_eq!(c.state_for(&stream)["bus"]["index"], 4);
    let named = holder("bus:name:live-stream");
    c.command("matrix", &json!({"matrix": 2, "name": "Live Stream"}))
        .unwrap();
    assert_eq!(c.state_for(&named)["bus"]["kind"], "matrix");
    // Renamed away: it follows the name, not the bus.
    Console::bus(&c, "4", &json!({"name": "Lobby"})).unwrap();
    assert!(
        c.permits(&stream, "bus", &json!({"bus": 4, "fader": 0.0}))
            .is_err()
    );
    // `bus:stream`: the dedicated stream bus, whatever the others are named.
    assert_eq!(c.state_for(&holder("bus:stream"))["bus"]["kind"], "stream");
    // Two buses by one name: neither.
    c.command("group", &json!({"group": 1, "name": "live stream"}))
        .unwrap();
    let e = c.state_for(&named)["error"].as_str().unwrap().to_owned();
    assert!(e.contains("more than one bus"), "{e}");
    assert!(
        c.permits(&named, "matrix", &json!({"matrix": 2, "mute": true}))
            .is_err()
    );
}
