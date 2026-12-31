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
    /// What is wrong on the machine now, every program's.
    faults: ps::Faults,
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
            link: p.link_status.clone(),
            aes67_found,
            options,
            problems: self.core.problems(),
            faults: self.core.faults(),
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
    // Each setting's values as text, from what its type writes its element with:
    // a switch or a plain text as it is held, a name by its type's own
    // `name`, anything else by the type's accessor; "" where unset.
    let (trial_server, trial_name) = p.trial.clone().unwrap_or_default();
    // Linked computers (§N.32): on unless in a site, the links, a request waiting here,
    // this computer's own request.
    let pairs = pairs_json(&p.pairs);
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
        bridges: bridges_of(s),
        capture: ps::Capture {
            screens: s.capture.screens_text(),
            webcams: s.capture.webcams_text(),
        },
        link: x.link,
        sitelink: site_link_of(s),
        listen: listen_of(s, &x.listen_host),
        data: ps::DataService {
            on: s.data.on,
            library: s.data.library,
            port: s.data.port_text().unwrap_or_default(),
        },
        captions: captions_of(s),
        netaudio: net_audio_of(s),
        apps: ps::Apps {
            switcher: s.apps.switcher,
            mixer: s.apps.mixer,
            display: s.apps.display,
            display_boot: s.apps.display_boot,
            restart_window: s.apps.window().as_secs(),
        },
        routers: s.routers.text(),
        router_states: router_states(p),
        omt: ps::Omt {
            sends: s.omt.sends_text(),
            recvs: s.omt.recvs_text(),
        },
        media: media_json(p),
        aes67: ps::Aes67 {
            sends: s.aes67.sends_text(),
            recvs: s.aes67.recvs_text(),
            found: x.aes67_found,
        },
        services: services_of(p),
        os: std::env::consts::OS.to_owned(),
        problems: x.problems,
        faults: x.faults,
        video: video_settings(s),
        // The site clock as its element says (made by the clock, idn-clock.md §C.3).
        clock: Some(clock_state(&p.clock)),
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
            leader: s.clock.leaders_text(),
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
        sites_switch_after: s.sites.switch_after,
        sites_max: s.sites.max,
        sites_holds: sites_holds(p),
        audio: matrix,
        uptime_s: p.uptime_s,
        programs: programs_of(p),
        // Per-program approval (§N.8.1): on or off, and the rules.
        approve_programs: s.approve_programs,
        program_rules: program_rules(s),
        link_requests: s.link_requests,
        network: x.network,
        pairs,
        options: x.options,
        log: x.log,
        keep_awake: s.keep_awake,
        // The site's name: the active remembered site's, else where the joined server is
        // among the sites found, else the site being asked to join.
        site_name: site_name(p, &trial_name),
        // A site found on the network, asked to join and not kept yet (kept once it
        // approves this machine).
        trial_server,
        trial_name,
        interfaces: x.interfaces,
        x32_driver: x.x32_driver,
        vsound: x.vsound,
        vscreens: x.vscreens,
        // The encoders that work in the session (the session agent's list, as it sent it).
        encoders: encoders_json(&p.encoders),
        // This session's displays by their identity (the session agent's list), for the screens.
        displays: displays_json(&p.displays),
        // The programs with sound open in the session (the session agent's list), for "Add".
        audio_apps: audio_apps_json(p),
    }
}

/// The links to other computers as their element says (§N.32).
fn pairs_json(p: &Element) -> Value {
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
}

/// The sound bridges' settings.
fn bridges_of(s: &crate::server::Settings) -> ps::Bridges {
    let audio = &s.audio;
    ps::Bridges {
        mic: audio.mic,
        mic_name: or_empty(&audio.mic_name),
        mic_device: or_empty(&audio.mic_device),
        apps: audio.apps_text(),
        speaker: audio.speaker,
        speaker_name: or_empty(&audio.speaker_name),
        x32: audio.x32,
        x32_name: or_empty(&audio.x32_name),
    }
}

/// The site link's settings.
fn site_link_of(s: &crate::server::Settings) -> ps::SiteLink {
    let sitelink = &s.sitelink;
    ps::SiteLink {
        mode: sitelink.mode.name().unwrap_or("").to_owned(),
        limit: sitelink.limit_text().unwrap_or_default(),
        groups: or_empty(&sitelink.groups),
        sound: or_empty(&sitelink.sound),
        direct: or_empty(&sitelink.direct),
    }
}

/// The listening page's settings and its address as phones reach it (at `listen_host`).
fn listen_of(s: &crate::server::Settings, listen_host: &str) -> ps::Listen {
    let listen = &s.listen;
    // The listening page's address as phones reach it.
    let listen_url = {
        let ip = listen_host;
        let port = listen.port_text().unwrap_or_default();
        match port.as_str() {
            "" => format!("http://{ip}:{}/", idn_common::ports::LISTEN),
            "80" => format!("http://{ip}/"),
            p => format!("http://{ip}:{p}/"),
        }
    };
    ps::Listen {
        channels: listen.channels_text(),
        port: listen.port_text().unwrap_or_default(),
        title: or_empty(&listen.title),
        kbps: listen.kbps_text().unwrap_or_default(),
        url: listen_url,
    }
}

/// The captions service's settings.
fn captions_of(s: &crate::server::Settings) -> ps::CaptionsService {
    let captions = &s.captions;
    ps::CaptionsService {
        on: captions.on,
        source: captions.source.clone(),
        model: or_empty(&captions.model),
        words: captions.words.clone(),
        name: or_empty(&captions.name),
        lang: or_empty(&captions.lang),
        gpu: or_empty(&captions.gpu),
    }
}

/// The network audio device's settings.
fn net_audio_of(s: &crate::server::Settings) -> ps::NetAudio {
    let netaudio = &s.netaudio;
    ps::NetAudio {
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
        locked: netaudio.locked,
        controllers: netaudio.controllers_text(),
    }
}

/// Each router's state now: running (its name and port) or failed (why, and when it is
/// tried again).
fn router_states(p: &StatusParts) -> Vec<ps::RouterState> {
    p.routers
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
        .collect()
}

/// The media folder and its transfers.
fn media_json(p: &StatusParts) -> Value {
    json!({
        "dir": p.media.dir,
        "transfers": p.media.transfers.iter().map(|x| json!({
            "way": x.way, "peer": x.peer, "file": x.file,
            "size": x.size,
            "done": x.done,
            "state": x.state,
        })).collect::<Vec<_>>(),
    })
}

/// The services' states.
fn services_of(p: &StatusParts) -> Vec<ps::ServiceState> {
    p.services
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
            crashes: v.lately.as_ref().map(|l| l.crashes),
            restarts_in_window: v.lately.as_ref().map(|l| l.in_window),
            crashes_in_window: v.lately.as_ref().map(|l| l.crashes_in_window),
            window_s: v.lately.as_ref().map(|l| l.window_s),
            last_exit: v.lately.as_ref().and_then(|l| l.last_exit.clone()),
            last_ran_s: v.lately.as_ref().and_then(|l| l.last_ran_s),
            for_s: v.for_s,
            line: v.line.clone().unwrap_or_default(),
            by: v.by.clone().unwrap_or_default(),
        })
        .collect()
}

/// The video settings.
fn video_settings(s: &crate::server::Settings) -> ps::VideoSettings {
    let video = &s.video;
    ps::VideoSettings {
        threads: video.threads_text().unwrap_or_default(),
        parallel_decode: video.parallel_decode_text().unwrap_or("").to_owned(),
        encoding: video.encoding.map_or("", |x| x.name()).to_owned(),
        decoding: video.decoding.map_or("", |x| x.name()).to_owned(),
        ndi: video.ndi.map_or("", |x| x.name()).to_owned(),
        precision: video.precision.map_or("", |x| x.setting_name()).to_owned(),
        processor: video.processor.map_or("", |x| x.name()).to_owned(),
        format: video.format.map_or("", |x| x.name()).to_owned(),
    }
}

/// The site clock from its `<clock>` element `c`.
fn clock_state(c: &Element) -> ps::ClockState {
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
}

/// What holds this machine in its site: each program, with why.
fn sites_holds(p: &StatusParts) -> Vec<String> {
    p.sites
        .holds
        .iter()
        .map(|(app, why)| {
            if why.is_empty() {
                app.clone()
            } else {
                format!("{app}: {why}")
            }
        })
        .collect()
}

/// The programs connected to the Node, with their registrations.
fn programs_of(p: &StatusParts) -> Vec<ps::Program> {
    p.clients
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
        .collect()
}

/// The per-program approval rules.
fn program_rules(s: &crate::server::Settings) -> Vec<ps::ProgramRule> {
    s.programs
        .iter()
        .map(|r| ps::ProgramRule {
            path: Some(r.path.clone()),
            allow: r.allow,
            app: Some(r.app.clone()),
        })
        .collect()
}

/// The site's name, `trial_name` the site being asked to join.
fn site_name(p: &StatusParts, trial_name: &str) -> Option<String> {
    let s = &p.settings;
    p.sites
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
                .or_else(|| Some(trial_name.to_owned()).filter(|n| !n.is_empty()))
        })
}

/// The session agent's encoders that work, from its element `d`.
fn encoders_json(d: &Element) -> Value {
    json!({
        "at": at_of(d),
        "list": d.children_named("encoder").map(|x| json!({
            "processor": x.attr("processor"), "codec": x.attr("codec"), "by": x.attr("by"),
        })).collect::<Vec<_>>(),
    })
}

/// The session's displays, from the session agent's element `d`.
fn displays_json(d: &Element) -> Value {
    json!({
        "at": at_of(d),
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
}

/// The programs with sound open in the session.
fn audio_apps_json(p: &StatusParts) -> Value {
    let a = &p.audio_apps;
    json!({
        "at": a.at,
        "wanted": a.wanted,
        "list": a.list.iter().map(|(exe, name, playing)| json!({
            "exe": exe, "name": name, "playing": playing,
        })).collect::<Vec<_>>(),
    })
}

#[cfg(test)]
mod tests;
