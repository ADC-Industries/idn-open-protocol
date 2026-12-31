use super::*;

/// The JSON from typed parts is the JSON read back out of the XML status as it was
/// made before: every key, value and type the same, for a
/// status with every part filled.
#[test]
fn the_json_from_parts_is_the_json_read_from_the_xml() {
    let p = StatusParts::sample();
    let x = Outside {
        link: json!({"connected": true}),
        aes67_found: json!({"running": false}),
        options: ps::NodeOptions {
            version: 5,
            values: vec![json!({"key": "audio.rate", "value": "48000"})],
        },
        problems: vec![json!({"problem": "p"})],
        faults: ps::Faults {
            errors: 1,
            list: vec![ps::Fault {
                program: "desk".into(),
                level: "error".into(),
                since: 1_000,
                ..Default::default()
            }],
            ..Default::default()
        },
        network: json!({"sources": []}),
        log: vec!["a line".into()],
        interfaces: vec![ps::Interface {
            name: "eth0".into(),
            addr: "10.0.0.9".into(),
            up: true,
            physical: true,
            speed_mbps: Some(1000),
        }],
        x32_driver: Some(true),
        vsound: json!({"installed": false}),
        vscreens: Value::Null,
        // (The sample's interface.)
        listen_host: "10.0.0.9".into(),
    };
    let typed = serde_json::to_value(node_status(&p, x.clone())).unwrap();
    let read_back = serde_json::to_value(from_xml(&p.element(), &p, x)).unwrap();
    assert_eq!(typed, read_back);
    // A few values by hand: numbers as numbers, absent as null.
    assert_eq!(typed["code_left"], json!(2));
    assert_eq!(typed["site_devices"], json!(12));
    assert_eq!(typed["programs"][0]["since"], json!(1000));
    assert_eq!(typed["programs"][0]["pid"], json!("4321"));
    assert_eq!(
        typed["programs"][0]["registrations"][0]["port"],
        json!(29400)
    );
    assert_eq!(typed["router_states"][1]["retry_at"], json!(1234));
    assert_eq!(typed["router_states"][1]["port"], Value::Null);
    assert_eq!(typed["services"][1]["restarts"], Value::Null);
    assert_eq!(typed["services"][0]["crashes_in_window"], json!(1));
    assert_eq!(typed["faults"]["list"][0]["program"], json!("desk"));
    assert_eq!(typed["faults"]["errors"], json!(1));
    assert_eq!(typed["services"][0]["last_exit"], json!("signal 11"));
    assert_eq!(typed["services"][1]["window_s"], Value::Null);
    assert_eq!(typed["services"][1]["line"], json!("Windows only"));
    assert_eq!(typed["media"]["transfers"][0]["done"], json!(250));
    assert_eq!(typed["clock"]["offset_ns"], json!(12.5));
    // (The sample's clock has no map.)
    assert_eq!(typed["clock"]["rate_ppm"], Value::Null);
    assert_eq!(typed["sites_holds"], json!(["Player: live", "Recorder"]));
    assert_eq!(typed["site_name"], json!("St Mark"));
    assert!(
        typed["listen"]["url"]
            .as_str()
            .is_some_and(|u| u.starts_with("http://10.0.0.9")),
        "{}",
        typed["listen"]
    );
    assert_eq!(typed["video"]["threads"], json!("4"));
    assert_eq!(typed["bridges"]["mic_name"], json!("Pulpit"));
    assert_eq!(typed["audio_apps"]["list"][0]["playing"], json!(true));
    assert_eq!(typed["displays"]["list"][0]["hz"], json!(60));
}

/// The clock's `rate_ppm`: its map's rate off 1.0 in ppm, to a thousandth; none
/// without a map (or with a rate the clock's reading refuses).
#[test]
fn the_clock_rate_in_ppm() {
    let with = |rate: &str| {
        Element::new("clock").with_child(
            Element::new("map")
                .with_attr("mono_ns", "1")
                .with_attr("site_ns", "2")
                .with_attr("rate", rate),
        )
    };
    assert_eq!(rate_ppm(&with("1.000012300000")), Some(12.3));
    assert_eq!(rate_ppm(&with("0.999995500000")), Some(-4.5));
    assert_eq!(rate_ppm(&with("1.000000000000")), Some(0.0));
    assert_eq!(rate_ppm(&with("1.5")), None);
    assert_eq!(rate_ppm(&Element::new("clock")), None);
}

/// The JSON's settings sections, taken from their types, are
/// what was read out of their elements before: with every section unset, and with
/// every value of every section set.
#[test]
fn the_settings_sections_are_what_their_elements_said() {
    let x = || Outside {
        // (The sample's interface: the old reading took it from the status.)
        listen_host: "10.0.0.9".into(),
        ..Default::default()
    };
    let same = |p: &StatusParts| -> Value {
        let typed = serde_json::to_value(node_status(p, x())).unwrap();
        let read_back = serde_json::to_value(from_xml(&p.element(), p, x())).unwrap();
        assert_eq!(typed, read_back);
        typed
    };
    let mut p = StatusParts::sample();
    let s = &mut p.settings;
    s.video = Default::default();
    s.audio = Default::default();
    s.capture = Default::default();
    s.sitelink = Default::default();
    s.aes67 = Default::default();
    s.listen = Default::default();
    s.data = Default::default();
    s.omt = Default::default();
    s.captions = Default::default();
    s.netaudio = Default::default();
    s.routers = Default::default();
    s.apps = Default::default();
    let unset = same(&p);
    assert_eq!(unset["video"]["threads"], json!(""));
    assert_eq!(unset["netaudio"]["channels"], json!(""));
    assert_eq!(unset["sitelink"]["mode"], json!(""));
    let s = &mut p.settings;
    for (k, v) in [
        ("threads", "8"),
        ("parallel_decode", "off"),
        ("encoding", "force"),
        ("decoding", "software"),
        ("ndi", "hevc"),
        ("precision", "fast"),
        ("processor", "gpu"),
        ("format", "av1"),
    ] {
        s.video.set(k, v).unwrap();
    }
    for (k, v) in [
        ("mic", "on"),
        ("mic_name", "Pulpit"),
        ("mic_device", "CABLE Input"),
        ("apps", "spotify=Spotify, teams.exe"),
        ("speaker", "on"),
        ("speaker_name", "Desk"),
        ("x32", "on"),
        ("x32_name", "FOH"),
    ] {
        s.audio.set(k, v).unwrap();
    }
    s.capture
        .set("screens", "1=Main|cpu|control|sound, 2|h264|game")
        .unwrap();
    s.capture.set("webcams", "Cam A=Lectern|offer").unwrap();
    for (k, v) in [
        ("mode", "remote"),
        ("limit", "40"),
        ("groups", "public,stage"),
        ("sound", "opus"),
        ("direct", "off"),
    ] {
        s.sitelink.set(k, v).unwrap();
    }
    s.aes67
        .set(
            "sends",
            "BOOTH (Program)=Program|ch=2|group=239.69.1.2; BOOTH (Aux)=Aux",
        )
        .unwrap();
    s.aes67.set("recvs", "Stage=Stage In|low; Lobby").unwrap();
    for (k, v) in [
        (
            "channels",
            "English=MIXER (Main); Spanish=MIXER (Spanish)|ch=3",
        ),
        ("port", "8080"),
        ("title", "Listen here"),
        ("kbps", "96"),
    ] {
        s.listen.set(k, v).unwrap();
    }
    for (k, v) in [("on", "on"), ("port", "29299"), ("library", "on")] {
        s.data.set(k, v).unwrap();
    }
    s.omt.set("sends", "BOOTH (Program)=Program").unwrap();
    s.omt.set("recvs", "OMTPC (Cam)=Cam 1").unwrap();
    for (k, v) in [
        ("on", "on"),
        ("source", "MIXER (Sermon)|ch=3"),
        ("model", "base.en"),
        ("words", "Calvary, Hesed"),
        ("name", "Captions EN"),
        ("lang", "es"),
        ("gpu", "cpu"),
    ] {
        s.captions.set(k, v).unwrap();
    }
    for (k, v) in [
        ("on", "on"),
        ("device", "BOOTH-IDN"),
        ("channels", "32"),
        ("latency", "4"),
        ("receivers_latency", "5"),
        ("interface", "10.0.0.9"),
        ("desk", "on"),
        ("desk_name", "Stage Desk"),
        ("desk_block", "128"),
        ("desk_outputs", "8"),
        ("read_only", "on"),
        ("locked", "on"),
        ("controllers", "10.0.0.4, 10.0.0.5"),
    ] {
        s.netaudio.set(k, v).unwrap();
    }
    s.routers
        .set("list", "Lobby=BOOTH (Program); Stage=")
        .unwrap();
    for (k, v) in [
        ("switcher", "on"),
        ("mixer", "on"),
        ("display", "on"),
        ("display_boot", "on"),
        ("restart_window", "600"),
    ] {
        s.apps.set(k, v).unwrap();
    }
    let set = same(&p);
    // A few by hand: every section carries its values.
    assert_eq!(set["video"]["parallel_decode"], json!("false"));
    assert_eq!(set["video"]["precision"], json!("fast"));
    assert_eq!(
        set["bridges"]["apps"],
        json!("spotify=Spotify, teams.exe=Teams")
    );
    assert_eq!(set["sitelink"]["mode"], json!("remote"));
    assert_eq!(set["listen"]["url"], json!("http://10.0.0.9:8080/"));
    assert_eq!(set["data"]["port"], json!("29299"));
    assert_eq!(set["netaudio"]["interface"], json!("10.0.0.9"));
    assert_eq!(set["netaudio"]["desk_block"], json!("128"));
    assert_eq!(set["routers"], json!("Lobby=BOOTH (Program); Stage="));
    assert_eq!(set["omt"]["recvs"], json!("OMTPC (Cam)=Cam 1"));
    assert_eq!(set["captions"]["source"], json!("MIXER (Sermon)|ch=3"));
    assert_eq!(set["apps"]["display"], json!(true));
}

/// The panel's status as it was made before the code review: read back out of the XML status
/// `s`, attribute by attribute (kept here only to show the typed one is the same;
/// what came from outside the status taken from `x`, the remembered sites from `p`).
fn from_xml(s: &Element, p: &StatusParts, x: Outside) -> ps::NodeStatus {
    let node_settings = p.settings.clone();
    let rate_now = p.rate;
    let a = |k: &str| s.attr(k).unwrap_or("").to_owned();
    let pairs = s.child("pairs").map(|p| {
        json!({
            "on": p.attr("on") == Some("true"),
            "in_site": p.attr("in_site") == Some("true"),
            "list": p.children_named("pair").map(|l| json!({
                "fp": l.attr("fp"),
                "name": l.attr("name"),
                "since": l.attr("since").and_then(|v| v.parse::<u64>().ok()),
                "once": l.attr("once") == Some("true"),
            })).collect::<Vec<_>>(),
            "incoming": p.child("incoming").map(|w| json!({
                "by": w.attr("by"),
                "code": w.attr("code"),
                "left_s": w.attr("left_s").and_then(|v| v.parse::<u64>().ok()),
            })),
            "outgoing": p.child("outgoing").map(|w| json!({
                "to": w.attr("to"),
                "code": w.attr("code"),
                "state": w.attr("state"),
                "reason": w.attr("reason"),
            })),
            "last": p.child("last").map(|l| json!({
                "at": l.attr("at").and_then(|v| v.parse::<u64>().ok()),
                "ok": l.attr("ok") == Some("true"),
                "text": l.attr("text"),
            })),
        })
    });
    let sect = |n: &str, k: &str| s.child(n).and_then(|v| v.attr(k)).unwrap_or("").to_owned();
    let video = |k: &str| sect("video", k);
    let audio = |k: &str| sect("audio", k);
    let capture = |k: &str| sect("capture", k);
    let sitelink = |k: &str| sect("sitelink", k);
    let aes67 = |k: &str| sect("aes67", k);
    let listen = |k: &str| sect("listen", k);
    let listen_url = {
        let ip = s
            .attr("interface")
            .filter(|i| !i.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| x.listen_host.clone());
        let port = listen("port");
        match port.as_str() {
            "" => format!("http://{ip}:{}/", idn_common::ports::LISTEN),
            "80" => format!("http://{ip}/"),
            p => format!("http://{ip}:{p}/"),
        }
    };
    let opt = |e: &Element, k: &str| e.attr(k).map(str::to_owned);
    let programs: Vec<ps::Program> = s
        .children_named("client")
        .map(|c| ps::Program {
            app: opt(c, "app"),
            pid: opt(c, "pid"),
            user: opt(c, "user"),
            exe: opt(c, "exe"),
            approval: opt(c, "approval"),
            since: c.attr("since").and_then(|v| v.parse::<u64>().ok()),
            registrations: c
                .children_named("reg")
                .map(|r| ps::Registration {
                    kind: opt(r, "kind"),
                    name: opt(r, "name"),
                    port: r.attr("port").and_then(|p| p.parse::<u16>().ok()),
                })
                .collect(),
        })
        .collect();
    let child = |n: &str, k: &str| s.child(n).and_then(|c| c.attr(k)).unwrap_or("").to_owned();
    let on = |n: &str, k: &str| s.child(n).and_then(|c| c.attr(k)) == Some("true");
    let at_list = |d: &Element| d.attr("at").and_then(|v| v.parse::<u64>().ok());
    ps::NodeStatus {
            version: 0,
            node_version: a("node"),
            build: a("build"),
            name: a("name"),
            fingerprint: a("fp"),
            server: a("server"),
            interface: a("interface"),
            require: a("require") == "true",
            passphrase_set: a("passphrase_set") == "true",
            key_id: a("key_id"),
            state: a("state"),
            connected: a("connected") == "true",
            code: a("code"),
            code_left: a("code_left").parse::<u32>().ok(),
            join_mode: a("join_mode"),
            site_devices: a("site_devices").parse::<u32>().ok(),
            panel: ps::PanelLock {
                pin: on("panel", "pin"),
                site_only: on("panel", "site_only"),
                locked: on("panel", "locked"),
            },
            error: a("error"),
            lan: false,
            lan_panel: a("lan_panel") == "true",
            lan_port: a("lan_port")
                .parse::<u16>()
                .unwrap_or(crate::server::LAN_PANEL_PORT),
            auto_site: a("auto_site") == "true",
            bridges: ps::Bridges {
                mic: audio("mic") == "true",
                mic_name: audio("mic_name"),
                mic_device: audio("mic_device"),
                apps: audio("apps"),
                speaker: audio("speaker") == "true",
                speaker_name: audio("speaker_name"),
                x32: audio("x32") == "true",
                x32_name: audio("x32_name"),
            },
            capture: ps::Capture {
                screens: capture("screens"),
                webcams: capture("webcams"),
            },
            link: x.link,
            sitelink: ps::SiteLink {
                mode: sitelink("mode"),
                limit: sitelink("limit"),
                groups: sitelink("groups"),
                sound: sitelink("sound"),
                // (Not in the XML status: from the settings.)
                direct: node_settings.sitelink.direct.clone().unwrap_or_default(),
            },
            listen: ps::Listen {
                channels: listen("channels"),
                port: listen("port"),
                title: listen("title"),
                kbps: listen("kbps"),
                url: listen_url,
            },
            data: ps::DataService {
                on: on("data", "on"),
                library: on("data", "library"),
                port: child("data", "port"),
            },
            captions: ps::CaptionsService {
                on: on("captions", "on"),
                source: child("captions", "source"),
                model: child("captions", "model"),
                words: child("captions", "words"),
                name: child("captions", "name"),
                lang: child("captions", "lang"),
                gpu: child("captions", "gpu"),
            },
            netaudio: ps::NetAudio {
                on: on("netaudio", "on"),
                device: child("netaudio", "device"),
                channels: child("netaudio", "channels"),
                latency: child("netaudio", "latency"),
                receivers_latency: child("netaudio", "receivers_latency"),
                interface: child("netaudio", "interface"),
                desk: on("netaudio", "desk"),
                desk_name: child("netaudio", "desk_name"),
                desk_block: child("netaudio", "desk_block"),
                desk_outputs: child("netaudio", "desk_outputs"),
                read_only: on("netaudio", "read_only"),
                locked: on("netaudio", "locked"),
                controllers: child("netaudio", "controllers"),
            },
            apps: ps::Apps {
                switcher: on("apps", "switcher"),
                mixer: on("apps", "mixer"),
                display: on("apps", "display"),
                display_boot: node_settings.apps.display_boot,
                restart_window: node_settings.apps.window().as_secs(),
            },
            routers: child("routers", "list"),
            router_states: s
                .children_named("router_state")
                .map(|r| ps::RouterState {
                    name: r.attr("name").unwrap_or("").to_owned(),
                    state: r.attr("state").unwrap_or("").to_owned(),
                    full_name: opt(r, "full_name"),
                    port: r.attr("port").and_then(|p| p.parse::<u16>().ok()),
                    error: opt(r, "error"),
                    retry_at: r.attr("retry_at").and_then(|v| v.parse::<u64>().ok()),
                })
                .collect(),
            omt: ps::Omt {
                sends: child("omt", "sends"),
                recvs: child("omt", "recvs"),
            },
            media: s.child("media").map_or(Value::Null, |m| {
                json!({
                    "dir": m.attr("dir"),
                    "transfers": m.children_named("transfer").map(|x| json!({
                        "way": x.attr("way"), "peer": x.attr("peer"), "file": x.attr("file"),
                        "size": x.attr("size").and_then(|v| v.parse::<u64>().ok()),
                        "done": x.attr("done").and_then(|v| v.parse::<u64>().ok()),
                        "state": x.attr("state"),
                    })).collect::<Vec<_>>(),
                })
            }),
            aes67: ps::Aes67 {
                sends: aes67("sends"),
                recvs: aes67("recvs"),
                found: x.aes67_found,
            },
            services: s
                .children_named("service")
                .map(|x| {
                    let xa = |k: &str| x.attr(k).unwrap_or("").to_owned();
                    ps::ServiceState {
                        id: xa("id"),
                        kind: xa("kind"),
                        title: xa("title"),
                        runs: xa("runs"),
                        on: xa("on") == "true",
                        auto: x.attr("auto") != Some("false"),
                        state: xa("state"),
                        restarts: x.attr("restarts").and_then(|v| v.parse::<u32>().ok()),
                        crashes: x.attr("crashes").and_then(|v| v.parse::<u32>().ok()),
                        restarts_in_window: x
                            .attr("restarts_in_window")
                            .and_then(|v| v.parse::<u32>().ok()),
                        crashes_in_window: x
                            .attr("crashes_in_window")
                            .and_then(|v| v.parse::<u32>().ok()),
                        window_s: x.attr("window_s").and_then(|v| v.parse::<u64>().ok()),
                        last_exit: x.attr("last_exit").map(str::to_owned),
                        last_ran_s: x.attr("last_ran_s").and_then(|v| v.parse::<u64>().ok()),
                        for_s: x.attr("for_s").and_then(|v| v.parse::<u64>().ok()),
                        line: xa("line"),
                        by: xa("by"),
                    }
                })
                .collect(),
            os: std::env::consts::OS.to_owned(),
            problems: x.problems,
            faults: x.faults,
            video: ps::VideoSettings {
                threads: video("threads"),
                parallel_decode: video("parallel_decode"),
                encoding: video("encoding"),
                decoding: video("decoding"),
                ndi: video("ndi"),
                precision: video("precision"),
                processor: video("processor"),
                format: video("format"),
            },
            clock: s.child("clock").map(|c| {
                let ca = |k: &str| c.attr(k).unwrap_or("").to_owned();
                ps::ClockState {
                    state: ca("state"),
                    locked: c.attr("locked") == Some("true"),
                    gm: ca("gm"),
                    offset_ns: c.attr("offset_ns").and_then(|v| v.parse::<f64>().ok()),
                    delay_ns: c.attr("delay_ns").and_then(|v| v.parse::<f64>().ok()),
                    rate_ppm: rate_ppm(c),
                    domain: ca("domain"),
                    ports: ca("ports"),
                    error: ca("error"),
                }
            }),
            audio_rate: ps::AudioRate {
                setting: node_settings.audio_rate,
                hz: rate_now.0,
                from: rate_now.1.name().to_owned(),
            },
            clock_settings: ps::ClockSettings {
                on: node_settings.clock.on,
                domain: node_settings.clock.domain,
                protocol: node_settings.clock.protocol.name().to_owned(),
                priority: node_settings.clock.priority1,
                leader: node_settings.clock.leaders_text(),
            },
            sites: s
                .children_named("site")
                .map(|x| ps::SiteFound {
                    name: opt(x, "name"),
                    server: opt(x, "server"),
                    ca: opt(x, "ca"),
                })
                .collect(),
            remembered_sites: p.sites.remembered.clone(),
            sites_auto_switch: s
                .children_named("sites")
                .next()
                .and_then(|x| x.attr("auto_switch"))
                != Some("off"),
            sites_switch_after: node_settings.sites.switch_after,
            sites_max: node_settings.sites.max,
            sites_holds: s
                .children_named("sites")
                .next()
                .into_iter()
                .flat_map(|x| x.children_named("hold"))
                .map(|h| {
                    let (app, why) = (
                        h.attr("app").unwrap_or("").to_owned(),
                        h.attr("reason").unwrap_or(""),
                    );
                    if why.is_empty() {
                        app
                    } else {
                        format!("{app}: {why}")
                    }
                })
                .collect(),
            audio: idn_open_protocol::node::routing::matrix_json(s, &a("name")),
            uptime_s: a("uptime_s").parse::<u64>().unwrap_or(0),
            programs,
            approve_programs: a("approve_programs") == "true",
            program_rules: s
                .children_named("program_rule")
                .map(|r| ps::ProgramRule {
                    path: opt(r, "path"),
                    allow: r.attr("allow") == Some("true"),
                    app: opt(r, "app"),
                })
                .collect(),
            link_requests: a("link_requests") != "false",
            network: x.network,
            pairs: pairs.unwrap_or(Value::Null),
            options: x.options,
            log: x.log,
            keep_awake: a("keep_awake") != "false",
            trial_server: a("trial_server"),
            trial_name: a("trial_name"),
            site_name: p
                .sites
                .remembered
                .iter()
                .find(|x| x.active && x.joined)
                .map(|x| x.name.clone())
                .or_else(|| {
                    s.children_named("site")
                        .find(|x| x.attr("server") == s.attr("server"))
                        .and_then(|x| x.attr("name"))
                        .or_else(|| s.attr("trial_name").filter(|n| !n.is_empty()))
                        .map(str::to_owned)
                }),
            interfaces: x.interfaces,
            x32_driver: x.x32_driver,
            vsound: x.vsound,
            vscreens: x.vscreens,
            encoders: s.child("encoders").map_or(Value::Null, |d| {
                json!({
                    "at": at_list(d),
                    "list": d.children_named("encoder").map(|x| json!({
                        "processor": x.attr("processor"), "codec": x.attr("codec"), "by": x.attr("by"),
                    })).collect::<Vec<_>>(),
                })
            }),
            displays: s.child("displays").map_or(Value::Null, |d| {
                json!({
                    "at": at_list(d),
                    "list": d.children_named("display").map(|x| {
                        let n = |k: &str| x.attr(k).and_then(|v| v.parse::<u32>().ok());
                        json!({
                            "id": x.attr("id"), "name": x.attr("name"), "width": n("width"),
                            "height": n("height"), "hz": n("hz").filter(|h| *h > 0),
                            "primary": x.attr("primary") == Some("true"), "position": n("position"),
                            "connector": x.attr("connector"), "adapter": n("adapter").unwrap_or(0),
                        })
                    }).collect::<Vec<_>>(),
                })
            }),
            audio_apps: s.child("audio_apps").map_or(Value::Null, |a| {
                json!({
                    "at": at_list(a),
                    "wanted": a.attr("wanted") == Some("true"),
                    "list": a.children_named("app").map(|x| json!({
                        "exe": x.attr("exe"), "name": x.attr("name"), "playing": x.attr("playing") == Some("true"),
                    })).collect::<Vec<_>>(),
                })
            }),
        }
}
