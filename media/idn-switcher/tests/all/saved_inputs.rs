//! What the switcher saves of its inputs (spec/extensions/idn-switcher.md §S.28): each
//! known by an id of its own, so inputs of one label or one source stay apart; settings
//! that can't be given back kept; addresses' secrets in its private files only.

use idn_common::testing::{TempDir, wait_until};
use idn_switcher::SwitcherConfig;
use idn_switcher::service::{Service, ServiceConfig};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

fn start(dir: &Path, inputs: &[&str]) -> Arc<Service> {
    Service::start(ServiceConfig {
        no_node: true,
        switcher: SwitcherConfig {
            name: "SavedInputs".into(),
            width: 320,
            height: 180,
            fps: (25, 1),
            mdns: Some(false),
            gpu: false,
            ..Default::default()
        },
        dir: Some(dir.to_path_buf()),
        inputs: inputs.iter().map(|s| (*s).to_owned()).collect(),
        node: None,
        rate: Some(48_000),
        machine_rate: None,
        recordings: None,
        clips_in_process: true,
        ..Default::default()
    })
    .expect("it starts")
}

fn stop(svc: Arc<Service>) {
    assert!(svc.stop(Duration::from_secs(1)), "it ended");
}

fn cmd(svc: &Service, c: &str, v: Value) -> Value {
    svc.command(c, &v).unwrap_or_else(|e| panic!("{c}: {e}"))
}

fn inputs(svc: &Service) -> Vec<Value> {
    svc.state()["inputs"].as_array().cloned().unwrap()
}

fn input(svc: &Service, id: &Value) -> Value {
    inputs(svc)
        .into_iter()
        .find(|i| i["id"] == *id)
        .unwrap_or_else(|| panic!("no input {id}"))
}

fn file(dir: &Path, name: &str) -> Value {
    std::fs::read(dir.join(name))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or(Value::Null)
}

/// Whether `shown` is the colour `asked` (a colour is kept as luma and chroma, so its
/// hex text may come back one step off in a channel).
fn near(shown: &Value, asked: &str) -> bool {
    let rgb = |s: &str| {
        (s.len() == 7)
            .then(|| u32::from_str_radix(&s[1..], 16).ok())
            .flatten()
            .map(|v| {
                [
                    (v >> 16) as i32 & 255,
                    (v >> 8) as i32 & 255,
                    v as i32 & 255,
                ]
            })
    };
    match (shown.as_str().and_then(rgb), rgb(asked)) {
        (Some(a), Some(b)) => a.iter().zip(b).all(|(x, y)| (x - y).abs() <= 2),
        _ => false,
    }
}

/// Whether `ok` comes to hold (the settings' threads save and give back a moment after).
fn soon(ok: impl FnMut() -> bool) -> bool {
    wait_until(Duration::from_secs(12), ok)
}

/// A stream input's channel count is shown, saved with it when it isn't the usual two, and
/// had again after a restart; one out of range is refused and adds nothing.
#[test]
fn a_streams_channels_are_kept() {
    let dir = TempDir::new("idn-switcher-stream-channels");
    let svc = start(&dir, &[]);
    // (Nobody answers at port 9.)
    let url = "http://127.0.0.1:9/live.m3u8";
    let add = |v: Value| cmd(&svc, "add_input", v)["id"].clone();
    let two = add(json!({"stream": url, "label": "Two"}));
    let six = add(json!({"stream": url, "label": "Six", "channels": 6, "downmix": false}));
    let mixed = |svc: &Service, id: &Value| {
        svc.state()["media"][id.to_string()]["stream"]["downmix"].clone()
    };
    assert_eq!(
        (mixed(&svc, &two), mixed(&svc, &six)),
        (json!(true), json!(false))
    );
    let shown = |svc: &Service, id: &Value| {
        svc.state()["media"][id.to_string()]["stream"]["channels"].clone()
    };
    assert_eq!(shown(&svc, &two), 2);
    assert_eq!(shown(&svc, &six), 6);
    for bad in [json!(0), json!(9), json!("6"), json!(2.5)] {
        let e = svc
            .command("add_input", &json!({"stream": url, "channels": bad}))
            .unwrap_err();
        assert!(e.contains("channels: "), "{bad}: {e}");
    }
    let e = svc
        .command("add_input", &json!({"stream": url, "downmix": 1}))
        .unwrap_err();
    assert!(e.contains("downmix: "), "{e}");
    assert_eq!(inputs(&svc).len(), 2);
    let saved = file(&dir, "sources.json");
    assert_eq!(saved[0]["channels"], Value::Null, "{saved}");
    assert_eq!(saved[0]["downmix"], Value::Null, "{saved}");
    assert_eq!(saved[1]["channels"], 6, "{saved}");
    assert_eq!(saved[1]["downmix"], false, "{saved}");
    stop(svc);
    let svc = start(&dir, &[]);
    let six = || {
        inputs(&svc)
            .into_iter()
            .find(|i| i["label"] == "Six")
            .map(|i| (shown(&svc, &i["id"]), mixed(&svc, &i["id"])))
    };
    assert!(
        soon(|| six() == Some((json!(6), json!(false)))),
        "{:?}",
        inputs(&svc)
    );
    stop(svc);
}

/// The two inputs labelled "Cam" and the two scenes labelled "Scene", as they should be:
/// the red one filtered, the blue one delayed, each scene showing its own.
fn check_twins(svc: &Service) {
    let given_back = || {
        let all = inputs(svc);
        let of = |colour: &str| {
            all.iter()
                .find(|i| near(&i["source"]["colour"], colour))
                .cloned()
                .unwrap_or_else(|| panic!("no {colour}: {all:?}"))
        };
        let (red, blue) = (of("#ff0000"), of("#0000ff"));
        red["filters"][0]["type"] == "correct"
            && red["delay"]["sound_ms"] == 0
            && blue["filters"] == json!([])
            && blue["delay"]["sound_ms"] == 120
    };
    assert!(soon(given_back), "{:?}", inputs(svc));
    let all = inputs(svc);
    assert_eq!(all.len(), 4, "{all:?}");
    let shown: Vec<Value> = all
        .iter()
        .filter(|i| i["source"]["scene"].is_object())
        .map(|s| {
            assert_eq!(s["label"], "Scene");
            let source = &s["source"]["scene"]["items"][0]["source"];
            let cam = all.iter().find(|i| i["id"] == *source).unwrap();
            assert_eq!(cam["label"], "Cam");
            cam["source"]["colour"].clone()
        })
        .collect();
    assert!(
        shown.len() == 2 && near(&shown[0], "#ff0000") && near(&shown[1], "#0000ff"),
        "{shown:?}"
    );
    // The second scene, on the mix and in the multiview.
    let st = svc.state();
    let second = all
        .iter()
        .rfind(|i| i["source"]["scene"].is_object())
        .unwrap();
    assert_eq!(st["mixes"][0]["program"], second["id"]);
    assert_eq!(st["multiview"]["tiles"][0]["id"], second["id"]);
    let blue = all
        .iter()
        .find(|i| near(&i["source"]["colour"], "#0000ff"))
        .unwrap();
    assert_eq!(st["global_layers"][0]["source"], blue["id"]);
}

#[test]
fn inputs_of_one_label_stay_apart() {
    let dir = TempDir::new("idn-switcher-twins");
    let svc = start(&dir, &[]);
    let add = |v: Value| cmd(&svc, "add_input", v)["id"].clone();
    let red = add(json!({"colour": "#ff0000", "label": "Cam"}));
    let blue = add(json!({"colour": "#0000ff", "label": "Cam"}));
    let scenes = [&red, &blue].map(|cam| {
        let scene = add(json!({"scene": true, "label": "Scene"}));
        cmd(
            &svc,
            "scene_items",
            json!({"id": scene, "items": [{"source": cam}]}),
        );
        scene
    });
    cmd(
        &svc,
        "filters",
        json!({"id": red, "filters": [{"type": "correct", "brightness": 0.1}]}),
    );
    cmd(&svc, "input_delay", json!({"id": blue, "sound_ms": 120}));
    cmd(
        &svc,
        "global_layer",
        json!({"layer": {"source": blue, "rect": [0.7, 0.0, 0.3, 0.3], "name": "Corner"}}),
    );
    let mix = cmd(
        &svc,
        "add_mix",
        json!({"name": "Tall", "width": 180, "height": 320}),
    )["id"]
        .clone();
    cmd(
        &svc,
        "mix_program",
        json!({"mix": mix, "id": scenes[1].clone()}),
    );
    cmd(
        &svc,
        "multiview_layout",
        json!({"tiles": [{"kind": "scene", "id": scenes[1].clone(), "rect": [0.0, 0.0, 1.0, 1.0]}]}),
    );
    check_twins(&svc);
    // No client sees what the files know them by.
    let uid = file(&dir, "sources.json")[0]["uid"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(!svc.state().to_string().contains(&uid));
    assert!(soon(|| file(&dir, "filters.json")
        .as_object()
        .map(|m| m.len())
        == Some(1)
        && file(&dir, "audio-offsets.json")
            .as_object()
            .map(|m| m.len())
            == Some(1)
        && file(&dir, "mixes.json")[0]["program"].is_string()));
    cmd(&svc, "setup_save", json!({"name": "Twins"}));
    // The one removed and brought back is the one it was, with its filters.
    cmd(&svc, "remove_input", json!({"id": red}));
    cmd(&svc, "undo", json!({}));
    assert!(soon(|| inputs(&svc).iter().any(|i| {
        near(&i["source"]["colour"], "#ff0000") && i["filters"][0]["type"] == "correct"
    })));
    cmd(&svc, "setup_load", json!({"name": "Twins"}));
    check_twins(&svc);
    stop(svc);

    let svc = start(&dir, &[]);
    check_twins(&svc);
    // One gone for good: what was kept for it goes at the next start, the other's stays.
    let red = inputs(&svc)
        .into_iter()
        .find(|i| near(&i["source"]["colour"], "#ff0000"))
        .unwrap();
    cmd(&svc, "remove_input", json!({"id": red["id"]}));
    stop(svc);
    let svc = start(&dir, &[]);
    assert_eq!(file(&dir, "filters.json"), json!({}));
    assert_eq!(
        file(&dir, "audio-offsets.json").as_object().unwrap().len(),
        1
    );
    stop(svc);
}

#[test]
fn inputs_of_one_source_are_all_kept() {
    const CAM: &str = "NOWHERE (Cam)";
    let labels = |svc: &Service| -> Vec<String> {
        inputs(svc)
            .iter()
            .map(|i| {
                assert_eq!(i["source"]["network"], CAM);
                i["label"].as_str().unwrap().to_owned()
            })
            .collect()
    };
    let dir = TempDir::new("idn-switcher-one-source");
    let svc = start(&dir, &[]);
    for label in ["Wide", "Tight"] {
        cmd(&svc, "add_input", json!({"network": CAM, "label": label}));
    }
    cmd(&svc, "setup_save", json!({"name": "Both"}));
    let tight = inputs(&svc)[1]["id"].clone();
    // Removed and brought back, by undo and by a setup.
    cmd(&svc, "remove_input", json!({"id": tight}));
    cmd(&svc, "undo", json!({}));
    assert_eq!(labels(&svc), ["Wide", "Tight"]);
    cmd(
        &svc,
        "remove_input",
        json!({"id": inputs(&svc)[1]["id"].clone()}),
    );
    cmd(&svc, "setup_load", json!({"name": "Both"}));
    assert_eq!(labels(&svc), ["Wide", "Tight"]);
    stop(svc);
    let svc = start(&dir, &[]);
    assert_eq!(labels(&svc), ["Wide", "Tight"]);
    stop(svc);
    // Given at the start too: it is the first of them, not a third.
    let svc = start(&dir, &[CAM]);
    assert_eq!(labels(&svc), ["Wide", "Tight"]);
    stop(svc);
}

/// A source given at the start keeps its settings from one start to the next, whether or
/// not the inputs were saved in between.
#[test]
fn a_source_given_at_the_start_keeps_its_settings() {
    const CAM: &str = "NOWHERE (Cam)";
    let dir = TempDir::new("idn-switcher-given");
    let svc = start(&dir, &[CAM]);
    let id = inputs(&svc)[0]["id"].clone();
    cmd(&svc, "input_delay", json!({"id": id, "picture_ms": 80}));
    assert!(soon(|| file(&dir, "audio-offsets.json").is_object()));
    stop(svc);
    let svc = start(&dir, &[CAM]);
    assert!(soon(|| inputs(&svc)[0]["delay"]["picture_ms"] == 80));
    assert_eq!(inputs(&svc).len(), 1);
    stop(svc);
}

#[test]
fn a_filter_whose_file_is_not_there_is_kept() {
    let dir = TempDir::new("idn-switcher-lut-away");
    let svc = start(&dir, &[]);
    let (lut, away) = (dir.join("files/look.cube"), dir.join("look.away"));
    let mut cube = String::from("LUT_3D_SIZE 2\n");
    for n in 0..8 {
        cube += &format!("{} {} {}\n", n & 1, (n >> 1) & 1, n >> 2);
    }
    std::fs::write(&lut, cube).unwrap();
    let id = cmd(
        &svc,
        "add_input",
        json!({"colour": "#808080", "label": "Cam"}),
    )["id"]
        .clone();
    cmd(
        &svc,
        "filters",
        json!({"id": id, "filters": [{"type": "lut", "file": "look.cube"}, {"type": "sharpen", "amount": 0.5}]}),
    );
    let kept = || {
        let f = file(&dir, "filters.json");
        f.as_object().is_some_and(|m| {
            m.values()
                .any(|v| v[0]["type"] == "lut" && v[1]["type"] == "sharpen")
        })
    };
    assert!(soon(kept));
    stop(svc);

    // Not there at the start: said, and still kept after more looks than one.
    std::fs::rename(&lut, &away).unwrap();
    let svc = start(&dir, &[]);
    let problem = |svc: &Service| {
        svc.state()["problems"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["problem"] == "setting_not_restored")
            .cloned()
    };
    assert!(soon(|| problem(&svc).is_some()), "no problem said");
    let p = problem(&svc).unwrap();
    assert_eq!(
        (&p["label"], &p["setting"]),
        (&json!("Cam"), &json!("filters")),
        "{p}"
    );
    cmd(
        &svc,
        "add_input",
        json!({"colour": "#000000", "label": "Other"}),
    );
    std::thread::sleep(Duration::from_secs(6));
    assert!(kept(), "{}", file(&dir, "filters.json"));
    // There again: given back, nothing wrong any more.
    std::fs::rename(&away, &lut).unwrap();
    let id = inputs(&svc)[0]["id"].clone();
    assert!(
        soon(|| input(&svc, &id)["filters"][0]["type"] == "lut"),
        "{:?}",
        problem(&svc)
    );
    assert!(soon(|| problem(&svc).is_none()));
    stop(svc);

    // Not there, and its filters cleared by a command: that is what stays.
    std::fs::rename(&lut, &away).unwrap();
    let svc = start(&dir, &[]);
    assert!(soon(|| problem(&svc).is_some()), "no problem said");
    let id = inputs(&svc)[0]["id"].clone();
    cmd(&svc, "filters", json!({"id": id, "filters": []}));
    assert!(problem(&svc).is_none());
    assert!(soon(|| file(&dir, "filters.json") == json!({})));
    std::fs::rename(&away, &lut).unwrap();
    std::thread::sleep(Duration::from_secs(6));
    assert_eq!(input(&svc, &id)["filters"], json!([]));
    stop(svc);
}

/// The file's mode is this account's only.
#[cfg(unix)]
fn assert_private(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "{}: {mode:o}", path.display());
}

#[test]
fn secrets_are_kept_but_never_shown() {
    let dir = TempDir::new("idn-switcher-secrets");
    let svc = start(&dir, &[]);
    // (An address nobody answers at: its error is in the state too.)
    let from = "http://cam:hunter2@127.0.0.1:9/names.csv?token=tok-abc";
    let shown = "http://cam:***@127.0.0.1:9/names.csv?token=***";
    let secret = |text: &str| text.contains("hunter2") || text.contains("tok-abc");
    let title = json!({"layers": [{"type": "text", "text": "{Name}"}], "data": {"from": from}});
    let id = cmd(&svc, "add_input", json!({"title": title, "label": "Names"}))["id"].clone();
    let slides = cmd(
        &svc,
        "add_input",
        json!({"slideshow": {"pictures": ["http://cam:hunter2@127.0.0.1:9/a.png"]}, "label": "Slides"}),
    )["id"]
        .clone();
    cmd(
        &svc,
        "title_template",
        json!({"name": "Names", "title": title}),
    );
    assert!(soon(|| input(&svc, &id)["data"]["error"].is_string()));
    let st = svc.state();
    assert!(!secret(&st.to_string()), "{st}");
    assert!(!secret(&svc.switcher().state().to_string()));
    assert_eq!(input(&svc, &id)["source"]["title"]["data"]["from"], shown);
    assert_eq!(
        input(&svc, &slides)["source"]["slideshow"]["pictures"][0],
        "http://cam:***@127.0.0.1:9/a.png"
    );
    let templates = svc.handle(idn_web::Request {
        method: "GET".into(),
        path: "/api/v1/title_templates".into(),
        query: String::new(),
        headers: Default::default(),
        body: Vec::new(),
        peer: [127, 0, 0, 1].into(),
        tls: false,
    });
    assert!(!secret(&String::from_utf8_lossy(&templates.body)));
    // An error about an address quotes no more of it.
    for file in [
        "gopher://cam:hunter2@127.0.0.1/x",
        "gopher://127.0.0.1/x?token=tok-abc",
    ] {
        let e = svc
            .command("add_input", &json!({"slideshow": {"pictures": [file]}}))
            .unwrap_err();
        assert!(!secret(&e), "{e}");
    }
    // The title as the state shows it, sent back with another text: its address whole.
    let kept = || file(&dir, "sources.json")[0]["title"].clone();
    let mut edit = input(&svc, &id)["source"]["title"].clone();
    edit["layers"][0]["text"] = json!("{Name}!");
    edit["id"] = id.clone();
    cmd(&svc, "title", edit);
    assert_eq!(kept()["layers"][0]["text"], "{Name}!");
    assert_eq!(kept()["data"]["from"], from);
    cmd(&svc, "undo", json!({}));
    assert_eq!(kept()["layers"][0]["text"], "{Name}");
    assert_eq!(kept()["data"]["from"], from);
    // Removed and brought back, and through a setup: whole too.
    cmd(&svc, "remove_input", json!({"id": id}));
    cmd(&svc, "undo", json!({}));
    cmd(&svc, "setup_save", json!({"name": "Private"}));
    cmd(&svc, "setup_load", json!({"name": "Private"}));
    let saved = file(&dir, "sources.json").to_string();
    assert!(saved.contains(from), "{saved}");
    assert!(!secret(&svc.state().to_string()));
    #[cfg(unix)]
    for f in [
        "sources.json",
        "templates.json",
        "scenes.json",
        "setups/Private.json",
    ] {
        assert_private(&dir.join(f));
    }
    stop(svc);
    let svc = start(&dir, &[]);
    assert!(file(&dir, "sources.json").to_string().contains(from));
    assert!(!secret(&svc.state().to_string()));
    assert!(
        inputs(&svc)
            .iter()
            .any(|i| i["source"]["title"]["data"]["from"] == shown)
    );
    stop(svc);
}

/// A file played from an address with a login and a key: neither in its label, its path
/// nor anything else shown; kept whole.
#[cfg(feature = "ffmpeg")]
#[test]
fn a_played_addresss_secrets_are_not_shown() {
    use std::io::{Read, Write};
    // Ten seconds of silence, 8 kHz mono 16-bit.
    let data = 160_000u32;
    let mut wav = Vec::new();
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    for v in [1u16, 1] {
        wav.extend_from_slice(&v.to_le_bytes());
    }
    for v in [8000u32, 16_000] {
        wav.extend_from_slice(&v.to_le_bytes());
    }
    for v in [2u16, 16] {
        wav.extend_from_slice(&v.to_le_bytes());
    }
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data.to_le_bytes());
    wav.resize(wav.len() + data as usize, 0);
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for c in l.incoming().flatten() {
            let (mut c, wav) = (c, wav.clone());
            std::thread::spawn(move || {
                let _ = c.read(&mut [0u8; 4096]);
                let _ = write!(
                    c,
                    "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    wav.len()
                );
                let _ = c.write_all(&wav);
            });
        }
    });
    let dir = TempDir::new("idn-switcher-played-secret");
    let svc = start(&dir, &[]);
    let url = format!("http://cam:hunter2@127.0.0.1:{port}/tone.wav?token=tok-abc");
    let id = cmd(&svc, "add_input", json!({"file": url}))["id"].clone();
    let st = svc.state();
    assert_eq!(
        st["media"][id.to_string()]["path"],
        format!("http://cam:***@127.0.0.1:{port}/tone.wav?token=***")
    );
    assert_eq!(input(&svc, &id)["label"], "127.0.0.1 tone.wav");
    let text = st.to_string();
    assert!(
        !text.contains("hunter2") && !text.contains("tok-abc"),
        "{text}"
    );
    assert_eq!(file(&dir, "sources.json")[0]["file"], json!(url));
    stop(svc);
}

/// A show's cues hold addresses too: shown without their passwords and stream keys, kept
/// whole, and whole again when a show or a cue read from the state is sent back, each cue
/// with its own key (two keys of one server are shown alike).
#[test]
fn a_shows_addresses_are_shown_without_their_keys_and_kept_whole() {
    let dir = TempDir::new("idn-switcher-show-keys");
    let svc = start(&dir, &[]);
    let live = |name: &str, key: &str| {
        json!({"name": name, "actions": [{"do": "switcher", "command": "stream_add", "body": {
            "url": format!("rtmp://a.example/live/{key}"),
            "backup": format!("rtmp://b.example/live/{key}-backup"),
        }}]})
    };
    let web = json!({"name": "Lights", "actions": [
        {"do": "http", "method": "GET", "url": "https://me:hunter2@h.example/go?token=abc"}
    ]});
    let show = json!({"name": "Sunday", "cues": [live("One", "KEY1"), live("Two", "KEY2"), web]});
    cmd(&svc, "show_set", json!({"show": show}));
    let secrets = ["KEY1", "KEY2", "hunter2", "abc"];
    let shown = || {
        let v = svc.state()["show"].clone();
        for s in secrets {
            assert!(!v.to_string().contains(s), "{s} in {v}");
        }
        v["show"].clone()
    };
    // (Name, address, backup) of each cue as kept.
    let kept = || -> Vec<(String, String, String)> {
        let text = |v: &Value| v.as_str().unwrap_or_default().to_owned();
        file(&dir, "show.json")["cues"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| {
                let a = &c["actions"][0];
                let at = if a["do"] == "http" { a } else { &a["body"] };
                (text(&c["name"]), text(&at["url"]), text(&at["backup"]))
            })
            .collect()
    };
    let whole = |name: &str, key: &str| {
        (
            name.to_owned(),
            format!("rtmp://a.example/live/{key}"),
            format!("rtmp://b.example/live/{key}-backup"),
        )
    };
    let lights = (
        "Lights".to_owned(),
        "https://me:hunter2@h.example/go?token=abc".to_owned(),
        String::new(),
    );
    let read = shown();
    let body = &read["cues"][0]["actions"][0]["body"];
    assert_eq!(body["url"], "rtmp://a.example/live/***");
    assert_eq!(body["backup"], "rtmp://b.example/live/***");
    assert_eq!(
        read["cues"][2]["actions"][0]["url"],
        "https://me:***@h.example/go?token=***"
    );
    // Sent back in another order, one cue changed: each keeps its own key.
    let mut back = read.clone();
    back["cues"].as_array_mut().unwrap().reverse();
    back["cues"][1]["notes"] = json!("after the sermon");
    cmd(&svc, "show_set", json!({"show": back}));
    assert_eq!(
        kept(),
        [lights.clone(), whole("Two", "KEY2"), whole("One", "KEY1")]
    );
    // One cue renamed as a whole, and a copy of another added.
    let read = shown();
    let mut cue = read["cues"][1].clone();
    cue["name"] = json!("Second");
    cmd(&svc, "cue_update", json!({"n": 2, "cue": cue}));
    cmd(&svc, "cue_add", json!({"cue": read["cues"][0], "at": 1}));
    assert_eq!(
        kept(),
        [
            lights.clone(),
            lights,
            whole("Second", "KEY2"),
            whole("One", "KEY1")
        ]
    );
    shown();
    stop(svc);
}

/// Every log line of this process, once `keep_log` is installed.
static LOG: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

fn keep_log(line: &str) {
    LOG.lock().unwrap().push(line.to_owned());
}

/// `address_whole` as `who`, by the API: the status and the answer.
fn ask(svc: &Arc<Service>, who: Option<idn_web::Via>, body: &Value) -> (&'static str, Value) {
    let r = idn_web::Request {
        method: "POST".into(),
        path: "/api/v1/address_whole".into(),
        query: String::new(),
        headers: [("x-idn-switcher".to_owned(), "1".to_owned())].into(),
        body: body.to_string().into_bytes(),
        peer: [127, 0, 0, 1].into(),
        tls: false,
    };
    let mut caller = idn_web::Who::local(&r);
    if let Some(via) = who {
        caller.via = via;
        caller.user = "bob".into();
    }
    let r = svc.handle_as(r, caller);
    (r.status, serde_json::from_slice(&r.body).unwrap())
}

/// An administrator is answered the whole address of every kind of place the state masks
/// one in; anyone else is refused; the state stays masked, and neither the log nor the
/// audit has an address's secret, only that one was asked for and by whom.
#[test]
fn a_masked_address_is_answered_whole_to_an_administrator_only() {
    use idn_web::Via;
    idn_open_protocol::log::set_logger(keep_log);
    let dir = TempDir::new("idn-switcher-address-whole");
    let svc = start(&dir, &[]);
    // (Every secret here has "hush" in it. Nobody answers at port 9.)
    let http = |n: &str| format!("http://cam:hush-{n}@127.0.0.1:9/{n}");
    let rtmp = |n: &str| format!("rtmp://127.0.0.1:9/app/hush-{n}");
    let title = |n: &str| {
        json!({"layers": [{"type": "text", "text": "{Name}"}],
            "data": {"from": format!("{}.csv", http(n))}})
    };
    let mut wanted: Vec<(Value, String)> = Vec::new();
    // Inputs: by id, by label, one address alone or one of several.
    let add = |v: Value| cmd(&svc, "add_input", v)["id"].clone();
    let stream = add(json!({"stream": rtmp("listener"), "label": "Encoder"}));
    wanted.push((json!({"input": stream}), rtmp("listener")));
    wanted.push((
        json!({"input": "Encoder", "at": "/media/stream/url"}),
        rtmp("listener"),
    ));
    let names = add(json!({"title": title("names"), "label": "Names"}));
    wanted.push((
        json!({"input": names, "at": "/source/title/data/from"}),
        format!("{}.csv", http("names")),
    ));
    let slides = add(json!({"label": "Slides", "slideshow": {"pictures": [
        format!("{}.png", http("a")), format!("{}.png", http("b")),
    ]}}));
    wanted.push((
        json!({"input": slides, "at": "/source/slideshow/pictures/1"}),
        format!("{}.png", http("b")),
    ));
    // A list's items, as played.
    #[cfg(feature = "ffmpeg")]
    {
        let list = add(json!({"label": "List", "list": {"items": [
            format!("{}.mp4", http("one")), {"path": format!("{}.mp4", http("two")), "seconds": 3},
        ]}}));
        wanted.push((
            json!({"input": list, "at": "/media/list/items/1/path"}),
            format!("{}.mp4", http("two")),
        ));
    }
    // A template, a saved destination, the show's cues.
    cmd(
        &svc,
        "title_template",
        json!({"name": "Third", "title": title("third")}),
    );
    wanted.push((
        json!({"template": "Third"}),
        format!("{}.csv", http("third")),
    ));
    let body = json!({"url": rtmp("live"), "backup": rtmp("backup")});
    let saved = cmd(
        &svc,
        "destination_save",
        json!({"name": "Live", "body": body}),
    )["id"]
        .clone();
    wanted.push((json!({"destination": saved, "at": "/url"}), rtmp("live")));
    wanted.push((
        json!({"destination": saved, "at": "/backup"}),
        rtmp("backup"),
    ));
    cmd(
        &svc,
        "show_set",
        json!({"show": {"name": "Sunday", "cues": [
            {"name": "Welcome", "actions": []},
            {"name": "Live", "actions": [
                {"do": "switcher", "command": "stream_add", "body": {"url": rtmp("cue")}},
                {"do": "http", "method": "GET", "url": http("web")},
            ]},
        ]}}),
    );
    wanted.push((json!({"cue": 2, "at": "/actions/0/body/url"}), rtmp("cue")));
    wanted.push((json!({"cue": 2, "at": "/actions/1/url"}), http("web")));
    // A running stream and its backup.
    #[cfg(feature = "ffmpeg")]
    {
        let r = cmd(
            &svc,
            "stream_add",
            json!({"url": rtmp("sent"), "backup": rtmp("sent-too")}),
        );
        wanted.push((json!({"stream": r["id"]}), rtmp("sent")));
        wanted.push((json!({"stream": r["backup"]}), rtmp("sent-too")));
    }
    let masked = || {
        let st = svc.state().to_string();
        assert!(!st.contains("hush"), "{st}");
    };
    masked();
    for (body, address) in &wanted {
        // This machine, the switcher's password, the hosting program.
        for who in [None, Some(Via::LanPassword)] {
            let (status, r) = ask(&svc, who, body);
            assert_eq!(status, "200 OK", "{body}: {r}");
            assert_eq!(r, json!({"ok": true, "address": address}), "{body}");
        }
        assert_eq!(
            cmd(&svc, "address_whole", body.clone()),
            json!({"address": address})
        );
        // A control token (an operator's), and paths that are no administrator's.
        for via in [Via::Token, Via::Osc, Via::Surface] {
            let (status, r) = ask(&svc, Some(via), body);
            assert_eq!(status, "403 Forbidden", "{body}: {r}");
            assert!(
                r["error"]
                    .as_str()
                    .is_some_and(|e| e.contains("not a site token")),
                "{r}"
            );
            assert!(!r.to_string().contains("hush"), "{r}");
        }
        masked();
    }
    // A host passing its own caller on without asking first: refused the same.
    let (body, _) = &wanted[0];
    let mut token = idn_web::Who::host("carol");
    token.via = Via::Token;
    assert!(svc.command_as(&token, "address_whole", body).is_err());
    let mut reader = idn_web::Who::host("dave");
    reader.scope = idn_open_protocol::trust::token::Scope::Read;
    assert_eq!(
        svc.command_as(&reader, "address_whole", body),
        Err("read-only".to_owned())
    );
    // Several addresses and none named, nothing such, no place, two places: said, with no
    // address and nothing of what was given.
    for body in [
        json!({"input": slides}),
        json!({"input": slides, "at": "/source/slideshow/pictures/7"}),
        json!({"input": "rtmp://h/app/hush-label"}),
        json!({"destination": "hush"}),
        json!({"stream": 987_654}),
        json!({"cue": 0}),
        json!({"cue": 9}),
        json!({"cue": 1}),
        json!({"template": "hush"}),
        json!({"input": slides, "cue": 2}),
        json!({}),
    ] {
        let (status, r) = ask(&svc, None, &body);
        assert_eq!(status, "400 Bad Request", "{body}: {r}");
        assert!(!r.to_string().contains("hush"), "{body}: {r}");
    }
    // Not from a cue: a show with one isn't taken.
    let show = json!({"name": "S", "cues": [{"name": "Key", "actions": [
        {"do": "switcher", "command": "address_whole", "body": {"input": stream}}
    ]}]});
    let e = svc.command("show_set", &json!({"show": show})).unwrap_err();
    assert!(e.contains("can't run address_whole"), "{e}");
    // The audit: who asked, done or refused; no address.
    let lines = svc.audit().newest(1000);
    let by = |user: &str, ok: bool| {
        lines
            .iter()
            .any(|l| l["action"] == "address_whole" && l["user"] == user && l["ok"] == ok)
    };
    assert!(by("local", true) && by("bob", true) && by("bob", false));
    assert!(by("carol", false) && by("dave", false));
    let secret = |l: &str| ["hush-", "/app/"].iter().any(|s| l.contains(s));
    let quoted = lines.iter().find(|l| secret(&l.to_string()));
    assert!(quoted.is_none(), "{quoted:?}");
    masked();
    stop(svc);
    assert!(idn_open_protocol::log::flush(Duration::from_secs(20)));
    let log = LOG.lock().unwrap();
    assert!(
        log.iter().any(|l| l.contains("address_whole, input")),
        "{log:?}"
    );
    let quoted = log.iter().find(|l| l.contains("hush"));
    assert!(quoted.is_none(), "{quoted:?}");
}
