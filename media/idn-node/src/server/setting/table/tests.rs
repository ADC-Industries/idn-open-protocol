use super::*;
use serde_json::json;

/// Who may change it, as the test writes it.
fn gate_name(g: Gate) -> &'static str {
    match g {
        Gate::Anyone => "anyone",
        Gate::Admin => "admin",
        Gate::AdminWhileApproving => "admin while approving",
    }
}

/// The panel's clock domain and priority: 0 to 255, as a number or its text; empty
/// leaves the domain and makes the priority automatic; over 255 or not a number refused.
#[test]
fn the_panels_clock_numbers_are_0_to_255() {
    let c = change_from_panel(&json!({"clock": {"domain": 7, "priority": "200"}}), false).unwrap();
    assert_eq!(
        (c.clock_domain, c.clock_priority),
        (Some(7), Some(Some(200)))
    );
    let c = change_from_panel(&json!({"clock": {"domain": "", "priority": null}}), false).unwrap();
    assert_eq!((c.clock_domain, c.clock_priority), (None, Some(None)));
    for bad in [
        json!({"clock": {"domain": 256}}),
        json!({"clock": {"priority": 300}}),
        json!({"clock": {"domain": "x"}}),
    ] {
        assert!(change_from_panel(&bad, false).is_err(), "{bad}");
    }
}

/// The clocks it may follow: a list of identities, however each is written; empty or null
/// lets it follow any again; one that can't be read is refused, not taken as any.
#[test]
fn the_clocks_leaders_are_identities() {
    let ids = "00-1d-c1-ff-fe-12-34-56, 1d4e000000000001";
    let want = Some(vec![
        [0, 0x1d, 0xc1, 0xff, 0xfe, 0x12, 0x34, 0x56],
        [0x1d, 0x4e, 0, 0, 0, 0, 0, 1],
    ]);
    let panel = |x: Value| change_from_panel(&json!({"clock": {"leader": x}}), false);
    assert_eq!(panel(json!(ids)).unwrap().clock_leader, want);
    assert_eq!(panel(json!("")).unwrap().clock_leader, Some(vec![]));
    assert_eq!(panel(json!(null)).unwrap().clock_leader, Some(vec![]));
    assert!(panel(json!("1d4e")).is_err());
    assert!(panel(json!(5)).is_err());
    let m = |v: &str| Element::new("set").with_attr("clock_leader", v);
    assert_eq!(change_from_request(&m(ids)).clock_leader, want);
    assert_eq!(change_from_message(&m("")).clock_leader, Some(vec![]));
}

/// A setting as pinned: (attribute, command-line names, JSON, TOML, gate).
type Row<'a> = (
    &'a str,
    Vec<&'a str>,
    Option<&'a str>,
    Option<&'a str>,
    &'a str,
);

/// As [`Row`], with the command-line names borrowed.
type WantRow<'a> = (
    &'a str,
    &'a [&'a str],
    Option<&'a str>,
    Option<&'a str>,
    &'a str,
);

/// Every row's names in each notation and who may change it, pinned: a rename or a
/// gate changed shows up here.
#[test]
fn every_setting_keeps_its_names_and_gate() {
    // (attribute, command-line names, JSON, TOML, gate)
    let want: &[WantRow<'_>] = &[
        ("name", &["name"], Some("name"), Some("name"), "anyone"),
        (
            "server",
            &["server"],
            Some("server"),
            Some("server"),
            "admin while approving",
        ),
        (
            "interface",
            &["interface"],
            Some("interface"),
            Some("interface"),
            "anyone",
        ),
        (
            "passphrase",
            &["passphrase"],
            Some("passphrase"),
            None,
            "admin while approving",
        ),
        (
            "require",
            &["require"],
            Some("require"),
            Some("require"),
            "anyone",
        ),
        (
            "lan_password",
            &["lan-password"],
            Some("lan_password"),
            Some("lan_password"),
            "admin while approving",
        ),
        (
            "panel_pin",
            &["panel-pin"],
            Some("panel_pin"),
            Some("panel_pin"),
            "anyone",
        ),
        (
            "panel_site_only",
            &[],
            None,
            Some("panel_site_only"),
            "anyone",
        ),
        ("site_lock", &[], None, Some("site_lock"), "anyone"),
        ("services_off", &[], None, Some("services_off"), "anyone"),
        (
            "auto_site",
            &["auto-site"],
            Some("auto_site"),
            Some("auto_site"),
            "anyone",
        ),
        (
            "keep_awake",
            &[],
            Some("keep_awake"),
            Some("keep_awake"),
            "anyone",
        ),
        (
            "approve_programs",
            &["approve-programs"],
            Some("approve_programs"),
            Some("approve_programs"),
            "admin",
        ),
        (
            "link_requests",
            &["link-requests"],
            Some("link_requests"),
            Some("link_requests"),
            "anyone",
        ),
        (
            "program_allow",
            &["program-allow"],
            Some("program"),
            Some("programs"),
            "admin",
        ),
        ("program_block", &["program-block"], None, None, "admin"),
        ("program_forget", &["program-forget"], None, None, "admin"),
        ("service_on", &["service-on"], None, None, "anyone"),
        ("service_off", &["service-off"], None, None, "anyone"),
        ("service_run", &[], None, None, "anyone"),
        ("service_stop", &[], None, None, "anyone"),
        (
            "clock",
            &["clock"],
            Some("clock/on"),
            Some("clock.on"),
            "anyone",
        ),
        (
            "clock_domain",
            &["clock-domain"],
            Some("clock/domain"),
            Some("clock.domain"),
            "anyone",
        ),
        (
            "clock_protocol",
            &["clock-protocol"],
            Some("clock/protocol"),
            Some("clock.protocol"),
            "anyone",
        ),
        (
            "clock_priority",
            &["clock-priority"],
            Some("clock/priority"),
            Some("clock.priority"),
            "anyone",
        ),
        (
            "clock_leader",
            &["clock-leader"],
            Some("clock/leader"),
            Some("clock.leader"),
            "anyone",
        ),
        (
            "audio_rate",
            &["audio-rate"],
            Some("audio_rate"),
            Some("audio_rate"),
            "anyone",
        ),
        (
            "video.",
            &[
                "video-threads",
                "video-parallel-decode",
                "video-encoding",
                "video-decoding",
                "video-ndi",
                "video-precision",
                "video-processor",
                "video-format",
            ],
            Some("video"),
            Some("video"),
            "anyone",
        ),
        (
            "audio.",
            &[
                "audio-mic",
                "audio-mic-name",
                "audio-mic-device",
                "audio-apps",
                "audio-speaker",
                "audio-speaker-name",
                "audio-x32",
                "audio-x32-name",
            ],
            Some("audio"),
            Some("audio"),
            "anyone",
        ),
        (
            "capture.",
            &["capture-screens", "capture-webcams"],
            Some("capture"),
            Some("capture"),
            "anyone",
        ),
        (
            "sitelink.",
            &[
                "sitelink-mode",
                "sitelink-limit",
                "sitelink-groups",
                "sitelink-sound",
            ],
            Some("sitelink"),
            Some("sitelink"),
            "anyone",
        ),
        (
            "aes67.",
            &["aes67-sends", "aes67-recvs"],
            Some("aes67"),
            Some("aes67"),
            "anyone",
        ),
        (
            "listen.",
            &[
                "listen-channels",
                "listen-port",
                "listen-title",
                "listen-kbps",
            ],
            Some("listen"),
            Some("listen"),
            "anyone",
        ),
        ("data.", &[], Some("data"), Some("data"), "anyone"),
        ("omt.", &[], Some("omt"), Some("omt"), "anyone"),
        (
            "captions.",
            &[],
            Some("captions"),
            Some("captions"),
            "anyone",
        ),
        (
            "netaudio.",
            &[
                "netaudio-on",
                "netaudio-device",
                "netaudio-channels",
                "netaudio-latency",
                "netaudio-receivers-latency",
                "netaudio-interface",
                "netaudio-desk",
                "netaudio-read-only",
                "netaudio-locked",
                "netaudio-controllers",
                "netaudio-desk-name",
                "netaudio-desk-block",
                "netaudio-desk-outputs",
            ],
            Some("netaudio"),
            Some("netaudio"),
            "anyone",
        ),
        (
            "routers.",
            &["routers", "route"],
            Some("routers"),
            Some("routers"),
            "anyone",
        ),
        (
            "sitemanager.",
            &[
                "sitemanager-on",
                "sitemanager-port",
                "sitemanager-http-port",
                "sitemanager-quic-port",
                "sitemanager-password",
            ],
            Some("sitemanager"),
            Some("sitemanager"),
            "admin",
        ),
        (
            "apps.",
            &[
                "apps-switcher",
                "apps-mixer",
                "apps-display",
                "apps-display-boot",
                "apps-restart-window",
            ],
            Some("apps"),
            Some("apps"),
            "anyone",
        ),
        (
            "sites.",
            &["sites-auto-switch", "sites-switch-after", "sites-max"],
            Some("sites"),
            Some("sites"),
            "anyone",
        ),
    ];
    let have: Vec<Row<'_>> = ROWS
        .iter()
        .map(|r| {
            (
                r.attr,
                r.cli.iter().map(|(n, _)| *n).collect(),
                r.json,
                r.toml,
                gate_name(r.gate),
            )
        })
        .collect();
    let want: Vec<Row<'_>> = want
        .iter()
        .map(|(a, c, j, t, g)| (*a, c.to_vec(), *j, *t, *g))
        .collect();
    assert_eq!(have, want);
    // A single setting's command-line name sends its attribute; a table's, a member.
    for r in ROWS {
        for (_, a) in r.cli {
            match r.kind {
                Kind::One => assert_eq!(*a, r.attr),
                Kind::Table { .. } => assert!(a.starts_with(r.attr), "{a}"),
            }
        }
    }
}

/// No name is used twice in one notation.
#[test]
fn no_name_twice() {
    let mut seen = std::collections::BTreeSet::new();
    for (n, _) in ROWS.iter().flat_map(|r| r.cli.iter()) {
        assert!(seen.insert(format!("cli {n}")), "cli {n}");
    }
    for r in ROWS {
        assert!(seen.insert(format!("attr {}", r.attr)), "attr {}", r.attr);
        if let Some(j) = r.json {
            assert!(seen.insert(format!("json {j}")), "json {j}");
        }
        if let Some(t) = r.toml {
            assert!(seen.insert(format!("toml {t}")), "toml {t}");
        }
    }
}

/// Every name the command line took before the table still sends the same attribute,
/// and no other is taken.
#[test]
fn the_command_line_names_are_the_old_ones() {
    let old: &[(&str, &str)] = &[
        ("name", "name"),
        ("server", "server"),
        ("interface", "interface"),
        ("require", "require"),
        ("passphrase", "passphrase"),
        ("clock", "clock"),
        ("lan-password", "lan_password"),
        ("auto-site", "auto_site"),
        ("video-threads", "video.threads"),
        ("video-parallel-decode", "video.parallel_decode"),
        ("video-encoding", "video.encoding"),
        ("video-decoding", "video.decoding"),
        ("video-ndi", "video.ndi"),
        ("video-precision", "video.precision"),
        ("video-processor", "video.processor"),
        ("video-format", "video.format"),
        ("audio-mic", "audio.mic"),
        ("audio-mic-name", "audio.mic_name"),
        ("audio-mic-device", "audio.mic_device"),
        ("audio-apps", "audio.apps"),
        ("audio-speaker", "audio.speaker"),
        ("audio-speaker-name", "audio.speaker_name"),
        ("audio-x32", "audio.x32"),
        ("audio-x32-name", "audio.x32_name"),
        ("approve-programs", "approve_programs"),
        ("link-requests", "link_requests"),
        ("program-allow", "program_allow"),
        ("program-block", "program_block"),
        ("program-forget", "program_forget"),
        ("capture-screens", "capture.screens"),
        ("capture-webcams", "capture.webcams"),
        ("sitelink-mode", "sitelink.mode"),
        ("sitelink-limit", "sitelink.limit"),
        ("sitelink-groups", "sitelink.groups"),
        ("sitelink-sound", "sitelink.sound"),
        ("aes67-sends", "aes67.sends"),
        ("aes67-recvs", "aes67.recvs"),
        ("listen-channels", "listen.channels"),
        ("listen-port", "listen.port"),
        ("listen-title", "listen.title"),
        ("listen-kbps", "listen.kbps"),
        ("routers", "routers.list"),
        ("route", "routers.route"),
        ("sitemanager-on", "sitemanager.on"),
        ("sitemanager-port", "sitemanager.port"),
        ("sitemanager-http-port", "sitemanager.http_port"),
        ("sitemanager-quic-port", "sitemanager.quic_port"),
        ("sitemanager-password", "sitemanager.password"),
        ("netaudio-on", "netaudio.on"),
        ("netaudio-device", "netaudio.device"),
        ("netaudio-channels", "netaudio.channels"),
        ("netaudio-latency", "netaudio.latency"),
        ("netaudio-receivers-latency", "netaudio.receivers_latency"),
        ("netaudio-interface", "netaudio.interface"),
        ("netaudio-desk", "netaudio.desk"),
        ("netaudio-read-only", "netaudio.read_only"),
        ("netaudio-locked", "netaudio.locked"),
        ("netaudio-controllers", "netaudio.controllers"),
        ("netaudio-desk-name", "netaudio.desk_name"),
        ("netaudio-desk-block", "netaudio.desk_block"),
        ("netaudio-desk-outputs", "netaudio.desk_outputs"),
        ("apps-switcher", "apps.switcher"),
        ("apps-mixer", "apps.mixer"),
        ("apps-display", "apps.display"),
        ("apps-display-boot", "apps.display_boot"),
        ("apps-restart-window", "apps.restart_window"),
        ("panel-pin", "panel_pin"),
        ("service-on", "service_on"),
        ("service-off", "service_off"),
        ("clock-domain", "clock_domain"),
        ("clock-protocol", "clock_protocol"),
        ("audio-rate", "audio_rate"),
        ("clock-priority", "clock_priority"),
        ("clock-leader", "clock_leader"),
        ("sites-auto-switch", "sites.auto_switch"),
        ("sites-switch-after", "sites.switch_after"),
        ("sites-max", "sites.max"),
    ];
    for (cli, attr) in old {
        assert_eq!(cli_setting(cli), Some(*attr), "{cli}");
    }
    assert_eq!(ROWS.iter().map(|r| r.cli.len()).sum::<usize>(), old.len());
    assert_eq!(cli_setting("video.threads"), None);
    assert_eq!(cli_setting("confirm"), None);
}

/// The settings only an administrator may change are those both old lists named: a
/// program's request (setting.rs `req_set`) and a panel session a program opened
/// (panel/changes.rs).
#[test]
fn the_administrators_settings_are_the_old_ones() {
    let admin: Vec<&str> = ROWS
        .iter()
        .filter(|r| r.gate == Gate::Admin)
        .map(|r| r.attr)
        .collect();
    assert_eq!(
        admin,
        [
            "approve_programs",
            "program_allow",
            "program_block",
            "program_forget",
            "sitemanager."
        ]
    );
    let approving: Vec<&str> = ROWS
        .iter()
        .filter(|r| r.gate == Gate::AdminWhileApproving)
        .map(|r| r.attr)
        .collect();
    assert_eq!(approving, ["server", "passphrase", "lan_password"]);
    let panel: std::collections::BTreeSet<&str> = ROWS
        .iter()
        .filter(|r| r.gate != Gate::Anyone)
        .filter_map(|r| r.json)
        .collect();
    assert_eq!(
        panel,
        std::collections::BTreeSet::from([
            "approve_programs",
            "program",
            "lan_password",
            "passphrase",
            "server",
            "sitemanager",
        ])
    );
    // A request: as the old check read it.
    let m = |k: &str| Element::new("set").with_attr(k, "x");
    for k in [
        "approve_programs",
        "program_allow",
        "program_block",
        "program_forget",
    ] {
        assert!(needs_admin(&m(k), || false), "{k}");
    }
    assert!(needs_admin(&m("sitemanager.password"), || false));
    assert!(needs_admin(&m("sitemanager.on"), || false));
    for k in ["lan_password", "passphrase", "server"] {
        assert!(!needs_admin(&m(k), || false), "{k}");
        assert!(needs_admin(&m(k), || true), "{k}");
    }
    for k in [
        "name",
        "panel_pin",
        "require",
        "video.threads",
        "sites.max",
        "service_on",
    ] {
        assert!(!needs_admin(&m(k), || true), "{k}");
    }
    // A limited panel session: each of the six refused, the rest taken.
    for k in [
        "approve_programs",
        "program",
        "lan_password",
        "passphrase",
        "server",
        "sitemanager",
    ] {
        let mut v = json!({});
        v[k] = json!(null);
        assert!(change_from_panel(&v, true).is_err(), "{k}");
    }
    assert!(change_from_panel(&json!({"name": "A", "clock": {"on": true}}), true).is_ok());
}

/// Every field of a change is reached by the table or named here as set elsewhere: a
/// field added to `Change` fails to build this test until it is placed.
#[test]
fn every_field_of_a_change_has_its_place() {
    let Change {
        name: _,              // name
        approve_programs: _,  // approve_programs
        link_requests: _,     // link_requests
        program: _,           // program_allow, program_block, program_forget
        server: _,            // server
        interface: _,         // interface
        passphrase: _,        // passphrase
        require: _,           // require
        lan_password: _,      // lan_password (in clear)
        lan_password_hash: _, // lan_password (the Site Manager's)
        panel_pin: _,         // panel_pin (in clear)
        panel_pin_hash: _,    // panel_pin (the Site Manager's)
        panel_site_only: _,   // panel_site_only
        from_site: _,         // not a setting: who made the change
        site_lock: _,         // site_lock
        services_off: _,      // services_off
        auto_site: _,         // auto_site
        video: _,
        audio: _,
        capture: _,
        sitelink: _,
        aes67: _,
        listen: _,
        data: _,
        omt: _,
        captions: _,
        netaudio: _,
        routers: _,
        sitemanager: _,
        apps: _,
        sites: _,          // the tables, by prefix
        service: _,        // service_on, service_off
        service_now: _,    // service_run, service_stop
        service_auto: _,   // the panel's service command (panel/commands.rs), not a setting
        keep_awake: _,     // keep_awake
        clock: _,          // clock
        clock_domain: _,   // clock_domain
        clock_protocol: _, // clock_protocol
        clock_priority: _, // clock_priority
        clock_leader: _,   // clock_leader
        audio_rate: _,     // audio_rate
    } = Change::default();
}

/// Every setting a site's message takes is dropped from its pushed values by a change
/// made here, but the lock (a change here never carries it) and the services (kept
/// per service).
#[test]
fn what_a_site_pushes_a_change_here_takes_over() {
    for r in ROWS {
        let from_site = !matches!(r.site, ByAttr::No);
        let pushed = !matches!(r.pushed, Pushed::No);
        let apart = ["site_lock", "service_on", "service_off"].contains(&r.attr);
        assert_eq!(from_site && !apart, pushed, "{}", r.attr);
    }
}

/// Every key of the settings document the Node owns is a row's, or one the document
/// can't change.
#[test]
fn every_document_key_has_a_row() {
    let tops: std::collections::BTreeSet<&str> = ROWS
        .iter()
        .filter_map(|r| r.toml)
        .map(|t| t.split('.').next().unwrap_or(t))
        .chain(NODE_FIXED_KEYS)
        .collect();
    let keys: std::collections::BTreeSet<&str> = NODE_KEYS.into_iter().collect();
    assert_eq!(tops, keys);
    // A row with a document key and no difference of its own is fixed or taken apart.
    for r in ROWS {
        if let (Some(t), ByDocument::No) = (r.toml, &r.document) {
            assert!(
                NODE_FIXED_KEYS.contains(&t)
                    || ["lan_password", "panel_pin", "programs"].contains(&t),
                "{t}"
            );
        }
    }
}

// The five places as they were before the table (2026-12-09), kept to compare with.

fn old_prefixed(m: &Element, prefix: &str) -> Vec<(String, String)> {
    m.attrs
        .iter()
        .filter_map(|(k, v)| Some((k.strip_prefix(prefix)?.to_owned(), v.clone())))
        .collect()
}

fn old_service(m: &Element, on: &str, off: &str) -> Option<(String, bool)> {
    m.attr(on)
        .map(|id| (id.to_owned(), true))
        .or_else(|| m.attr(off).map(|id| (id.to_owned(), false)))
}

fn old_from_message(m: &Element) -> Change {
    Change {
        name: m.attr("name").map(str::to_owned),
        interface: m
            .attr("interface")
            .map(|v| Some(v.to_owned()).filter(|v| !v.is_empty())),
        require: m
            .attr("require")
            .map(|v| idn_common::text::parse_on_off(v) == Some(true)),
        lan_password_hash: m
            .attr("lan_password")
            .map(|v| Some(v.to_owned()).filter(|v| !v.is_empty())),
        panel_pin_hash: m
            .attr("panel_pin")
            .map(|v| Some(v.to_owned()).filter(|v| !v.is_empty())),
        panel_site_only: m
            .attr("panel_site_only")
            .map(|v| idn_common::text::parse_on_off(v) == Some(true)),
        from_site: true,
        site_lock: m
            .attr("site_lock")
            .map(|v| idn_common::text::parse_on_off(v) == Some(true)),
        services_off: m.attr("services_off").map(str::to_owned),
        approve_programs: m
            .attr("approve_programs")
            .map(|v| idn_common::text::parse_on_off(v) == Some(true)),
        video: old_prefixed(m, "video."),
        audio: old_prefixed(m, "audio."),
        capture: old_prefixed(m, "capture."),
        sitelink: old_prefixed(m, "sitelink."),
        aes67: old_prefixed(m, "aes67."),
        listen: old_prefixed(m, "listen."),
        data: old_prefixed(m, "data."),
        omt: old_prefixed(m, "omt."),
        captions: old_prefixed(m, "captions."),
        netaudio: old_prefixed(m, "netaudio."),
        routers: old_prefixed(m, "routers."),
        sitemanager: Vec::new(),
        apps: old_prefixed(m, "apps."),
        service: old_service(m, "service_on", "service_off"),
        clock: m.attr("clock").map(|v| !idn_common::switches::says_off(v)),
        clock_domain: m.attr("clock_domain").and_then(|v| v.parse().ok()),
        clock_protocol: m
            .attr("clock_protocol")
            .and_then(idn_open_protocol::ptp::Protocol::parse),
        clock_priority: m.attr("clock_priority").map(|v| v.parse().ok()),
        clock_leader: m.attr("clock_leader").and_then(|v| parse_leaders(v).ok()),
        audio_rate: m
            .attr("audio_rate")
            .map(idn_open_protocol::node::rate::parse),
        ..Default::default()
    }
}

fn old_from_request(m: &Element) -> Change {
    let opt = |k: &str| {
        m.attr(k)
            .map(|v| Some(v.to_owned()).filter(|v| !v.is_empty()))
    };
    Change {
        name: m.attr("name").map(str::to_owned),
        server: opt("server"),
        interface: opt("interface"),
        passphrase: opt("passphrase"),
        require: m
            .attr("require")
            .map(|v| idn_common::text::parse_on_off(v) == Some(true)),
        lan_password: opt("lan_password"),
        lan_password_hash: None,
        panel_pin: m.attr("panel_pin").map(|v| Some(v.to_owned())),
        panel_pin_hash: None,
        panel_site_only: None,
        from_site: false,
        site_lock: None,
        services_off: None,
        auto_site: m
            .attr("auto_site")
            .map(|v| !idn_common::switches::says_off(v)),
        video: old_prefixed(m, "video."),
        audio: old_prefixed(m, "audio."),
        capture: old_prefixed(m, "capture."),
        sitelink: old_prefixed(m, "sitelink."),
        aes67: old_prefixed(m, "aes67."),
        listen: old_prefixed(m, "listen."),
        data: old_prefixed(m, "data."),
        omt: old_prefixed(m, "omt."),
        captions: old_prefixed(m, "captions."),
        netaudio: old_prefixed(m, "netaudio."),
        routers: old_prefixed(m, "routers."),
        sitemanager: old_prefixed(m, "sitemanager."),
        apps: old_prefixed(m, "apps."),
        sites: old_prefixed(m, "sites."),
        service: old_service(m, "service_on", "service_off"),
        service_now: old_service(m, "service_run", "service_stop"),
        service_auto: None,
        keep_awake: None,
        clock: m.attr("clock").map(|v| !idn_common::switches::says_off(v)),
        clock_domain: m.attr("clock_domain").and_then(|v| v.parse().ok()),
        clock_protocol: m
            .attr("clock_protocol")
            .and_then(idn_open_protocol::ptp::Protocol::parse),
        clock_priority: m.attr("clock_priority").map(|v| v.parse().ok()),
        clock_leader: m.attr("clock_leader").and_then(|v| parse_leaders(v).ok()),
        audio_rate: m
            .attr("audio_rate")
            .map(idn_open_protocol::node::rate::parse),
        approve_programs: m
            .attr("approve_programs")
            .map(|v| idn_common::text::parse_on_off(v) == Some(true)),
        link_requests: m
            .attr("link_requests")
            .map(|v| idn_common::text::parse_on_off(v) == Some(true)),
        // (The program's name is filled by the caller in both.)
        program: ["allow", "block", "forget"].iter().find_map(|a| {
            let path = m.attr(&format!("program_{a}"))?;
            Some((a.to_string(), path.to_owned(), String::new()))
        }),
    }
}

fn old_from_panel(v: &Value) -> Result<Change, String> {
    let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_owned);
    let opt = |k: &str| {
        v.get(k)
            .map(|x| x.as_str().map(str::to_owned).filter(|x| !x.is_empty()))
    };
    let edits = |k: &str| -> Vec<(String, String)> {
        v.get(k)
            .and_then(Value::as_object)
            .map(|o| {
                o.iter()
                    .map(|(k, x)| {
                        let x = match x {
                            Value::String(t) => t.clone(),
                            Value::Null => String::new(),
                            Value::Bool(b) => if *b { "on" } else { "off" }.to_owned(),
                            other => other.to_string(),
                        };
                        (k.clone(), x)
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    // The clock's numbers: 0 to 255 (or its text), null or empty none, else refused
    // (before the rate, as the table's rows come).
    let byte = |p: &str, what: &str| -> Result<Option<Option<u8>>, String> {
        let Some(x) = v.pointer(p) else {
            return Ok(None);
        };
        let n = match x {
            Value::Null => return Ok(Some(None)),
            Value::String(t) if t.trim().is_empty() => return Ok(Some(None)),
            Value::String(t) => t.trim().parse::<u64>().ok(),
            Value::Number(n) => n.as_u64(),
            _ => None,
        };
        match n.and_then(|n| u8::try_from(n).ok()) {
            Some(b) => Ok(Some(Some(b))),
            None => Err(format!("{what}: a number from 0 to 255")),
        }
    };
    let clock_domain = byte("/clock/domain", "clock domain")?.flatten();
    let clock_protocol = v
        .pointer("/clock/protocol")
        .and_then(Value::as_str)
        .and_then(idn_open_protocol::ptp::Protocol::parse);
    let clock_priority = byte("/clock/priority", "clock priority")?;
    let clock_leader = match v.pointer("/clock/leader") {
        None => None,
        Some(Value::Null) => Some(Vec::new()),
        Some(x) => Some(parse_leaders(x.as_str().ok_or("clock leader")?)?),
    };
    let audio_rate = match v.get("audio_rate") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(Value::String(t)) if t.trim().is_empty() => Some(None),
        Some(r) => {
            let hz = match r {
                Value::Number(n) => n
                    .as_u64()
                    .and_then(|n| u32::try_from(n).ok())
                    .filter(|&n| idn_open_protocol::node::rate::valid(n)),
                Value::String(t) => idn_open_protocol::node::rate::parse(t),
                _ => None,
            };
            match hz {
                Some(h) => Some(Some(h)),
                None => {
                    return Err("audio_rate: 44100, 48000 or 96000 (empty: the site's)".into());
                }
            }
        }
    };
    Ok(Change {
        name: s("name"),
        server: opt("server"),
        interface: opt("interface"),
        passphrase: opt("passphrase"),
        require: v.get("require").and_then(Value::as_bool),
        lan_password: opt("lan_password"),
        panel_pin: opt("panel_pin"),
        auto_site: v.get("auto_site").and_then(Value::as_bool),
        video: edits("video"),
        audio: edits("audio"),
        capture: edits("capture"),
        sitelink: edits("sitelink"),
        aes67: edits("aes67"),
        listen: edits("listen"),
        data: edits("data"),
        omt: edits("omt"),
        captions: edits("captions"),
        netaudio: edits("netaudio"),
        routers: edits("routers"),
        sitemanager: edits("sitemanager"),
        apps: edits("apps"),
        sites: edits("sites"),
        keep_awake: v.get("keep_awake").and_then(Value::as_bool),
        clock: v.pointer("/clock/on").and_then(Value::as_bool),
        clock_domain,
        clock_protocol,
        clock_priority,
        clock_leader,
        audio_rate,
        approve_programs: v.get("approve_programs").and_then(Value::as_bool),
        link_requests: v.get("link_requests").and_then(Value::as_bool),
        program: v.get("program").and_then(|p| {
            let t = |k: &str| p.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
            let path = t("path");
            (!path.is_empty()).then(|| (t("action"), path, t("app")))
        }),
        ..Default::default()
    })
}

fn old_document_diff(now: &Settings, want: &Settings) -> Change {
    let mut c = Change::default();
    if want.name != now.name {
        c.name = Some(want.name.clone());
    }
    if want.server != now.server {
        c.server = Some(want.server.clone());
    }
    if want.interface != now.interface {
        c.interface = Some(want.interface.clone());
    }
    c.require = flag(now.require, want.require);
    c.auto_site = flag(now.auto_site, want.auto_site);
    c.keep_awake = flag(now.keep_awake, want.keep_awake);
    c.approve_programs = flag(now.approve_programs, want.approve_programs);
    c.link_requests = flag(now.link_requests, want.link_requests);
    if want.audio_rate != now.audio_rate {
        c.audio_rate = Some(want.audio_rate);
    }
    if want.services_off != now.services_off {
        c.services_off = Some(want.services_off.text());
    }
    c.clock = flag(now.clock.on, want.clock.on);
    if want.clock.domain != now.clock.domain {
        c.clock_domain = Some(want.clock.domain);
    }
    if want.clock.protocol != now.clock.protocol {
        c.clock_protocol = Some(want.clock.protocol);
    }
    if want.clock.priority1 != now.clock.priority1 {
        c.clock_priority = Some(want.clock.priority1);
    }
    if want.clock.leaders != now.clock.leaders {
        c.clock_leader = Some(want.clock.leaders.clone());
    }
    let on_off = |b: bool| if b { "on" } else { "off" }.to_owned();
    if want.sites.auto_switch != now.sites.auto_switch {
        c.sites
            .push(("auto_switch".into(), on_off(want.sites.auto_switch)));
    }
    if want.sites.switch_after != now.sites.switch_after {
        c.sites
            .push(("switch_after".into(), want.sites.switch_after.to_string()));
    }
    if want.sites.max != now.sites.max {
        c.sites.push(("max".into(), want.sites.max.to_string()));
    }
    use idn_node_support::bridges as br;
    c.video = table_edits(
        &now.video,
        &want.video,
        &idn_open_protocol::node::video::KEYS,
    );
    c.audio = table_edits(&now.audio, &want.audio, &br::AUDIO_KEYS);
    c.capture = table_edits(&now.capture, &want.capture, &["screens", "webcams"]);
    c.sitelink = table_edits(&now.sitelink, &want.sitelink, &br::SITELINK_KEYS);
    c.aes67 = table_edits(&now.aes67, &want.aes67, &br::AES67_KEYS);
    c.listen = table_edits(&now.listen, &want.listen, &br::LISTEN_KEYS);
    c.data = table_edits(&now.data, &want.data, &br::DATA_KEYS);
    c.omt = table_edits(&now.omt, &want.omt, &br::OMT_KEYS);
    c.captions = table_edits(&now.captions, &want.captions, &br::CAPTIONS_KEYS);
    c.netaudio = table_edits(&now.netaudio, &want.netaudio, &br::NETAUDIO_KEYS);
    c.routers = table_edits(&now.routers, &want.routers, &br::ROUTERS_KEYS);
    c.sitemanager = table_edits(&now.sitemanager, &want.sitemanager, &br::SITE_MANAGER_KEYS);
    c.apps = table_edits(&now.apps, &want.apps, &br::APPS_KEYS);
    c
}

fn old_keys(p: &Prepared) -> Vec<String> {
    let c = &p.c;
    let mut k: Vec<String> = Vec::new();
    let mut one = |on: bool, name: &str| {
        if on {
            k.push(name.to_owned());
        }
    };
    one(c.name.is_some(), "name");
    one(c.interface.is_some(), "interface");
    one(c.require.is_some(), "require");
    one(p.lan_hash.is_some(), "lan_password");
    one(p.pin_hash.is_some(), "panel_pin");
    one(c.panel_site_only.is_some(), "panel_site_only");
    one(c.services_off.is_some(), "services_off");
    one(c.approve_programs.is_some(), "approve_programs");
    one(c.clock.is_some(), "clock");
    one(c.clock_domain.is_some(), "clock_domain");
    one(c.clock_protocol.is_some(), "clock_protocol");
    one(c.clock_priority.is_some(), "clock_priority");
    one(c.clock_leader.is_some(), "clock_leader");
    one(c.audio_rate.is_some(), "audio_rate");
    for (prefix, edits) in [
        ("video.", &c.video),
        ("audio.", &c.audio),
        ("capture.", &c.capture),
        ("sitelink.", &c.sitelink),
        ("aes67.", &c.aes67),
        ("listen.", &c.listen),
        ("data.", &c.data),
        ("omt.", &c.omt),
        ("captions.", &c.captions),
        ("netaudio.", &c.netaudio),
        ("routers.", &c.routers),
        ("apps.", &c.apps),
    ] {
        k.extend(edits.iter().map(|(x, _)| format!("{prefix}{x}")));
    }
    k
}

/// Every attribute any notation knows, with a value, in a mixed order.
fn every_attr(values: &[&str]) -> Vec<Element> {
    let mut names: Vec<String> = Vec::new();
    for r in ROWS {
        match r.kind {
            Kind::One => names.push(r.attr.to_owned()),
            Kind::Table { .. } => {
                names.extend(r.cli.iter().map(|(_, a)| (*a).to_owned()));
                names.push(format!("{}unknown", r.attr));
            }
        }
    }
    for extra in [
        "data.on",
        "omt.sends",
        "captions.on",
        "id",
        "confirm",
        "nonsense",
    ] {
        names.push(extra.to_owned());
    }
    values
        .iter()
        .map(|v| {
            names
                .iter()
                .fold(Element::new("set"), |e, k| e.with_attr(k, v))
        })
        .collect()
}

/// Values to try each attribute with: empty, switches either way, numbers, rates,
/// protocols and words that are none of them.
const VALUES: [&str; 12] = [
    "", "true", "false", "on", "off", "4", "300", "48000", "v1", "both", "maybe", "-",
];

/// A request and a site's message, every attribute given with each value, and with
/// each attribute alone: the same change as before the table.
#[test]
fn requests_and_messages_make_the_old_changes() {
    let mut ms = every_attr(&VALUES);
    for r in ROWS {
        for v in VALUES {
            let k = match r.kind {
                Kind::One => r.attr.to_owned(),
                Kind::Table { .. } => format!("{}x", r.attr),
            };
            ms.push(Element::new("set").with_attr(&k, v));
        }
    }
    // Two program actions, two service switches: the first in the old order wins.
    ms.push(
        Element::new("set")
            .with_attr("program_forget", "/a")
            .with_attr("program_block", "/b"),
    );
    ms.push(
        Element::new("set")
            .with_attr("service_off", "mic")
            .with_attr("service_on", "speaker")
            .with_attr("service_stop", "x")
            .with_attr("service_run", "y"),
    );
    for m in &ms {
        assert_eq!(
            format!("{:?}", change_from_request(m)),
            format!("{:?}", old_from_request(m)),
            "request {}",
            m.to_xml()
        );
        assert_eq!(
            format!("{:?}", change_from_message(m)),
            format!("{:?}", old_from_message(m)),
            "message {}",
            m.to_xml()
        );
    }
}

/// A panel body's value of another type than its setting's is refused by its key, and so is
/// a body or a table that isn't an object (a password given as a number cleared it, a
/// switch given as a text was answered as changed); null clears what is optional.
#[test]
fn the_panels_values_have_their_settings_type() {
    for (bad, key) in [
        (json!([]), "settings"),
        (json!("x"), "settings"),
        (json!(null), "settings"),
        (json!({"clock": 3}), "clock"),
        (json!({"clock": {"on": "yes"}}), "clock.on"),
        (json!({"clock": {"protocol": "v9"}}), "clock protocol"),
        (json!({"video": 5}), "video"),
        (json!({"sitemanager": []}), "sitemanager"),
        (json!({"name": 5}), "name"),
        (json!({"server": 5}), "server"),
        (json!({"interface": false}), "interface"),
        (json!({"passphrase": 1234}), "passphrase"),
        (json!({"lan_password": 12_345_678}), "lan_password"),
        (json!({"panel_pin": 2468}), "panel_pin"),
        (json!({"require": "on"}), "require"),
        (json!({"auto_site": 0}), "auto_site"),
        (json!({"program": "/p"}), "program"),
        (json!({"program": {"action": "allow"}}), "program"),
    ] {
        let e = change_from_panel(&bad, false).unwrap_err();
        assert_eq!(e.code, Code::BadRequest, "{bad}");
        assert!(e.text.contains(key), "{bad}: {}", e.text);
        assert!(!e.text.contains("12345678"), "{}", e.text);
    }
    let c = change_from_panel(
        &json!({"lan_password": null, "panel_pin": null, "passphrase": null, "server": "",
            "interface": null, "name": null, "require": null, "video": null}),
        false,
    )
    .unwrap();
    assert_eq!(c.lan_password, Some(None));
    assert_eq!(c.panel_pin, Some(None));
    assert_eq!(c.passphrase, Some(None));
    assert_eq!(c.server, Some(None));
    assert_eq!(c.interface, Some(None));
    assert!(c.name.is_none() && c.require.is_none() && c.video.is_empty());
}

/// The panel's bodies: each key with each kind of value, all of them at once: those taken
/// make the same change as before the table.
#[test]
fn panel_bodies_make_the_old_changes() {
    let values = [
        json!(null),
        json!(""),
        json!("text"),
        json!(true),
        json!(false),
        json!(7),
        json!(48000),
        json!(300),
        json!("96000"),
        json!("v1"),
        json!({"threads": 4, "mic": true, "x": null, "y": "t"}),
        json!({"action": "block", "path": "/p", "app": "A"}),
        json!({"path": ""}),
        json!([1, 2]),
    ];
    let keys = [
        "name",
        "server",
        "interface",
        "passphrase",
        "require",
        "lan_password",
        "panel_pin",
        "panel_site_only",
        "site_lock",
        "auto_site",
        "keep_awake",
        "video",
        "audio",
        "capture",
        "sitelink",
        "aes67",
        "listen",
        "data",
        "omt",
        "captions",
        "netaudio",
        "routers",
        "sitemanager",
        "apps",
        "sites",
        "audio_rate",
        "approve_programs",
        "link_requests",
        "program",
        "service",
    ];
    let clock_keys = ["on", "domain", "protocol", "priority", "leader"];
    let mut bodies = vec![json!({}), json!([]), json!("x"), json!({"clock": 3})];
    for x in &values {
        let mut all = json!({});
        let mut clock = json!({});
        for k in keys {
            let mut one = json!({});
            one[k] = x.clone();
            bodies.push(one);
            all[k] = x.clone();
        }
        for k in clock_keys {
            let mut one = json!({"clock": {}});
            one["clock"][k] = x.clone();
            bodies.push(one);
            clock[k] = x.clone();
        }
        all["clock"] = clock;
        bodies.push(all);
    }
    let mut taken = 0;
    for b in &bodies {
        let Ok(new) = change_from_panel(b, false) else {
            continue;
        };
        taken += 1;
        let old = old_from_panel(b).map(|c| format!("{c:?}"));
        assert_eq!(Ok(format!("{new:?}")), old, "{b}");
    }
    assert!(taken > 40, "{taken}");
}

/// A settings document's difference: every setting changed, and none.
#[test]
fn a_documents_difference_is_the_old_one() {
    let now = Settings::defaults();
    let mut want = now.clone();
    want.name = "OTHER".into();
    want.server = Some("10.0.0.5:29202".into());
    want.interface = Some("10.0.0.9".into());
    want.require = !now.require;
    want.auto_site = !now.auto_site;
    want.keep_awake = !now.keep_awake;
    want.approve_programs = !now.approve_programs;
    want.link_requests = !now.link_requests;
    want.audio_rate = Some(96_000);
    want.services_off = ServicesOff::parse("mic");
    want.clock.on = !now.clock.on;
    want.clock.domain = 9;
    want.clock.protocol = idn_open_protocol::ptp::Protocol::V1;
    want.clock.priority1 = Some(3);
    want.clock.leaders = vec![[1; 8]];
    want.sites.auto_switch = !now.sites.auto_switch;
    want.sites.switch_after = 600;
    want.sites.max = 3;
    want.video.threads = Some(4);
    want.audio.mic = true;
    want.data.on = true;
    want.apps.mixer = true;
    want.sitemanager.on = true;
    for (a, b) in [(&now, &want), (&want, &now), (&now, &now)] {
        let mut c = Change::default();
        document_diff(a, b, &mut c);
        assert_eq!(format!("{c:?}"), format!("{:?}", old_document_diff(a, b)));
    }
}

/// The pushed values a change made here drops: the same keys as before the table.
#[test]
fn a_change_here_drops_the_old_keys() {
    let now = Settings::defaults();
    let hash = idn_web::hash_password("eight888").unwrap();
    let c = Change {
        lan_password_hash: Some(Some(hash.clone())),
        panel_pin_hash: Some(Some(hash)),
        from_site: true,
        ..change_from_message(&every_attr(&["4"])[0])
    };
    let p = Prepared::new(c, &now).unwrap();
    assert_eq!(pushed_keys(&p), old_keys(&p));
    assert!(pushed_keys(&p).contains(&"video.threads".to_owned()));
    let none = Prepared::new(Change::default(), &now).unwrap();
    assert_eq!(pushed_keys(&none), old_keys(&none));
    assert!(pushed_keys(&none).is_empty());
}

/// The values refused before anything is done: as the two old checks said.
#[test]
fn the_old_values_are_refused() {
    let m = |k: &str, v: &str| Element::new("set").with_attr(k, v);
    assert_eq!(
        refused(&m("clock_protocol", "v3")),
        Err("clock_protocol: auto, v2, v1 or both")
    );
    assert_eq!(refused(&m("clock_protocol", "both")), Ok(()));
    assert!(refused(&m("clock_leader", "desk")).is_err());
    assert_eq!(refused(&m("clock_leader", "")), Ok(()));
    assert_eq!(
        refused(&m("audio_rate", "22050")),
        Err("audio_rate: 44100, 48000 or 96000 (empty: the site's)")
    );
    assert_eq!(refused(&m("audio_rate", "")), Ok(()));
    assert_eq!(refused(&m("audio_rate", "48000")), Ok(()));
    // Both wrong: the protocol's answer first.
    let both = m("audio_rate", "1").with_attr("clock_protocol", "x");
    assert_eq!(refused(&both), Err("clock_protocol: auto, v2, v1 or both"));
}
