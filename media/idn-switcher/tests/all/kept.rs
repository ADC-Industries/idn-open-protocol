//! What the switcher keeps between runs (spec/extensions/idn-switcher.md §S.5, §S.11,
//! §S.36): the global layers, the multiview and the inputs kept active.

use idn_switcher::SwitcherConfig;
use idn_switcher::service::{Service, ServiceConfig};
use serde_json::{Value, json};
use std::time::Duration;

fn start(dir: &std::path::Path, name: &str) -> std::sync::Arc<Service> {
    Service::start(ServiceConfig {
        no_node: true,
        switcher: SwitcherConfig {
            name: name.into(),
            width: 320,
            height: 180,
            fps: (25, 1),
            mdns: Some(false),
            gpu: false,
            ..Default::default()
        },
        dir: Some(dir.to_path_buf()),
        inputs: Vec::new(),
        node: None,
        rate: Some(48_000),
        machine_rate: None,
        recordings: None,
        clips_in_process: true,
        ..Default::default()
    })
    .expect("it starts")
}

/// Whether sources the site's list doesn't have are looked for on the local network: on as it
/// comes, changed while the switcher runs, kept; null is how it was started.
#[test]
fn looking_on_the_local_network_is_switched_and_kept() {
    let dir = idn_common::testing::TempDir::new("idn-switcher-mdns-fallback");
    let svc = start(&dir, "LocalNetworkTest");
    let usual = SwitcherConfig::default().mdns_fallback;
    assert_eq!(svc.state()["mdns_fallback"], usual);
    svc.command("mdns_fallback", &json!({"on": !usual}))
        .unwrap();
    assert_eq!(svc.state()["mdns_fallback"], !usual);
    let e = svc.command("mdns_fallback", &json!({})).unwrap_err();
    assert!(e.contains("true, false or null"), "{e}");
    let e = svc
        .command("mdns_fallback", &json!({"on": "yes"}))
        .unwrap_err();
    assert!(e.contains("on"), "{e}");
    assert_eq!(svc.state()["mdns_fallback"], !usual);
    // An input that is no source on the network was found nowhere.
    svc.command("add_input", &json!({"colour": "#808080", "label": "Grey"}))
        .unwrap();
    assert!(svc.state()["inputs"][0]["found_by"].is_null());
    drop(svc);
    let svc = start(&dir, "LocalNetworkTest");
    assert_eq!(svc.state()["mdns_fallback"], !usual, "kept");
    svc.command("mdns_fallback", &json!({"on": null})).unwrap();
    assert_eq!(svc.state()["mdns_fallback"], usual);
}

#[test]
fn layers_multiview_and_kept_inputs_are_kept_between_runs() {
    let dir = idn_common::testing::TempDir::new("idn-switcher-kept");
    let svc = start(&dir, "KeptTest");
    let by_label = |st: &Value, l: &str| -> Value {
        st["inputs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["label"] == l)
            .cloned()
            .unwrap_or_else(|| panic!("no input {l}: {st}"))
    };
    for (label, colour) in [("Cam", "#808080"), ("Slate", "#202020")] {
        svc.command("add_input", &json!({"colour": colour, "label": label}))
            .unwrap();
    }
    let cam = by_label(&svc.state(), "Cam")["id"].clone();
    let made = svc
        .command("add_input", &json!({"scene": true, "label": "Cam (scene)"}))
        .unwrap();
    svc.command(
        "scene_items",
        &json!({"id": made["id"], "items": [{"source": cam}]}),
    )
    .unwrap();
    let mix = svc
        .command(
            "add_mix",
            &json!({"name": "Vertical", "width": 180, "height": 320}),
        )
        .unwrap()["id"]
        .clone();
    let st = svc.state();
    let scene = by_label(&st, "Cam (scene)");
    // The API takes no raw input on a bus.
    assert!(svc.command("program", &json!({"id": "Cam"})).is_err());
    assert!(
        svc.command("mix_program", &json!({"mix": mix, "id": "Cam"}))
            .is_err()
    );

    // Global layers, the multiview's layout and output, an input kept active: kept.
    let g = svc
        .command(
            "global_layer",
            &json!({"layer": {"source": cam, "rect": [0.7, 0.0, 0.3, 0.3], "name": "Corner"},
                "add_to_scenes": true}),
        )
        .unwrap()["id"]
        .clone();
    svc.command("keep_active", &json!({"id": "Slate", "on": true}))
        .unwrap();
    svc.command(
        "multiview_layout",
        &json!({"tiles": [
            {"kind": "program", "rect": [0.0, 0.0, 0.5, 0.5]},
            {"kind": "scene", "id": scene["id"], "rect": [0.5, 0.0, 0.5, 0.5], "label": false},
            {"kind": "mix", "id": mix, "rect": [0.0, 0.5, 0.25, 0.25]},
        ]}),
    )
    .unwrap();
    svc.command("multiview", &json!({"output": true})).unwrap();
    assert!(
        svc.command(
            "multiview_layout",
            &json!({"tiles": [{"kind": "input", "rect": [0, 0, 1, 1]}]})
        )
        .is_err()
    );
    assert!(idn_common::testing::wait_until(
        Duration::from_secs(5),
        || std::fs::read_to_string(dir.join("keep-active.json")).is_ok_and(|t| t.contains("true"))
    ));
    assert!(svc.stop(Duration::from_secs(1)), "it ended");

    let svc = start(&dir, "KeptTest2");
    let st = svc.state();
    let cam = by_label(&st, "Cam")["id"].clone();
    let scene = by_label(&st, "Cam (scene)");
    assert_eq!(st["global_layers"][0]["id"], g);
    assert_eq!(st["global_layers"][0]["source"], cam);
    assert_eq!(st["global_layers"][0]["name"], "Corner");
    let items = &scene["source"]["scene"]["items"];
    assert_eq!(items[1]["global"], g, "{items}");
    let mv = &st["multiview"];
    assert_eq!(
        (&mv["custom"], &mv["output"]),
        (&json!(true), &json!(true)),
        "{mv}"
    );
    assert_eq!(mv["tiles"].as_array().unwrap().len(), 3);
    assert_eq!(mv["tiles"][1]["id"], scene["id"]);
    assert_eq!(mv["tiles"][1]["label"], false);
    assert_eq!(mv["tiles"][2]["id"], st["mixes"][0]["id"]);
    assert!(
        idn_common::testing::wait_until(Duration::from_secs(5), || {
            by_label(&svc.state(), "Slate")["keep_active"] == true
        }),
        "kept active"
    );
    assert!(svc.stop(Duration::from_secs(1)), "it ended");
}

/// The program's settings come back at every start; what was on air doesn't, but after a
/// restart the switcher made itself, and then once. What ended too long ago for that stays
/// off air and is offered to the host, in the state and, for a next crash, in the file.
#[test]
fn the_programs_settings_come_back_and_what_was_on_air_only_after_its_own_restart() {
    let dir = idn_common::testing::TempDir::new("idn-switcher-kept-program");
    let read = |name: &str| -> Value {
        std::fs::read(dir.join(name))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or(Value::Null)
    };
    let stop = |svc: std::sync::Arc<Service>| {
        assert!(svc.stop(Duration::from_secs(1)), "it ended");
    };
    let label = |st: &Value, id: &Value| -> Value {
        st["inputs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["id"] == *id)
            .map_or(Value::Null, |i| i["label"].clone())
    };
    let svc = start(&dir, "KeptProgram");
    let cmd = |c: &str, v: Value| {
        svc.command(c, &v)
            .unwrap_or_else(|e| panic!("{c} {v}: {e}"))["id"]
            .clone()
    };
    let clip = cmd("add_input", json!({"colour": "#ff00ff", "label": "Clip"}));
    let mic = cmd("add_input", json!({"colour": "#101010", "label": "Mic"}));
    let on = cmd("add_input", json!({"scene": true, "label": "On"}));
    let next = cmd("add_input", json!({"scene": true, "label": "Next"}));
    cmd("program", json!({"id": on}));
    cmd("preview", json!({"id": next}));
    cmd(
        "stinger",
        json!({"n": 2, "input": clip, "duration": 2.0, "cut": 0.75}),
    );
    cmd(
        "transition",
        json!({"kind": "luma", "pattern": clip, "soft": 0.25, "invert": true, "duration": 3.0}),
    );
    cmd(
        "audio",
        json!({"source": {"input": mic}, "gain_db": -6.0, "delay_ms": 120, "denoise": true,
            "take_feed": true, "net_wait": "fixed", "net_wait_ms": 40, "net_safety_pct": 8}),
    );
    cmd(
        "captions",
        json!({"on": true, "clear_after": 9.0, "from": "127.0.0.1:9"}),
    );
    stop(svc);
    assert_eq!(read("on-air.json"), Value::Null, "an ordinary stop");
    let kept = &read("program.json")["audio"];
    assert_eq!(
        (&kept["net_wait"], &kept["net_wait_ms"]),
        (&json!("fixed"), &json!(40))
    );
    assert_eq!(kept["net_safety_pct"], json!(8));
    let check = |st: &Value| {
        let sting = &st["stingers"][1];
        assert_eq!(label(st, &sting["input"]), "Clip", "{sting}");
        assert_eq!(
            (&sting["duration"], &sting["cut"]),
            (&json!(2.0), &json!(0.75))
        );
        assert!(st["stingers"][0].is_null());
        let t = &st["transition"];
        assert_eq!(
            (&t["kind"], &t["duration"], &t["luma"]["soft"]),
            (&json!("luma"), &json!(3.0), &json!(0.25)),
            "{t}"
        );
        assert_eq!(label(st, &t["luma"]["pattern"]), "Clip");
        let a = &st["audio"];
        assert_eq!(label(st, &a["source"]["input"]), "Mic", "{a}");
        assert_eq!((&a["gain_db"], &a["delay_ms"]), (&json!(-6.0), &json!(120)));
        assert_eq!(
            (&a["denoise"], &a["take_feed"]),
            (&json!(true), &json!(true))
        );
        assert_eq!(
            (&a["net_wait"], &a["net_wait_ms"]),
            (&json!("fixed"), &json!(40))
        );
        assert_eq!(a["net_safety_pct"], json!(8));
        let c = &st["captions"];
        assert_eq!(
            (&c["on"], &c["clear_after"], &c["from"]),
            (&json!(true), &json!(9.0), &json!("127.0.0.1:9")),
            "{c}"
        );
    };
    let buses_of = |st: &Value, of: &Value| (label(st, &of["program"]), label(st, &of["preview"]));
    let buses = |st: &Value| buses_of(st, st);
    let svc = start(&dir, "KeptProgram2");
    let st = svc.state();
    check(&st);
    assert_eq!(buses(&st), (Value::Null, Value::Null), "black");
    stop(svc);
    // As the switcher leaves it when it restarts itself.
    let uid = |label: &str| {
        read("scenes.json")
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["label"] == label)
            .unwrap()["uid"]
            .clone()
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let leave = |at: u64| {
        let v = json!({"program": uid("On"), "preview": uid("Next"), "ftb": true, "at": at});
        std::fs::write(dir.join("on-air.json"), v.to_string()).unwrap();
    };
    leave(now);
    let svc = start(&dir, "KeptProgram3");
    let st = svc.state();
    check(&st);
    assert_eq!(buses(&st), (json!("On"), json!("Next")));
    assert_eq!(
        (&st["ftb"]["on"], &st["ftb"]["level"]),
        (&json!(true), &json!(1.0))
    );
    stop(svc);
    // Once: the start after is an ordinary one.
    assert_eq!(read("on-air.json"), Value::Null);
    let svc = start(&dir, "KeptProgram4");
    assert_eq!(buses(&svc.state()), (Value::Null, Value::Null));
    assert!(svc.state()["was_running"].is_null());
    stop(svc);
    // Long after it ended: black too, with nothing on air by itself, and offered.
    leave(now - 3600);
    let svc = start(&dir, "KeptProgram5");
    let st = svc.state();
    assert_eq!(buses(&st), (Value::Null, Value::Null));
    assert_eq!(st["ftb"]["on"], false);
    let was = &st["was_running"]["on_air"];
    assert_eq!(buses_of(&st, was), (json!("On"), json!("Next")));
    assert_eq!(was["why"], "too_long_ago");
    // The file has that alone: nothing is on air now. (The whole of it, so nothing else is in
    // it: no address either.)
    let kept = read("on-air.json");
    let (at, since) = (&kept["at"], &kept["offered"]["since"]);
    for time in [at, since] {
        let time = time.as_u64().unwrap();
        assert!((now..now + 120).contains(&time), "of this start: {kept}");
    }
    let was = json!({"program": uid("On"), "preview": uid("Next"), "ftb": true});
    let offered = json!({"was": was, "why": "too_long_ago", "ran_at": now - 3600, "since": since});
    assert_eq!(
        kept,
        json!({"v": 1, "at": at, "returns": 0, "offered": offered})
    );
    stop(svc);
    assert_eq!(read("on-air.json"), Value::Null, "an ordinary stop");
}

/// A saved setting whose input isn't here stays saved until it comes back or something else
/// is set in its place.
#[test]
fn a_program_setting_whose_input_is_missing_stays_saved() {
    let dir = idn_common::testing::TempDir::new("idn-switcher-kept-missing");
    let gone = "0000gone";
    let saved = json!({
        "transition": {"kind": "mix", "duration": 1.0},
        "stingers": [{"input": gone, "duration": 1.0, "cut": 0.5}, null, null, null, null, null,
            null, null],
        "audio": {"source": {"input": gone}, "gain_db": -3.0, "delay_ms": 0, "denoise": false,
            "take_feed": false},
        "captions": {"on": false, "clear_after": 0.0, "from": null},
    });
    std::fs::write(dir.join("program.json"), saved.to_string()).unwrap();
    let kept = || -> Value {
        serde_json::from_slice(&std::fs::read(dir.join("program.json")).unwrap()).unwrap()
    };
    let svc = start(&dir, "KeptMissing");
    let st = svc.state();
    assert!(st["stingers"][0].is_null());
    assert_eq!(st["audio"]["source"], "program");
    assert_eq!(st["audio"]["gain_db"], -3.0);
    svc.command("captions", &json!({"on": true})).unwrap();
    svc.command("audio", &json!({"source": "none"})).unwrap();
    svc.close(Duration::from_secs(1));
    let v = kept();
    assert_eq!(v["captions"]["on"], true);
    assert_eq!(v["stingers"][0]["input"], gone, "kept: {v}");
    assert_eq!(v["audio"]["source"], "none", "set since: {v}");
}

/// The memory for delayed pictures is set a part at a time, refused out of its range with what may
/// be, in force at once, and kept over a restart; 0 is as the switcher was started.
#[test]
fn the_memory_for_delays_is_set_and_kept() {
    let dir = idn_common::testing::TempDir::new("idn-switcher-kept-delay-memory");
    let svc = start(&dir, "KeptDelayMemory");
    let was = svc.state()["delay_memory"].clone();
    assert_eq!(
        (&was["whole"], &was["delay_mb"]),
        (&json!(false), &Value::Null)
    );
    let set = |svc: &Service, v: Value| svc.command("delay_memory", &v);
    set(
        &svc,
        json!({"whole": true, "held_mb": 512, "delay_mb": 256}),
    )
    .unwrap();
    set(&svc, json!({"gpu_mb": 96, "gpu_total_mb": 192})).unwrap();
    let highest = was["highest_mb"].as_u64().expect("known");
    let e = set(&svc, json!({"whole": false, "delay_mb": highest + 1})).unwrap_err();
    assert!(
        e.starts_with(&format!("delay_mb: 64 to {highest} MiB")),
        "{e}"
    );
    for bad in [
        json!({}),
        json!({"gpu_mb": 63}),
        json!({"held_mb": highest + 1}),
        json!({"gpu_mb": -1}),
        json!({"delay_mb": 100.5}),
        json!({"whole": "yes"}),
        json!({"more": 1}),
    ] {
        assert!(set(&svc, bad.clone()).is_err(), "{bad}");
    }
    let holds = |svc: &Service| {
        let m = svc.state()["delay_memory"].clone();
        assert_eq!(
            (&m["whole"], &m["delay_mb"]),
            (&json!(true), &json!(256)),
            "{m}"
        );
        assert_eq!(m["held_mb"], 512);
        let of_set = json!({"held_mb": 512, "delay_mb": 256, "gpu_mb": 96, "gpu_total_mb": 192});
        assert_eq!(m["set"], of_set);
    };
    holds(&svc);
    svc.close(Duration::from_secs(1));
    drop(svc);
    let svc = start(&dir, "KeptDelayMemory2");
    holds(&svc);
    set(
        &svc,
        json!({"held_mb": 0, "delay_mb": 0, "gpu_mb": 0, "gpu_total_mb": 0, "whole": false}),
    )
    .unwrap();
    let now = svc.state()["delay_memory"].clone();
    for k in ["whole", "held_mb", "delay_mb", "gpu_mb", "set"] {
        assert_eq!(now[k], was[k], "{k}");
    }
    svc.close(Duration::from_secs(1));
}

/// The last stage is set a part at a time, refused out of its ranges, shown in the state and
/// kept over a restart.
#[test]
fn the_last_stage_is_set_refused_out_of_range_and_kept() {
    let dir = idn_common::testing::TempDir::new("idn-switcher-kept-last-stage");
    let kept = || -> Value {
        let file = std::fs::read(dir.join("program.json")).unwrap();
        serde_json::from_slice::<Value>(&file).unwrap()["audio"]["last_stage"].clone()
    };
    let shown = |svc: &Service, want: &Value| {
        assert_eq!(&svc.state()["audio"]["last_stage"], want);
    };
    let svc = start(&dir, "KeptLastStage");
    svc.command(
        "last_stage",
        &json!({"ceiling": -3.0, "look_ahead_ms": 2.0}),
    )
    .unwrap();
    let want = json!({"on": true, "ceiling": -3.0, "look_ahead_ms": 2.0, "release": 120.0});
    shown(&svc, &want);
    for (body, why) in [
        (json!({"ceiling": 1.0}), "ceiling: -24 to 0 dBFS"),
        (json!({"look_ahead_ms": 11.0}), "look_ahead_ms: 0 to 10 ms"),
        // (The good value beside a refused one is not taken either.)
        (
            json!({"on": false, "release": 5.0}),
            "release: 10 to 2000 ms",
        ),
    ] {
        let e = svc.command("last_stage", &body).unwrap_err();
        assert_eq!(e, why, "{body}");
    }
    svc.close(Duration::from_secs(1));
    assert_eq!(kept(), want);
    // Given back at the start: a part set then goes over the saved values.
    let svc = start(&dir, "KeptLastStage2");
    svc.command("last_stage", &json!({"release": 300.0}))
        .unwrap();
    let want = json!({"on": true, "ceiling": -3.0, "look_ahead_ms": 2.0, "release": 300.0});
    shown(&svc, &want);
    svc.close(Duration::from_secs(1));
    assert_eq!(kept(), want);
}
