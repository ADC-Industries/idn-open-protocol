//! The API's status (`GET /api/v1/status`, `GET /api/v1/state`): the Node's status, made
//! as its type ([`crate::panel_state::NodeStatus`]) from the status's typed parts
//! ([`StatusParts`], the same the XML status is made from).

use super::*;
use crate::panel_state as ps;
use crate::server::StatusParts;
use idn_open_protocol::xml::Element;

/// What the panel's status takes from outside the Node's status: the link's own status,
/// the last AES67 search, the site's options, the panel's lists, this computer's
/// adapters and drivers.
#[derive(Debug, Clone, Default)]
struct Outside {
    /// The link client's status (null while the link isn't running).
    link: Value,
    /// The last AES67 search: running, when, the streams heard, its error.
    aes67_found: Value,
    /// The site's options for this machine.
    options: ps::NodeOptions,
    /// What is wrong now (§N.41.3).
    problems: Vec<Value>,
    /// The network's sources (the panel's lists).
    network: Value,
    /// The panel's log.
    log: Vec<String>,
    /// This computer's network adapters.
    interfaces: Vec<ps::Interface>,
    /// Behringer's X-USB driver (Windows); null where none is needed.
    x32_driver: Option<bool>,
    /// IDN's virtual sound card and virtual screens.
    vsound: Value,
    vscreens: Value,
    /// The listening page's host as phones reach it: the machine's interface if set,
    /// else the address it goes out by.
    listen_host: String,
}

impl State {
    pub(super) fn status(&self) -> Value {
        let p = self.core.status_parts();
        let found = self.aes67_found.lock_ok();
        let aes67_found = json!({ "running": found.running, "at": found.at, "streams": found.streams, "error": found.error });
        drop(found);
        let options = self
            .core
            .enrollment()
            .map(|e| {
                let o = e.options();
                let view = o.for_device(&self.core.fingerprint());
                ps::NodeOptions {
                    version: o.version,
                    values: view
                        .entries()
                        .into_iter()
                        .map(|(k, v)| json!({"key": k, "value": v}))
                        .collect(),
                }
            })
            .unwrap_or_default();
        let listen_host = p
            .settings
            .interface
            .clone()
            .filter(|i| !i.is_empty())
            .or_else(|| idn_common::net::outgoing_ip().map(|ip| ip.to_string()))
            .unwrap_or_else(idn_open_protocol::discovery::hostname);
        let (vsound, vscreens) = self.devices();
        let x = Outside {
            link: self.core.link_status(),
            aes67_found,
            options,
            problems: self.core.problems(),
            network: self.sources(),
            log: self.core.log_lines(),
            interfaces: idn_common::net::links()
                .into_iter()
                .map(|l| ps::Interface {
                    name: l.name,
                    addr: l.addr.to_string(),
                    up: l.up,
                    physical: l.physical,
                    speed_mbps: l.speed_mbps,
                })
                .collect(),
            // Behringer's X-USB driver (Windows: its ASIO driver); null where none is needed.
            x32_driver: x32_driver(),
            // IDN's virtual sound card (Windows 11, §N.37) and virtual screens (§N.36:
            // Windows' driver and its screens, or Linux's connectors); null elsewhere.
            // Read at most every 30 s, and after a change to them here.
            vsound,
            vscreens,
            listen_host,
        };
        serde_json::to_value(node_status(&p, x)).unwrap_or_default()
    }
}

/// An attribute of a part kept as its element; "" where absent.
fn text(e: &Element, k: &str) -> String {
    e.attr(k).unwrap_or("").to_owned()
}

/// A `<clock>`'s map rate as ppm off 1.0, to a thousandth of a ppm; `None` without a map.
fn rate_ppm(c: &Element) -> Option<f64> {
    idn_open_protocol::node::clock::ClockInfo::from_element(c)
        .rate_ppm()
        .map(|r| (r * 1000.0).round() / 1000.0)
}

/// A setting's optional text as its element has it ("" when unset: not written).
fn or_empty(v: &Option<String>) -> String {
    v.clone().unwrap_or_default()
}

/// An element's `at` (Unix seconds), where it says.
fn at_of(e: &Element) -> Option<u64> {
    e.attr("at").and_then(|v| v.parse::<u64>().ok())
}

/// The panel's status from the status's parts and what comes from outside it.
fn node_status(p: &StatusParts, x: Outside) -> ps::NodeStatus {
    let s = &p.settings;
    let t = &p.trust;
    // Each setting's values as text, from what its type writes its element with (code review
    // 2026-12): a switch or a plain text as it is held, a name by its type's own
    // `name`, anything else by the type's accessor; "" where unset.
    let (video, audio, sitelink, listen) = (&s.video, &s.audio, &s.sitelink, &s.listen);
    let (captions, netaudio) = (&s.captions, &s.netaudio);
    // The listening page's address as phones reach it.
    let listen_url = {
        let ip = &x.listen_host;
        let port = listen.port_text().unwrap_or_default();
        match port.as_str() {
            "" => format!("http://{ip}:{}/", idn_common::ports::LISTEN),
            "80" => format!("http://{ip}/"),
            p => format!("http://{ip}:{p}/"),
        }
    };
    let (trial_server, trial_name) = p.trial.clone().unwrap_or_default();
    // Linked computers (§N.32): on unless in a site, the links, a request waiting here,
    // this computer's own request.
    let pairs = {
        let p = &p.pairs;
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
    };
    // The routing matrix's data, read by its module from the `audio_tx` and `audio_rx`.
    let matrix = {
        let mut m = Element::new("status");
        m.children = p.audio.clone();
        idn_open_protocol::node::routing::matrix_json(&m, &s.name)
    };
    ps::NodeStatus {
        version: 0,
        node_version: env!("CARGO_PKG_VERSION").to_owned(),
        build: p.build.clone(),
        name: s.name.clone(),
        fingerprint: p.fp.clone(),
        server: s.server.clone().unwrap_or_default(),
        interface: s.interface.clone().unwrap_or_default(),
        require: s.require,
        passphrase_set: s.psk.is_some(),
        key_id: t.key_id.clone().unwrap_or_default(),
        state: t.state.clone(),
        connected: t.connected == Some(true),
        code: t.code.clone().unwrap_or_default(),
        // A typed join code's answer (§N.11.8): tries left, and how the site takes
        // machines (`approval`, `code_or_approval`, `code_and_approval`; empty: not known).
        code_left: t.code_left,
        join_mode: t.join_mode.unwrap_or("").to_owned(),
        // The site's devices, from its directory (§N.42); null until known.
        site_devices: t.site_devices.and_then(|n| u32::try_from(n).ok()),
        // The simple-mode PIN (§N.20), the site's lock (N4, idn-site-manager.md §SM.3).
        panel: ps::PanelLock {
            pin: s.panel_pin.is_some(),
            site_only: s.panel_site_only,
            locked: p.site_locked,
        },
        error: t.error.clone().unwrap_or_default(),
        // (Set per caller: `GET status` and the state.)
        lan: false,
        lan_panel: p.lan_panel,
        lan_port: s.lan_port,
        auto_site: s.auto_site,
        // (Not "audio": that is the routing matrix's.)
        bridges: ps::Bridges {
            mic: audio.mic,
            mic_name: or_empty(&audio.mic_name),
            mic_device: or_empty(&audio.mic_device),
            apps: audio.apps_text(),
            speaker: audio.speaker,
            speaker_name: or_empty(&audio.speaker_name),
            x32: audio.x32,
            x32_name: or_empty(&audio.x32_name),
        },
        capture: ps::Capture {
            screens: s.capture.screens_text(),
            webcams: s.capture.webcams_text(),
        },
        link: x.link,
        sitelink: ps::SiteLink {
            mode: sitelink.mode.name().unwrap_or("").to_owned(),
            // Not settings (the site link has neither; never in its element): kept empty
            // for the panel's JSON as it was.
            address: String::new(),
            port: String::new(),
            limit: sitelink.limit_text().unwrap_or_default(),
            groups: or_empty(&sitelink.groups),
            sound: or_empty(&sitelink.sound),
        },
        listen: ps::Listen {
            channels: listen.channels_text(),
            port: listen.port_text().unwrap_or_default(),
            title: or_empty(&listen.title),
            kbps: listen.kbps_text().unwrap_or_default(),
            url: listen_url,
        },
        data: ps::DataService {
            on: s.data.on,
            library: s.data.library,
            port: s.data.port_text().unwrap_or_default(),
        },
        captions: ps::CaptionsService {
            on: captions.on,
            source: captions.source.clone(),
            model: or_empty(&captions.model),
            words: captions.words.clone(),
            name: or_empty(&captions.name),
            lang: or_empty(&captions.lang),
            gpu: or_empty(&captions.gpu),
        },
        netaudio: ps::NetAudio {
            on: netaudio.on,
            device: or_empty(&netaudio.device),
            channels: netaudio.channels_text(),
            latency: netaudio.latency_text(),
            receivers_latency: netaudio.receivers_latency_text(),
            interface: netaudio.interface_text(),
            desk: netaudio.desk,
            desk_name: or_empty(&netaudio.desk_name),
            desk_block: netaudio.desk_block_text(),
            desk_outputs: netaudio.desk_outputs_text(),
            read_only: netaudio.read_only,
        },
        apps: ps::Apps {
            switcher: s.apps.switcher,
            mixer: s.apps.mixer,
            display: s.apps.display,
        },
        routers: s.routers.text(),
        router_states: p
            .routers
            .iter()
            .map(|r| match &r.state {
                crate::server::RouterNowState::Running { full_name, port } => ps::RouterState {
                    name: r.name.clone(),
                    state: "running".to_owned(),
                    full_name: Some(full_name.clone()),
                    port: Some(*port),
                    error: None,
                    retry_at: None,
                },
                crate::server::RouterNowState::Failed { error, retry_at } => ps::RouterState {
                    name: r.name.clone(),
                    state: "failed".to_owned(),
                    full_name: None,
                    port: None,
                    error: Some(error.clone()),
                    retry_at: Some(*retry_at),
                },
            })
            .collect(),
        omt: ps::Omt {
            sends: s.omt.sends_text(),
            recvs: s.omt.recvs_text(),
        },
        media: json!({
            "dir": p.media.dir,
            "transfers": p.media.transfers.iter().map(|x| json!({
                "way": x.way, "peer": x.peer, "file": x.file,
                "size": x.size,
                "done": x.done,
                "state": x.state,
            })).collect::<Vec<_>>(),
        }),
        aes67: ps::Aes67 {
            sends: s.aes67.sends_text(),
            recvs: s.aes67.recvs_text(),
            found: x.aes67_found,
        },
        services: p
            .services
            .iter()
            .map(|v| ps::ServiceState {
                id: v.id.clone(),
                kind: v.kind.to_owned(),
                title: v.title.clone(),
                runs: v.runs.name().to_owned(),
                on: v.on,
                auto: v.auto,
                state: v.state.to_owned(),
                restarts: v.restarts,
                for_s: v.for_s,
                line: v.line.clone().unwrap_or_default(),
                by: v.by.clone().unwrap_or_default(),
            })
            .collect(),
        os: std::env::consts::OS.to_owned(),
        problems: x.problems,
        video: ps::VideoSettings {
            threads: video.threads_text().unwrap_or_default(),
            parallel_decode: video.parallel_decode_text().unwrap_or("").to_owned(),
            encoding: video.encoding.map_or("", |x| x.name()).to_owned(),
            decoding: video.decoding.map_or("", |x| x.name()).to_owned(),
            ndi: video.ndi.map_or("", |x| x.name()).to_owned(),
            precision: video.precision.map_or("", |x| x.setting_name()).to_owned(),
            processor: video.processor.map_or("", |x| x.name()).to_owned(),
            format: video.format.map_or("", |x| x.name()).to_owned(),
        },
        // The site clock as its element says (made by the clock, idn-clock.md §C.3).
        clock: Some({
            let c = &p.clock;
            ps::ClockState {
                state: text(c, "state"),
                locked: c.attr("locked") == Some("true"),
                gm: text(c, "gm"),
                offset_ns: c.attr("offset_ns").and_then(|v| v.parse::<f64>().ok()),
                delay_ns: c.attr("delay_ns").and_then(|v| v.parse::<f64>().ok()),
                rate_ppm: rate_ppm(c),
                domain: text(c, "domain"),
                ports: text(c, "ports"),
                error: text(c, "error"),
            }
        }),
        audio_rate: ps::AudioRate {
            setting: s.audio_rate,
            hz: p.rate.0,
            from: p.rate.1.name().to_owned(),
        },
        clock_settings: ps::ClockSettings {
            on: s.clock.on,
            domain: s.clock.domain,
            protocol: s.clock.protocol.name().to_owned(),
            priority: s.clock.priority1,
        },
        sites: p
            .sites_found
            .iter()
            .map(|x| ps::SiteFound {
                name: Some(x.name.clone()),
                server: Some(x.server()),
                ca: Some(x.ca.clone()),
            })
            .collect(),
        remembered_sites: p.sites.remembered.clone(),
        sites_auto_switch: p.sites.auto_switch,
        sites_holds: p
            .sites
            .holds
            .iter()
            .map(|(app, why)| {
                if why.is_empty() {
                    app.clone()
                } else {
                    format!("{app}: {why}")
                }
            })
            .collect(),
        audio: matrix,
        uptime_s: p.uptime_s,
        programs: p
            .clients
            .iter()
            .map(|c| ps::Program {
                app: Some(c.client.app.clone()),
                pid: Some(c.client.pid.to_string()),
                user: Some(c.client.user.clone()),
                exe: Some(c.client.exe.clone()),
                approval: Some(c.approval.to_owned()),
                since: Some(c.since),
                registrations: c
                    .client
                    .regs
                    .values()
                    .map(|r| ps::Registration {
                        kind: Some(r.kind.clone()),
                        name: Some(r.name.clone()),
                        port: r.port,
                    })
                    .collect(),
            })
            .collect(),
        // Per-program approval (§N.8.1): on or off, and the rules.
        approve_programs: s.approve_programs,
        program_rules: s
            .programs
            .iter()
            .map(|r| ps::ProgramRule {
                path: Some(r.path.clone()),
                allow: r.allow,
                app: Some(r.app.clone()),
            })
            .collect(),
        link_requests: s.link_requests,
        network: x.network,
        pairs,
        options: x.options,
        log: x.log,
        keep_awake: s.keep_awake,
        // The site's name: the active remembered site's, else where the joined server is
        // among the sites found, else the site being asked to join.
        site_name: p
            .sites
            .remembered
            .iter()
            .find(|x| x.active && x.joined)
            .map(|x| x.name.clone())
            .or_else(|| {
                let server = s.server.as_deref().unwrap_or("");
                p.sites_found
                    .iter()
                    .find(|x| x.server() == server)
                    .map(|x| x.name.clone())
                    .or_else(|| Some(trial_name.clone()).filter(|n| !n.is_empty()))
            }),
        // A site found on the network, asked to join and not kept yet (kept once it
        // approves this machine).
        trial_server,
        trial_name,
        interfaces: x.interfaces,
        x32_driver: x.x32_driver,
        vsound: x.vsound,
        vscreens: x.vscreens,
        // The encoders that work in the session (the session agent's list, as it sent it).
        encoders: {
            let d = &p.encoders;
            json!({
                "at": at_of(d),
                "list": d.children_named("encoder").map(|x| json!({
                    "processor": x.attr("processor"), "codec": x.attr("codec"), "by": x.attr("by"),
                })).collect::<Vec<_>>(),
            })
        },
        // This session's displays by their identity (the session agent's list), for the screens.
        displays: {
            let d = &p.displays;
            json!({
                "at": at_of(d),
                "list": d.children_named("display").map(|x| {
                    let n = |k: &str| x.attr(k).and_then(|v| v.parse::<u32>().ok());
                    json!({
                        "id": x.attr("id"), "name": x.attr("name"), "width": n("width"),
                        "height": n("height"), "hz": n("hz").filter(|h| *h > 0),
                        "primary": x.attr("primary") == Some("true"), "position": n("position"),
                        "connector": x.attr("connector"),
                    })
                }).collect::<Vec<_>>(),
            })
        },
        // The programs with sound open in the session (the session agent's list), for "Add".
        audio_apps: {
            let a = &p.audio_apps;
            json!({
                "at": a.at,
                "wanted": a.wanted,
                "list": a.list.iter().map(|(exe, name, playing)| json!({
                    "exe": exe, "name": name, "playing": playing,
                })).collect::<Vec<_>>(),
            })
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The JSON from typed parts is the JSON read back out of the XML status as it was
    /// made before (code review 2026-12): every key, value and type the same, for a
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

    /// The JSON's settings sections, taken from their types (code review 2026-12), are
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
        assert_eq!(set["sitelink"]["address"], json!(""));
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
                address: sitelink("address"),
                port: sitelink("port"),
                limit: sitelink("limit"),
                groups: sitelink("groups"),
                sound: sitelink("sound"),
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
            },
            apps: ps::Apps {
                switcher: on("apps", "switcher"),
                mixer: on("apps", "mixer"),
                display: on("apps", "display"),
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
                        for_s: x.attr("for_s").and_then(|v| v.parse::<u64>().ok()),
                        line: xa("line"),
                        by: xa("by"),
                    }
                })
                .collect(),
            os: std::env::consts::OS.to_owned(),
            problems: x.problems,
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
                            "connector": x.attr("connector"),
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
}
