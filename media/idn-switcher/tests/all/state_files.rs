//! The files the switcher keeps in its folder: each one's name and content pinned, so a
//! folder or a setup saved by one version is read by the next as it was.

use idn_common::testing::{TempDir, wait_until};
use idn_switcher::SwitcherConfig;
use idn_switcher::service::{Service, ServiceConfig};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

fn start(dir: &Path) -> Arc<Service> {
    Service::start(ServiceConfig {
        no_node: true,
        switcher: SwitcherConfig {
            name: "StateFiles".into(),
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

fn cmd(svc: &Service, c: &str, v: Value) -> Value {
    svc.command(c, &v).unwrap_or_else(|e| panic!("{c}: {e}"))
}

fn file(dir: &Path, name: &str) -> Value {
    std::fs::read(dir.join(name))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or(Value::Null)
}

/// The files of a setup.
const OF_A_SETUP: [&str; 13] = [
    "sources.json",
    "global-layers.json",
    "scenes.json",
    "mixes.json",
    "multiview.json",
    "keep-active.json",
    "filters.json",
    "cameras.json",
    "audio-offsets.json",
    "input-fields.json",
    "scene-snapshots.json",
    "timers.json",
    "show.json",
];

/// Sets something of everything that is kept.
fn set_all(svc: &Service) {
    let cam = cmd(
        svc,
        "add_input",
        json!({"colour": "#000000", "label": "Cam"}),
    )["id"]
        .clone();
    let scene = cmd(svc, "add_input", json!({"scene": true, "label": "Main"}))["id"].clone();
    cmd(
        svc,
        "scene_items",
        json!({"id": scene, "items": [{"id": 1, "source": cam, "rect": [0.0, 0.0, 0.5, 0.5]}]}),
    );
    cmd(
        svc,
        "global_layer",
        json!({"layer": {"source": {"colour": "#ffffff"}, "name": "Bug",
            "rect": [0.5, 0.5, 0.25, 0.25]}, "add_to_scenes": false}),
    );
    let mix = cmd(
        svc,
        "add_mix",
        json!({"name": "Second", "width": 320, "height": 180}),
    )["id"]
        .clone();
    cmd(svc, "mix_program", json!({"mix": mix, "id": scene}));
    cmd(
        svc,
        "mix_transition",
        json!({"mix": mix, "kind": "mix", "duration": 2.0}),
    );
    cmd(
        svc,
        "multiview_layout",
        json!({"tiles": [
            {"kind": "program", "rect": [0.0, 0.0, 0.5, 0.5]},
            {"kind": "input", "id": cam, "rect": [0.5, 0.0, 0.5, 0.5]},
        ]}),
    );
    cmd(
        svc,
        "filters",
        json!({"id": cam, "filters": [{"type": "correct"}]}),
    );
    cmd(
        svc,
        "camera",
        json!({"id": cam, "control": {"visca": "udp", "address": "127.0.0.1",
            "reply_timeout_ms": 1000}}),
    );
    cmd(
        svc,
        "input_delay",
        json!({"id": cam, "picture_ms": 40, "sound_ms": 120}),
    );
    cmd(
        svc,
        "input_fields",
        json!({"id": cam, "deinterlace": "on", "order": "bottom"}),
    );
    cmd(svc, "keep_active", json!({"id": cam, "on": true}));
    cmd(
        svc,
        "scene_snapshot",
        json!({"id": scene, "desk": "FOH", "snapshot": "Open"}),
    );
    cmd(
        svc,
        "title_template",
        json!({"name": "Plain", "title": {"fields": {"a": "1"}, "layers": [
            {"type": "box", "colour": "#000000", "radius": 0.0, "rect": [0.0, 0.0, 1.0, 1.0]}]}}),
    );
    cmd(
        svc,
        "timer",
        json!({"name": "Break", "action": "set", "mode": "down", "seconds": 300}),
    );
    cmd(svc, "monitor", json!({"volume_db": -6.0, "mute": true}));
    cmd(
        svc,
        "compositor_chroma",
        json!({"setting": "422", "graphics_422": true, "hold_s": 2.0}),
    );
    cmd(
        svc,
        "compositor_mixing",
        json!({"setting": "coded", "knee": 0.75, "peak_nits": 4000.0}),
    );
    cmd(svc, "clock", json!({"follow": "own", "frame_sync": false}));
    cmd(svc, "delay_memory", json!({"whole": true, "gpu_mb": 128}));
    cmd(svc, "mdns_fallback", json!({"on": false}));
    cmd(svc, "screen", json!({"screen": "1", "output": ""}));
    cmd(
        svc,
        "show_set",
        json!({"show": {"name": "Sunday", "cues": [{"name": "One"}]}}),
    );
    cmd(svc, "show_save", json!({"name": "Sunday"}));
    cmd(
        svc,
        "destination_save",
        json!({"name": "Church", "body": {"url": "rtmp://h/live/key"}}),
    );
    cmd(svc, "format", json!({"format": "1080p60"}));
    cmd(svc, "transition", json!({"kind": "mix", "duration": 2.0}));
    cmd(
        svc,
        "audio",
        json!({"source": "program", "gain_db": -3.0, "delay_ms": 20}),
    );
    cmd(svc, "captions", json!({"on": false, "clear_after": 9.0}));
}

/// What `dir` holds after [`set_all`], by file: the ids made at random read from it.
fn expected(dir: &Path) -> BTreeMap<&'static str, Value> {
    let cam = file(dir, "sources.json")[0]["uid"].clone();
    let scene = file(dir, "scenes.json")[0]["uid"].clone();
    let destination = file(dir, "destinations.json")[0]["id"].clone();
    for id in [&cam, &scene, &destination] {
        assert!(id.as_str().is_some_and(|i| !i.is_empty()), "{id}");
    }
    let by = |uid: &Value, v: Value| json!({ (uid.as_str().unwrap()): v });
    let layer = |id: u32, name: &str, source: Value, rect: [f64; 4]| {
        json!({"id": id, "name": name, "volunteer": false, "locked": false, "fade": 0.5,
            "global": null, "source": source, "rect": rect, "crop": [0.0, 0.0, 1.0, 1.0],
            "rotation": 0.0, "opacity": 1.0, "blend": "normal", "border": 0,
            "border_colour": "#ffffff", "radius": 0.0, "key": "alpha", "visible": true,
            "volume_db": 0.0, "muted": false})
    };
    let show = json!({"name": "Sunday", "source": "", "cues": [
        {"name": "One", "notes": "", "kind": "item", "length": null, "follow": null,
            "actions": []}]});
    let nothing = Value::Null;
    BTreeMap::from([
        (
            "sources.json",
            json!([{"uid": cam, "label": "Cam", "colour": "#000000"}]),
        ),
        (
            "scenes.json",
            json!([{"uid": scene, "label": "Main",
                "items": [layer(1, "", json!({"input": cam}), [0.0, 0.0, 0.5, 0.5])]}]),
        ),
        (
            "global-layers.json",
            json!([layer(
                1,
                "Bug",
                json!({"colour": "#ffffff"}),
                [0.5, 0.5, 0.25, 0.25]
            )]),
        ),
        (
            "mixes.json",
            json!([{"name": "Second", "width": 320, "height": 180, "follow": false,
                "program": scene, "preview": null, "kind": "mix", "duration": 2.0,
                "soft": null, "luma": null}]),
        ),
        (
            "multiview.json",
            json!({"output": false, "tiles": [
                {"kind": "program", "id": null, "rect": [0.0, 0.0, 0.5, 0.5],
                    "label": true, "tally": true},
                {"kind": "input", "id": cam, "rect": [0.5, 0.0, 0.5, 0.5],
                    "label": true, "tally": true}]}),
        ),
        ("keep-active.json", by(&cam, json!(true))),
        (
            "cameras.json",
            by(
                &cam,
                json!({"visca": "udp", "address": "127.0.0.1", "reply_timeout_ms": 1000}),
            ),
        ),
        (
            "audio-offsets.json",
            by(&cam, json!({"picture_ms": 40, "sound_ms": 120})),
        ),
        (
            "input-fields.json",
            by(&cam, json!({"deinterlace": "on", "order": "bottom"})),
        ),
        (
            "scene-snapshots.json",
            by(&scene, json!({"desk": "FOH", "snapshot": "Open"})),
        ),
        (
            "timers.json",
            json!([{"name": "Break", "mode": {"down": 300.0}}]),
        ),
        ("show.json", show.clone()),
        ("shows.json", json!({ "Sunday": show })),
        (
            "templates.json",
            json!({"Plain": {"fields": {"a": "1"}, "data": null, "layers": [
                {"type": "box", "colour": "#000000", "radius": 0.0,
                    "rect": [0.0, 0.0, 1.0, 1.0], "visible": true}]}}),
        ),
        (
            "monitor.json",
            json!({"preview": false, "volume_db": -6.0, "mute": true, "card": null}),
        ),
        (
            "chroma.json",
            json!({"setting": "422", "graphics_422": true, "hold_s": 2.0}),
        ),
        (
            "mixing.json",
            json!({"setting": "coded", "knee": 0.75, "peak_nits": 4000.0}),
        ),
        ("clock.json", json!({"follow": "own", "frame_sync": false})),
        (
            "delay-memory.json",
            json!({"whole": true, "held_mb": null, "delay_mb": null, "gpu_mb": 128,
                   "gpu_total_mb": null}),
        ),
        ("network.json", json!({"mdns_fallback": false})),
        ("screens.json", json!([])),
        (
            "destinations.json",
            json!([{"id": destination, "name": "Church", "body": {"url": "rtmp://h/live/key"}}]),
        ),
        ("format.json", json!({"format": "1080p60"})),
        (
            "program.json",
            json!({"transition": {"kind": "mix", "duration": 2.0},
                "stingers": [nothing, nothing, nothing, nothing, nothing, nothing, nothing,
                    nothing],
                "audio": {"source": "program", "gain_db": -3.0, "delay_ms": 20,
                    "denoise": false, "take_feed": false},
                "captions": {"on": false, "clear_after": 9.0, "from": null}}),
        ),
    ])
}

/// Whether `dir` comes to hold just `want` (the settings' threads save a moment after).
fn assert_kept(dir: &Path, want: &BTreeMap<&'static str, Value>, when: &str) {
    for (name, v) in want {
        assert!(
            wait_until(Duration::from_secs(12), || file(dir, name) == *v),
            "{when}: {name}: {} not {v}",
            file(dir, name)
        );
    }
}

/// Every file's name and content, a setup's too; and a folder saved so is read, saved and
/// its setup loaded without a change to any of them.
#[test]
fn each_file_is_as_it_always_was() {
    let dir = TempDir::new("idn-switcher-state-files");
    let svc = start(&dir);
    set_all(&svc);
    // (The filters as the state shows them: every setting of theirs, by the filter's kind.)
    let inputs = svc.state()["inputs"].clone();
    let filters = inputs[0]["filters"].clone();
    assert_eq!(filters[0]["type"], "correct", "{inputs}");
    assert!(wait_until(Duration::from_secs(12), || {
        !file(&dir, "filters.json").is_null() && !file(&dir, "scene-snapshots.json").is_null()
    }));
    let mut want = expected(&dir);
    let cam = want["sources.json"][0]["uid"].as_str().unwrap().to_owned();
    want.insert("filters.json", json!({ cam: filters }));
    // (The program's settings and the mixes' buses are saved by their threads.)
    assert_kept(&dir, &want, "set");
    // The destinations are laid out for people.
    let text = std::fs::read_to_string(dir.join("destinations.json")).unwrap();
    assert!(text.starts_with("[\n"), "{text}");
    cmd(&svc, "setup_save", json!({"name": "Kept"}));
    let files: serde_json::Map<String, Value> = OF_A_SETUP
        .iter()
        .map(|f| ((*f).to_owned(), want[f].clone()))
        .collect();
    let setup = json!({"name": "Kept", "files": files,
        "transition": want["program.json"]["transition"],
        "stingers": want["program.json"]["stingers"]});
    assert_eq!(file(&dir, "setups/Kept.json"), setup);
    let current = || std::fs::read_to_string(dir.join("setup-current.txt")).unwrap();
    assert_eq!(current(), "Kept");
    #[cfg(unix)]
    for f in [
        "sources.json",
        "scenes.json",
        "global-layers.json",
        "templates.json",
        "show.json",
        "shows.json",
        "destinations.json",
        "program.json",
        "setups/Kept.json",
    ] {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(dir.join(f)).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "{f}");
    }
    assert!(svc.stop(Duration::from_secs(1)), "it ended");
    assert_kept(&dir, &want, "stopped");

    // The same folder at the next start, everything saved again.
    let svc = start(&dir);
    let st = svc.state();
    assert_eq!(st["setups"], json!({"list": ["Kept"], "current": "Kept"}));
    assert_eq!(st["format_next"], "1080p60");
    assert_eq!(st["mdns_fallback"], false);
    assert_eq!(st["destinations"][0]["name"], "Church");
    assert_eq!(st["show"]["saved"], json!(["Sunday"]));
    cmd(&svc, "monitor", json!({}));
    cmd(&svc, "clock", json!({"frame_sync": false}));
    cmd(&svc, "delay_memory", json!({"whole": true}));
    cmd(&svc, "compositor_chroma", json!({}));
    cmd(&svc, "compositor_mixing", json!({}));
    assert_kept(&dir, &want, "started again");
    cmd(&svc, "setup_load", json!({"name": "Kept"}));
    assert_kept(&dir, &want, "its setup loaded");
    assert_eq!(file(&dir, "setups/Kept.json"), setup);
    assert_eq!(current(), "Kept");
    assert!(svc.stop(Duration::from_secs(1)), "it ended");
    assert_kept(&dir, &want, "stopped again");
}
