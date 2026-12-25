use super::*;

/// A service switched off that is no service now (`routers`, from before the Node ran
/// its routers itself) is dropped as the settings load; the others stay.
#[test]
fn services_off_of_no_service_are_dropped_on_load() {
    let dir = idn_common::testing::TempDir::new("idn-node-services-off");
    let p = dir.join(SETTINGS_FILE);
    std::fs::write(
        &p,
        "name = \"PC\"\nservices_off = [\"routers\", \"mixer\"]\n[routers]\nlist = \"Lobby=\"\n",
    )
    .unwrap();
    let s = Settings::load(&p);
    assert!(
        !s.services_off.0.contains("routers"),
        "{:?}",
        s.services_off
    );
    assert!(s.services_off.0.contains("mixer"), "{:?}", s.services_off);
}

/// The media folder is the service's own from the first moment: the user's, indexed and
/// given an archive first, was the library's until the service said it was one.
#[test]
fn a_services_library_never_opens_in_the_users_folder() {
    let dir = idn_common::testing::TempDir::new("idn-node-service-media");
    let services = idn_common::testing::TempDir::new("idn-node-service-media-own");
    let mut s = Settings::defaults();
    s.auto_site = false;
    s.data.library = true;
    s.save(&dir.join(SETTINGS_FILE)).unwrap();
    let own = services.join("media");
    let core = NodeCore::start_in(dir.path(), true, own.clone()).unwrap();
    assert!(core.runs_as_service() && core.media.library());
    assert_eq!(core.media.dir(), own);
    assert!(own.is_dir());
    assert!(!dir.join("media").exists());
}

/// The Node's own routers (§N.29): each running one is an output under the Node's own
/// entry among the programs (the status and the report list it), a failed one isn't; the
/// status says how each is doing; none left, the entry goes.
#[test]
fn the_nodes_own_routers_are_registered_and_reported() {
    let dir = idn_common::testing::TempDir::new("idn-node-own-routers");
    let core = NodeCore::start(dir.path()).unwrap();
    core.set_routers_now(vec![
        RouterNow {
            name: "Lobby".into(),
            state: RouterNowState::Running {
                full_name: "PC (Lobby)".into(),
                port: 29400,
            },
        },
        RouterNow {
            name: "Stage".into(),
            state: RouterNowState::Failed {
                error: "no port".into(),
                retry_at: 1234,
            },
        },
    ]);
    assert_eq!(core.routers_running(), 1);
    let outputs = |e: &Element, child: &str| -> Vec<(String, String)> {
        e.children_named(child)
            .flat_map(|c| c.children_named("reg").cloned().collect::<Vec<_>>())
            .filter(|r| r.attr("kind") == Some("output"))
            .map(|r| {
                (
                    r.attr("name").unwrap_or("").to_owned(),
                    r.attr("port").unwrap_or("").to_owned(),
                )
            })
            .collect()
    };
    let lobby = vec![("PC (Lobby)".to_owned(), "29400".to_owned())];
    let status = core.status();
    assert_eq!(outputs(&status, "client"), lobby);
    assert_eq!(outputs(&core.report(), "program"), lobby);
    let states: Vec<(&str, &str, &str)> = status
        .children_named("router_state")
        .map(|r| {
            (
                r.attr("name").unwrap_or(""),
                r.attr("state").unwrap_or(""),
                r.attr("error").unwrap_or(""),
            )
        })
        .collect();
    assert_eq!(
        states,
        [("Lobby", "running", ""), ("Stage", "failed", "no port")]
    );
    core.set_routers_now(Vec::new());
    assert_eq!(core.routers_running(), 0);
    assert!(core.clients().is_empty());
    assert_eq!(core.status().children_named("router_state").count(), 0);
}

/// A receiver's route states (§A.3): a short one reaches the status; one longer than a
/// real state, or for a channel no route can name, is not kept (any length went into
/// the status and the report, past a message's size).
#[test]
fn route_states_too_long_or_out_of_range_are_dropped() {
    let dir = idn_common::testing::TempDir::new("idn-node-route-state");
    let core = NodeCore::start(dir.path()).unwrap();
    let cid = 9_000;
    core.clients.lock_ok().insert(
        cid,
        Client {
            app: "Desk".into(),
            pid: 1,
            user: String::new(),
            admin: false,
            uid: None,
            owner: None,
            exe: String::new(),
            since: SystemTime::now(),
            regs: BTreeMap::from([(
                "r1".to_owned(),
                Reg {
                    kind: "audio_rx".into(),
                    name: "Desk In".into(),
                    channels: Some(2),
                    ..Default::default()
                },
            )]),
            out: None,
            services: None,
        },
    );
    let route = |ch: &str| {
        Element::new("route")
            .with_attr("receiver", "Desk In")
            .with_attr("ch", ch)
            .with_attr("tx", "FOH (Desk)")
            .with_attr("tx_ch", "0")
    };
    let changes = [
        RouteChange::parse(&route("0")).unwrap(),
        RouteChange::parse(&route("1")).unwrap(),
    ];
    core.apply_routes(&changes, false).unwrap();
    let long = "A".repeat(routes_of::MAX_ROUTE_STATE + 1);
    // The playing channel with its lane's lock and cost, which its status route carries.
    let cost = idn_open_protocol::audio::LaneCost {
        through_ns: 1_000,
        through_blocks: 2,
        through_sound_ns: 10_000_000,
        push_us_per_s: 100.0,
        ..Default::default()
    };
    let playing = idn_open_protocol::node::routing::with_cost(
        Element::new("ch")
            .with_attr("n", "0")
            .with_attr("state", "ok"),
        &cost,
    )
    .with_attr("lock", "1");
    let m = Element::new("route_state")
        .with_attr("id", "1")
        .with_attr("receiver", "Desk In")
        .with_child(playing)
        .with_child(
            Element::new("ch")
                .with_attr("n", "1")
                .with_attr("state", &long),
        )
        .with_child(
            Element::new("ch")
                .with_attr("n", "60000")
                .with_attr("state", "ok"),
        );
    assert_eq!(core.handle(cid, &m).name, "ok");
    let states: Vec<(String, String)> = core
        .audio_elements()
        .iter()
        .filter(|e| e.name == "audio_rx")
        .flat_map(|e| e.children_named("route").cloned().collect::<Vec<_>>())
        .map(|r| {
            (
                r.attr("ch").unwrap_or("").to_owned(),
                r.attr("state").unwrap_or("").to_owned(),
            )
        })
        .collect();
    assert_eq!(
        states,
        [
            ("0".to_owned(), "ok".to_owned()),
            ("1".to_owned(), "connecting".to_owned())
        ]
    );
    let kept = core.clients.lock_ok()[&cid].regs["r1"].states.clone();
    assert_eq!(kept, BTreeMap::from([(0, "ok".to_owned())]));
    let routes: Vec<Element> = core
        .audio_elements()
        .iter()
        .filter(|e| e.name == "audio_rx")
        .flat_map(|e| e.children_named("route").cloned().collect::<Vec<_>>())
        .collect();
    let j = idn_open_protocol::node::routing::route_json(&routes[0]);
    assert_eq!(j["cost"], cost.json());
    assert_eq!(j["lock"]["state"], "locked");
    assert!(idn_open_protocol::node::routing::route_json(&routes[1])["cost"].is_null());
}

#[test]
fn damaged_settings_are_set_aside_not_saved_over() {
    let dir = idn_common::testing::TempDir::new("idn-node-damaged");
    let p = dir.join(SETTINGS_FILE);
    std::fs::write(&p, "name = \"PC\"\n[video\n").unwrap();
    assert_eq!(Settings::load(&p).name, Settings::defaults().name);
    assert!(!p.exists());
    assert!(std::fs::read_dir(dir.path()).unwrap().flatten().any(|e| {
        e.file_name()
            .to_string_lossy()
            .starts_with("node.toml.bad-")
    }));
}

#[test]
fn settings_round_trip_and_stay_private() {
    let dir = idn_common::testing::TempDir::new("idn-node-settings");
    let p = dir.join(SETTINGS_FILE);
    let s = Settings {
        name: "BOOTH-PC".into(),
        name_set: true,
        server: Some("192.168.1.10".into()),
        site: Some("site-2".into()),
        interface: None,
        psk: Some(SiteKey::psk("St Mark's \"AV\" <team>").unwrap()),
        require: true,
        panel_port: 29201,
        saved_ports: None,
        lan_password: Some(idn_web::hash_password("door").unwrap()),
        auto_site: false,
        lan_port: 29203,
        video: idn_open_protocol::node::video::VideoSettings {
            threads: Some(8),
            parallel_decode: Some(false),
            encoding: Some(idn_open_protocol::node::video::Encoding::Cpu),
            decoding: None,
            ndi: Some(idn_open_protocol::codec::NdiVideo::Hevc),
            precision: Some(idn_open_protocol::shq::Precision::F32),
            processor: None,
            format: None,
        },
        audio: AudioBridges {
            mic: true,
            mic_name: Some("Booth mic".into()),
            mic_device: None,
            apps: vec![
                ("spotify.exe".into(), "Spotify".into()),
                ("chrome".into(), "Browser sound".into()),
            ],
            speaker: true,
            speaker_name: None,
            x32: true,
            x32_name: None,
        },
        capture: CaptureBridges {
            screens: vec![idn_node_support::bridges::CaptureSource {
                what: "1".into(),
                name: "Slides".into(),
                encoding: Some(idn_open_protocol::node::video::Encoding::Cpu),
                format: None,
                control: true,
                game: false,
                sound: None,
            }],
            webcams: vec![idn_node_support::bridges::CaptureSource {
                what: "HD Pro Webcam C920".into(),
                name: "Pulpit".into(),
                encoding: None,
                format: None,
                control: false,
                game: false,
                sound: None,
            }],
        },
        sitelink: SiteLinkSetting {
            mode: idn_node_support::bridges::SiteLinkMode::Remote,
            limit: Some(25),
            groups: None,
            sound: Some("opus".into()),
            direct: Some("off".into()),
        },
        aes67: {
            let mut a = Aes67Bridges::default();
            a.set("sends", "BOOTH (Program)=Program|ch=8").unwrap();
            a.set("recvs", "Stage box=Stage|low").unwrap();
            a
        },
        listen: {
            let mut l = ListenSetting::default();
            l.set("channels", "English=MIXER (Main); Español=MIXER (Matrix 2)")
                .unwrap();
            l.set("port", "8080").unwrap();
            l.set("title", "Grace Church").unwrap();
            l
        },
        data: DataSetting {
            on: true,
            port: Some(7976),
            library: true,
        },
        omt: {
            let mut o = OmtBridges::default();
            o.set("sends", "BOOTH (Program)=Program").unwrap();
            o.set("recvs", "VMIX (Output 1)=vMix").unwrap();
            o
        },
        netaudio: {
            let mut n = NetAudioSetting::default();
            n.set("on", "true").unwrap();
            n.set("device", "STAGE-IDN").unwrap();
            n.set("desk", "true").unwrap();
            n
        },
        captions: {
            let mut c = CaptionsSetting::default();
            c.set("on", "true").unwrap();
            c.set("source", "MIXER (Sermon)").unwrap();
            c.set("words", "Ephesians").unwrap();
            c
        },
        routers: {
            let mut r = RoutersSetting::default();
            r.set("list", "Lobby=BOOTH (Program); Stage=").unwrap();
            r
        },
        sitemanager: SiteManagerSetting {
            on: true,
            port: Some(29203),
            http_port: Some(8081),
            quic_port: Some(0),
        },
        apps: AppsSetting {
            switcher: true,
            mixer: false,
            display: true,
            display_boot: true,
        },
        services_off: ServicesOff::parse("screen:1\naes67-recv:Stage box"),
        services_now: ServicesNow::default(),
        keep_awake: false,
        audio_rate: Some(96_000),
        clock: ClockSettings {
            on: false,
            domain: 3,
            priority1: Some(120),
            protocol: idn_open_protocol::ptp::Protocol::V1,
        },
        sites: SitesSetting {
            auto_switch: false,
            switch_after: 300,
            max: 3,
        },
        approve_programs: true,
        link_requests: false,
        programs: vec![
            ProgramRule {
                path: "/usr/bin/obs".into(),
                allow: true,
                app: "OBS Studio".into(),
            },
            ProgramRule {
                path: "C:\\Tools\\x.exe".into(),
                allow: false,
                app: String::new(),
            },
        ],
        panel_pin: Some(idn_web::hash_password("2468").unwrap()),
        panel_site_only: true,
        site_lock: true,
    };
    s.save(&p).unwrap();
    assert_eq!(Settings::load(&p), s);
    assert!(!p.with_extension("xml").exists(), "only node.toml");
    // The document is checked as the Node reads it, and written back unchanged it
    // changes nothing.
    let doc = read_document(&p);
    Settings::check_document(&doc).unwrap();
    assert!(setting::changes_from_document(&s, &doc).unwrap().is_empty());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o077,
            0
        );
    }
}

/// A `node.toml` with a server and no slot (written by hand, §N.43.4): at the start the
/// machine's own settings are made without the site's (its passphrase and lock go with
/// it), and the site at that server gets a slot, as setting the server makes it; once.
#[test]
fn a_server_set_by_hand_gets_a_slot_at_the_start() {
    let dir = idn_common::testing::TempDir::new("idn-node-slots");
    let mut s = Settings::defaults();
    s.server = Some("10.255.255.1:5959".into());
    s.psk = Some([7; 32]);
    s.require = true;
    s.site_lock = true;
    s.save(&dir.join(SETTINGS_FILE)).unwrap();
    let core = NodeCore::start(dir.path()).unwrap();
    let now = core.settings();
    assert_eq!(
        (now.site.as_deref(), now.server.as_deref(), now.psk),
        (Some("site-1"), Some("10.255.255.1:5959"), Some([7; 32]))
    );
    let saved = Settings::load(&dir.join(SETTINGS_FILE));
    assert_eq!(
        (saved.site.as_deref(), saved.server.as_deref()),
        (Some("site-1"), Some("10.255.255.1:5959"))
    );
    assert_eq!(core.record("site-1").server, "10.255.255.1:5959");
    // The machine's own: its settings without the site (nor its passphrase).
    let own = Settings::load(&dir.join(sites::OWN));
    assert_eq!(
        (own.server, own.site, own.psk, own.require),
        (None, None, None, true)
    );
    // The site's lock stays the site's: not the machine's own, or every later site
    // started locked.
    assert!(!own.site_lock);
    // Once in a slot, nothing again.
    core.take_server_without_slot();
    assert_eq!(core.settings().site.as_deref(), Some("site-1"));
    assert!(!dir.join("sites/site-2").exists());
}

/// Each service a site switches on or off is kept on its own (kept
/// as the message's `service_off="ID"`, a second switch replaced the first): all are laid
/// over the machine's own settings when the site is active, and a switch made here drops
/// only that service's.
#[test]
fn a_sites_service_switches_are_each_kept() {
    use idn_common::sync::LockOk as _;
    let dir = idn_common::testing::TempDir::new("idn-node-pushed-services");
    let mut s = Settings::defaults();
    s.auto_site = false;
    s.audio.mic = true;
    s.audio.speaker = true;
    s.apps.mixer = false;
    s.save(&dir.join(SETTINGS_FILE)).unwrap();
    let core = NodeCore::start(dir.path()).unwrap();
    let slot = core.new_slot().unwrap();
    core.settings.lock_ok().site = Some(slot.clone());
    for (k, id) in [
        ("service_off", "mic"),
        ("service_off", "speaker"),
        ("service_on", "mixer"),
    ] {
        core.keep_pushed(&Element::new("idn_node_set").with_attr(k, id));
    }
    let pushed = |core: &NodeCore| core.record(&slot).pushed;
    let want: BTreeMap<String, String> = [
        ("service:mic", "off"),
        ("service:mixer", "on"),
        ("service:speaker", "off"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .collect();
    assert_eq!(pushed(&core), want);
    let composed = core.compose(&core.settings(), Some(&slot));
    assert_eq!(
        (
            composed.audio.mic,
            composed.audio.speaker,
            composed.apps.mixer
        ),
        (false, false, true)
    );
    // The microphone switched on here: the site's word on it goes, the others stay.
    core.set(Change {
        service: Some(("mic".into(), true)),
        ..Default::default()
    })
    .unwrap();
    let left: Vec<String> = pushed(&core).into_keys().collect();
    assert_eq!(left, ["service:mixer", "service:speaker"]);
    assert!(core.settings().audio.mic);
}

/// Settings sent over the link of a site switched away from (the message still on its
/// way, or queued) are not applied, nor kept as the active site's pushed values; the
/// active site's are.
#[test]
fn a_link_node_set_from_a_site_switched_away_from_is_not_applied() {
    use idn_common::sync::LockOk as _;
    let dir = idn_common::testing::TempDir::new("idn-node-link-set-switched");
    let mut s = Settings::defaults();
    s.auto_site = false;
    (s.name, s.name_set) = ("Before".into(), true);
    s.save(&dir.join(SETTINGS_FILE)).unwrap();
    let core = NodeCore::start(dir.path()).unwrap();
    let (old, new) = (core.new_slot().unwrap(), core.new_slot().unwrap());
    core.settings.lock_ok().site = Some(new.clone());
    let set = Element::new("idn_node_set")
        .with_attr("id", "7")
        .with_attr("name", "Old site");
    let r = core.apply_link_node_set(&set, &old);
    assert_eq!(r.attr("ok"), Some("false"), "{}", r.to_xml());
    assert_eq!(core.settings().name, "Before");
    assert!(!core.record(&new).pushed.contains_key("name"));
    let cfg = Element::new("idn_node_set").with_attr(super::sites::SITE_SETTINGS, "{}");
    let r = core.apply_link_node_set(&cfg, &old);
    assert_eq!(r.attr("ok"), Some("false"), "{}", r.to_xml());
    // The active site's own.
    let set = Element::new("idn_node_set")
        .with_attr("id", "8")
        .with_attr("name", "New site");
    let r = core.apply_link_node_set(&set, &new);
    assert_eq!(r.attr("ok"), Some("true"), "{}", r.to_xml());
    assert_eq!(core.settings().name, "New site");
    assert_eq!(
        core.record(&new).pushed.get("name").map(String::as_str),
        Some("New site")
    );
}

#[test]
fn slot_names_and_sites_settings() {
    assert!(sites::valid_slot("site-1") && sites::valid_slot("site-999"));
    for bad in ["site-", "site-1000", "site-x", "../x", "site-1/..", ""] {
        assert!(!sites::valid_slot(bad), "{bad}");
    }
    let mut s = SitesSetting::default();
    assert_eq!((s.auto_switch, s.switch_after, s.max), (true, 120, 8));
    s.set("auto_switch", "off").unwrap();
    s.set("switch_after", "30").unwrap();
    s.set("max", "64").unwrap();
    assert_eq!((s.auto_switch, s.switch_after, s.max), (false, 30, 64));
    assert!(s.set("max", "0").is_err() && s.set("max", "65").is_err());
    assert!(s.set("switch_after", "5").is_err());
    assert!(s.set("nope", "1").is_err());
}

/// A token join is refused before the token is used on a machine its site locked (the
/// token is single use: spent on a join the Node then refused, it was lost); a machine
/// with no lock may join.
#[test]
fn a_locked_machine_refuses_a_token_join_first() {
    let free = idn_common::testing::TempDir::new("idn-node-join-free");
    let core = NodeCore::start(free.path()).unwrap();
    assert!(core.may_join_by_token().is_ok());
    assert!(crate::link::sites::SiteStore::may_join(&*core, &[7; 32]).is_ok());
    let dir = idn_common::testing::TempDir::new("idn-node-join-locked");
    let mut s = Settings::defaults();
    s.server = Some("10.255.255.1:5959".into());
    s.site_lock = true;
    s.save(&dir.join(SETTINGS_FILE)).unwrap();
    let core = NodeCore::start(dir.path()).unwrap();
    assert!(core.site_locked());
    let e = crate::link::sites::SiteStore::may_join(&*core, &[7; 32]).unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied);
    assert!(e.to_string().contains("locked"), "{e}");
}

/// A Node with no name of its own takes the one its site gave it at a token join; one set on
/// it stays.
#[test]
fn a_token_join_names_only_a_node_without_a_name() {
    use crate::link::sites::{Joined, SiteStore};
    use idn_open_protocol::trust::pki::{Ca, KeyFile};
    for own in [None, Some("Front desk")] {
        let dir = idn_common::testing::TempDir::new("idn-node-token-name");
        let core = NodeCore::start(dir.path()).unwrap();
        if let Some(n) = own {
            core.set(Change {
                name: Some(n.into()),
                ..Default::default()
            })
            .unwrap();
        }
        assert_eq!(core.machine_name().unwrap().set, own.is_some());
        let ca = Ca::from_key(KeyFile::generate().unwrap()).unwrap();
        let (cert, _) = ca.issue(&core.device_key.spki(), "Stage", "app").unwrap();
        core.join_by_token(&Joined {
            ca: ca.cert_der(),
            cert,
            crl: Vec::new(),
            urls: vec!["wss://sm.example/link".into()],
            name: "Stage".into(),
            name_given: true,
            site_name: None,
            tags: Default::default(),
        })
        .unwrap();
        let now = core.machine_name().unwrap();
        assert_eq!((now.name.as_str(), now.set), (own.unwrap_or("Stage"), true));
        assert_eq!(core.settings().name, now.name);
    }
}

/// A site that gave the machine no name sends back the one the machine offered, its
/// default: that is no name to keep. The Node's stays unset (none in its settings file), and
/// goes on following the computer's.
#[test]
fn a_default_name_come_back_from_a_join_is_not_kept() {
    use crate::link::sites::{Joined, SiteStore};
    use idn_open_protocol::trust::pki::{Ca, KeyFile};
    let dir = idn_common::testing::TempDir::new("idn-node-token-no-name");
    let core = NodeCore::start(dir.path()).unwrap();
    let offered = core.machine_name().unwrap();
    assert!(!offered.set);
    let ca = Ca::from_key(KeyFile::generate().unwrap()).unwrap();
    let (cert, _) = ca
        .issue(&core.device_key.spki(), &offered.name, "app")
        .unwrap();
    let slot = core
        .join_by_token(&Joined {
            ca: ca.cert_der(),
            cert,
            crl: Vec::new(),
            urls: vec!["wss://sm.example/link".into()],
            name: offered.name.clone(),
            name_given: false,
            site_name: None,
            tags: Default::default(),
        })
        .unwrap();
    let now = core.machine_name().unwrap();
    assert_eq!((now.name.as_str(), now.set), (offered.name.as_str(), false));
    assert!(!core.settings().name_set);
    assert_eq!(core.record(&slot).given_name(), None);
    let file = std::fs::read_to_string(dir.join(SETTINGS_FILE)).unwrap();
    assert!(
        !file.lines().any(|l| l.trim_start().starts_with("name =")),
        "{file}"
    );
}

/// A name a site gave the machine is that site's only: it isn't offered to another site,
/// at its join or its hello, nor kept as the machine's own; back in that site, and over a
/// restart, it is the machine's there. A person's goes to every site.
#[test]
fn a_name_from_a_site_is_that_sites_only() {
    use crate::link::sites::{Joined, SiteStore};
    use idn_open_protocol::trust::pki::{Anchor, Ca, KeyFile};
    let dir = idn_common::testing::TempDir::new("idn-node-site-names");
    let core = NodeCore::start(dir.path()).unwrap();
    let host = core.settings().name;
    let site = || {
        let ca = Ca::from_key(KeyFile::generate().unwrap()).unwrap();
        let fp = Anchor::new(ca.cert_der()).unwrap().ca_fp;
        let fp: [u8; 32] = idn_common::hex::unhex(&fp).unwrap().try_into().unwrap();
        (ca, fp)
    };
    let join = |core: &NodeCore, ca: &Ca, name: &str| {
        let (cert, _) = ca.issue(&core.device_key.spki(), name, "app").unwrap();
        core.join_by_token(&Joined {
            ca: ca.cert_der(),
            cert,
            crl: Vec::new(),
            urls: vec!["wss://sm.example/link".into()],
            name: name.into(),
            name_given: true,
            site_name: None,
            tags: Default::default(),
        })
        .unwrap()
    };
    let named = |n: Option<crate::link::sites::MachineName>| {
        let n = n.unwrap();
        (n.name, n.set)
    };
    let set = |n: &str| (n.to_owned(), true);
    let ((a, fp_a), (b, fp_b)) = (site(), site());
    let slot_a = join(&core, &a, "Stage");
    assert_eq!(named(core.machine_name()), set("Stage"));
    assert_eq!(named(core.machine_name_for(&fp_a)), set("Stage"));
    // Joining another while in it: the machine's own, a default.
    assert_eq!(named(core.machine_name_for(&fp_b)), (host.clone(), false));
    let slot_b = join(&core, &b, "Booth");
    assert_eq!(core.settings().name, "Booth");
    assert_eq!(named(core.machine_name_in(&slot_a)), set("Stage"));
    assert_eq!(named(core.machine_name_in(&slot_b)), set("Booth"));
    // Over a restart: kept as the site's, not as the machine's own.
    core.shutdown();
    drop(core);
    let core = NodeCore::start(dir.path()).unwrap();
    assert_eq!(named(core.machine_name()), set("Booth"));
    assert!(!core.own_settings().name_set);
    core.switch_site(&slot_a, false).unwrap();
    assert_eq!(named(core.machine_name()), set("Stage"));
    // Its own settings lost: made again without the site's name.
    core.shutdown();
    drop(core);
    std::fs::remove_file(dir.join(sites::OWN)).unwrap();
    let core = NodeCore::start(dir.path()).unwrap();
    assert_eq!(named(core.machine_name()), set("Stage"));
    let own = core.own_settings();
    assert_eq!((own.name, own.name_set), (host, false));
    // A person's: every site's that gave it none since.
    core.set(Change {
        name: Some("Front".into()),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(named(core.machine_name_for(&[9; 32])), set("Front"));
    assert_eq!(named(core.machine_name_in(&slot_a)), set("Front"));
}

/// A token join still waiting to be admitted ends with what a person chooses instead:
/// leaving (in no site yet too, the usual way to cancel one), another site made active by
/// hand, a join by code. The auto-switch, which nobody asked, leaves it alone, and so does a
/// code that isn't one.
#[test]
fn a_waiting_token_join_ends_with_another_choice() {
    use crate::link::sites::{Joined, SiteStore};
    use idn_open_protocol::trust::pki::{Ca, KeyFile};
    let dir = idn_common::testing::TempDir::new("idn-node-cancel-join");
    let core = NodeCore::start(dir.path()).unwrap();
    let n = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = n.clone();
    core.set_cancel_join(Arc::new(move || {
        count.fetch_add(1, Ordering::Relaxed);
    }));
    let ended = || n.swap(0, Ordering::Relaxed) > 0;
    assert!(core.settings().site.is_none());
    core.leave_site().unwrap();
    assert!(ended(), "leaving, in no site yet");
    let join = |name: &str| {
        let ca = Ca::from_key(KeyFile::generate().unwrap()).unwrap();
        let (cert, _) = ca.issue(&core.device_key.spki(), name, "app").unwrap();
        core.join_by_token(&Joined {
            ca: ca.cert_der(),
            cert,
            crl: Vec::new(),
            urls: vec!["wss://sm.example/link".into()],
            name: name.into(),
            name_given: true,
            site_name: None,
            tags: Default::default(),
        })
        .unwrap()
    };
    let (a, b) = (join("Stage"), join("Booth"));
    ended();
    core.switch_site(&a, true).unwrap();
    assert!(!ended(), "the auto-switch");
    core.switch_site(&b, false).unwrap();
    assert!(ended(), "a switch by hand");
    core.set(Change {
        server: Some(Some("10.255.255.1:5959".into())),
        ..Default::default()
    })
    .unwrap();
    ended();
    assert!(core.join_code("12").is_err());
    assert!(!ended(), "no code");
    core.join_code("482 913").unwrap();
    assert!(ended(), "a join by code");
}

/// The active site's certificate, or its link's addresses, not readable now is an error for
/// the link, never "no site"; read again, the site is as before.
#[test]
fn an_active_site_that_cant_be_read_is_not_no_site() {
    use crate::link::sites::{Joined, LINK_FILE, SiteStore};
    use idn_open_protocol::trust::pki::{Ca, KeyFile};
    let dir = idn_common::testing::TempDir::new("idn-node-site-unread");
    let core = NodeCore::start(dir.path()).unwrap();
    assert_eq!(core.active_checked().unwrap(), None);
    let ca = Ca::from_key(KeyFile::generate().unwrap()).unwrap();
    let (cert, _) = ca.issue(&core.device_key.spki(), "PC", "app").unwrap();
    let slot = core
        .join_by_token(&Joined {
            ca: ca.cert_der(),
            cert,
            crl: Vec::new(),
            urls: vec!["wss://sm.example/link".into()],
            name: "PC".into(),
            name_given: true,
            site_name: None,
            tags: Default::default(),
        })
        .unwrap();
    let whole = core.active_checked().unwrap().expect("the site");
    for name in ["device.crt", LINK_FILE] {
        let p = core.slot_dir(&slot).join(name);
        let bytes = std::fs::read(&p).unwrap();
        // (A folder in its place: there, and not readable as a file.)
        std::fs::remove_file(&p).unwrap();
        std::fs::create_dir(&p).unwrap();
        assert!(core.active_checked().is_err(), "{name}");
        assert!(p.is_dir(), "{name}: left where it is");
        std::fs::remove_dir(&p).unwrap();
        std::fs::write(&p, bytes).unwrap();
        assert_eq!(core.active_checked().unwrap().as_ref(), Some(&whole));
    }
}

/// The name is in the settings document only when it was set on purpose, and one there was:
/// a default isn't taken for a set name once the computer is renamed, and a machine named as
/// its computer keeps that name as set.
#[test]
fn a_name_is_in_the_document_only_when_set() {
    let dir = idn_common::testing::TempDir::new("idn-node-name-document");
    let p = dir.join(SETTINGS_FILE);
    let core = NodeCore::start(dir.path()).unwrap();
    let host = core.settings().name;
    core.set(Change {
        keep_awake: Some(false),
        ..Default::default()
    })
    .unwrap();
    for f in [p.clone(), dir.join(sites::OWN)] {
        assert!(!read_document(&f).contains_key("name"), "{}", f.display());
        assert!(!Settings::load(&f).name_set);
    }
    // The computer's own name, set as a document sets it.
    let part: toml::Table = [("name".to_owned(), toml::Value::String(host.clone()))]
        .into_iter()
        .collect();
    core.set_from_document(&part).unwrap();
    assert!(core.settings().name_set);
    core.shutdown();
    drop(core);
    for f in [p, dir.join(sites::OWN)] {
        let s = Settings::load(&f);
        assert_eq!((s.name.as_str(), s.name_set), (host.as_str(), true));
    }
    assert!(NodeCore::start(dir.path()).unwrap().settings().name_set);
}

/// A site joined by token (§N.43.1) is listed as reached over the link, with the link's
/// state; found on the network, it is reached on the LAN too with the certificate the
/// token join brought (no request to join: the membership starts with its credentials,
/// in the same slot), and it is never asked to join again (§N.11.4).
#[test]
fn a_token_joined_site_found_on_the_lan_uses_its_certificate() {
    use crate::link::sites::{Joined, LinkNow, SiteStore};
    use idn_common::sync::LockOk as _;
    use idn_open_protocol::discovery::site::SiteInfo;
    use idn_open_protocol::trust::pki::{Anchor, Ca, KeyFile};
    let dir = idn_common::testing::TempDir::new("idn-node-token-lan");
    let core = NodeCore::start(dir.path()).unwrap();
    let ca = Ca::from_key(KeyFile::generate().unwrap()).unwrap();
    let (cert, _) = ca.issue(&core.device_key.spki(), "PC", "app").unwrap();
    let slot = core
        .join_by_token(&Joined {
            ca: ca.cert_der(),
            cert,
            crl: Vec::new(),
            urls: vec!["wss://sm.example/link".into()],
            name: "PC".into(),
            name_given: true,
            site_name: Some("Church".into()),
            tags: Default::default(),
        })
        .unwrap();
    let ca_fp = Anchor::new(ca.cert_der()).unwrap().ca_fp;
    let site = |core: &NodeCore| {
        let all = core.remembered_sites();
        assert_eq!(all.len(), 1, "{all:?}");
        all[0].clone()
    };
    let x = site(&core);
    assert!(x.active && x.joined, "{x:?}");
    assert_eq!((x.via, x.link), (SiteVia::Link, None));
    // Its membership runs from the slot's files (§N.44): site trust with no Discovery
    // Server, never asking to join.
    let e = core.enrollment().expect("a membership from the slot");
    assert!(e.creds().is_some());
    // The link's state, as the link client gives it.
    let state = Arc::new(Mutex::new(false));
    let (st, sl) = (state.clone(), slot.clone());
    core.set_link_state(Arc::new(move || {
        Some(LinkNow {
            slot: sl.clone(),
            connected: *st.lock_ok(),
            transport: None,
            error: None,
        })
    }));
    assert_eq!(site(&core).link, Some(LinkConn::Connecting));
    *state.lock_ok() = true;
    assert_eq!(site(&core).link, Some(LinkConn::Connected));
    let status = core.status();
    let x = status
        .child("sites")
        .and_then(|s| s.children_named("site").next().cloned())
        .unwrap();
    assert_eq!(
        (x.attr("via"), x.attr("link")),
        (Some("link"), Some("connected"))
    );
    assert_eq!(
        status.child("site_link").and_then(|l| l.attr("state")),
        Some("connected")
    );
    // Found on the network: never asked to join; another site's announcement isn't it.
    assert!(core.remembers_ca(&ca_fp));
    assert!(!core.remembers_ca(&"ab".repeat(32)));
    let other = SiteInfo {
        name: "other".into(),
        addr: std::net::Ipv4Addr::new(10, 255, 255, 2),
        port: 5959,
        ca: "ab".repeat(32),
    };
    assert!(!core.adopt_lan(std::slice::from_ref(&other)));
    assert!(core.settings().server.is_none());
    let found = SiteInfo {
        name: "sm".into(),
        addr: std::net::Ipv4Addr::new(10, 255, 255, 1),
        port: 5959,
        ca: ca_fp,
    };
    assert!(core.adopt_lan(&[other, found]));
    let s = core.settings();
    assert_eq!(s.server.as_deref(), Some("10.255.255.1:5959"));
    assert_eq!(s.site.as_deref(), Some(slot.as_str()));
    assert!(core.trial_site().is_none());
    // The membership runs on the slot's certificate: nothing to ask for.
    let e = core.enrollment().expect("a membership on the LAN");
    assert!(e.creds().is_some());
    assert!(
        !matches!(
            e.state(),
            TrustState::Pending { .. } | TrustState::WaitingForPairing
        ),
        "{:?}",
        e.state()
    );
    let x = site(&core);
    assert_eq!(
        (x.via, x.server.as_str()),
        (SiteVia::Both, "10.255.255.1:5959")
    );
    // Reached either way: the link connected counts as reached for the auto-switch.
    assert!(core.link_connected(&s));
    // Once adopted, not again.
    assert!(!core.adopt_lan(&[]));
}

/// The options told as the site's are that site's own: what is held of another site (its
/// version higher) is not given under the new site's name, an empty document is, until the
/// new site has sent its own.
#[test]
fn another_sites_options_are_not_told_as_this_sites() {
    use crate::link::sites::Joined;
    use idn_open_protocol::trust::SiteOptions;
    use idn_open_protocol::trust::pki::{Anchor, Ca, KeyFile};
    let dir = idn_common::testing::TempDir::new("idn-node-options-site");
    let core = NodeCore::start(dir.path()).unwrap();
    let ca = Ca::from_key(KeyFile::generate().unwrap()).unwrap();
    let (cert, _) = ca.issue(&core.device_key.spki(), "PC", "app").unwrap();
    let slot = core
        .join_by_token(&Joined {
            ca: ca.cert_der(),
            cert,
            crl: Vec::new(),
            urls: vec!["wss://sm.example/link".into()],
            name: "PC".into(),
            name_given: true,
            site_name: None,
            tags: Default::default(),
        })
        .unwrap();
    let ca_fp = Anchor::new(ca.cert_der()).unwrap().ca_fp;
    let held = SiteOptions::from_entries(9, []);
    let told = |from: &str| {
        let d = core.slot_dir(&slot);
        std::fs::write(d.join("options.xml"), held.to_xml()).unwrap();
        std::fs::write(d.join("options.ca"), from).unwrap();
        core.rebuild_member();
        let e = core.enrollment().expect("a membership from the slot");
        assert_eq!(e.options().version, 9, "held");
        let (site, options) = e.site_options().expect("in a site");
        assert_eq!(site, ca_fp);
        options.version
    };
    assert_eq!(told(&"ab".repeat(32)), 0, "another site's: not told");
    assert_eq!(told(&ca_fp), 9, "its own: told");
}

/// Whatever comes on the trust connection of a site switched away from is not taken: the
/// release it offers, its commands.
#[test]
fn a_message_of_a_membership_replaced_is_not_applied() {
    use crate::link::sites::Joined;
    use idn_open_protocol::trust::pki::{Ca, KeyFile};
    let dir = idn_common::testing::TempDir::new("idn-node-set-switched");
    let core = NodeCore::start(dir.path()).unwrap();
    let ca = Ca::from_key(KeyFile::generate().unwrap()).unwrap();
    let (cert, _) = ca.issue(&core.device_key.spki(), "PC", "app").unwrap();
    core.join_by_token(&Joined {
        ca: ca.cert_der(),
        cert,
        crl: Vec::new(),
        urls: vec!["wss://sm.example/link".into()],
        name: "PC".into(),
        name_given: true,
        site_name: None,
        tags: Default::default(),
    })
    .unwrap();
    let old = core.enrollment().expect("a membership from the slot");
    core.rebuild_member();
    let new = core.enrollment().expect("a membership from the slot");
    let ask = |v: &str| Element::new("idn_node_set").with_attr("update_available", v);
    let r = core.apply_node_set(&ask("9.0.0"), &old);
    assert_eq!(r.attr("ok"), Some("false"), "{}", r.to_xml());
    assert_eq!(core.update_element().attr("available"), None);
    let r = core.apply_node_set(&ask("9.0.1"), &new);
    assert_eq!(r.attr("ok"), Some("true"), "{}", r.to_xml());
    assert_eq!(core.update_element().attr("available"), Some("9.0.1"));
}

/// A site that removed this machine and let it in again by a token: one `site_revoked` with
/// `over: true`, the site and its address in it; joined with nothing taken back before,
/// none.
#[test]
fn a_site_joined_again_after_a_revocation_says_it_is_over_once() {
    use crate::link::sites::Joined;
    use idn_open_protocol::trust::pki::{Ca, KeyFile};
    let dir = idn_common::testing::TempDir::new("idn-node-revoked-over");
    let core = NodeCore::start(dir.path()).unwrap();
    let ca = Ca::from_key(KeyFile::generate().unwrap()).unwrap();
    let join = || {
        let (cert, _) = ca.issue(&core.device_key.spki(), "PC", "app").unwrap();
        core.join_by_token(&Joined {
            ca: ca.cert_der(),
            cert,
            crl: Vec::new(),
            urls: vec!["wss://sm.example/link".into()],
            name: "PC".into(),
            name_given: true,
            site_name: Some("Church".into()),
            tags: Default::default(),
        })
        .unwrap()
    };
    let said = || {
        let (l, _) = core.problem_events.since(0);
        l.into_iter()
            .filter(|e| e["event"] == "site_revoked")
            .collect::<Vec<_>>()
    };
    let slot = join();
    assert!(said().is_empty(), "{:?}", said());
    let mut r = core.record(&slot);
    r.revoked = true;
    core.save_record(&slot, &r);
    core.say_revoked(&r, false);
    join();
    assert!(!core.record(&slot).revoked);
    join();
    let l = said();
    assert_eq!(l.len(), 2, "{l:?}");
    for e in &l {
        assert_eq!(e["site"], r.id.as_str());
        assert_eq!(e["server"], r.server.as_str());
    }
    assert!(l[0]["over"].is_null() && l[0]["level"] == "warning");
    assert!(l[1]["over"] == true && l[1]["level"] == "ok");
}

/// A membership joined on the LAN that the site told its link's addresses is shown over
/// the link (`both`) only when this Node runs the link (N14, Beta36): a Node with no link
/// said "on the LAN and over the link" while nothing used it.
#[test]
fn a_lan_membership_is_over_the_link_only_when_the_link_runs() {
    use crate::link::sites::SiteStore;
    let dir = idn_common::testing::TempDir::new("idn-node-lan-link");
    let core = NodeCore::start(dir.path()).unwrap();
    let slot = core.new_slot().unwrap();
    let mut r = sites::SiteRecord {
        server: "10.255.255.1:5959".into(),
        name: "Church".into(),
        ..Default::default()
    };
    r.pushed
        .insert(sites::LINK_URLS.into(), "wss://sm.example/idn/link".into());
    core.save_record(&slot, &r);
    let via = |core: &NodeCore| {
        core.remembered_sites()
            .into_iter()
            .find(|x| x.slot == slot)
            .expect("the slot")
            .via
    };
    assert_eq!(via(&core), SiteVia::Lan, "no link runs here");
    core.set_link_state(Arc::new(|| -> Option<crate::link::sites::LinkNow> { None }));
    assert_eq!(
        via(&core),
        SiteVia::Both,
        "the link runs: it uses the addresses"
    );
}

/// One push, two ways (E6, §N.45): settings the Site Manager sends over the trust
/// connection go to the link's modules as the link's do, aren't kept as a site setting,
/// and a site left takes them with it.
#[test]
fn site_settings_over_the_lan_go_to_the_modules() {
    use crate::link::sites::SiteStore;
    let dir = idn_common::testing::TempDir::new("idn-node-site-settings");
    let core = NodeCore::start(dir.path()).unwrap();
    let cfg = serde_json::json!({"modules": {"silo": "[[modbus]]"}, "remote_unattended": true});
    assert!(
        !core.take_site_settings(cfg.clone()),
        "no link's modules run: not taken"
    );
    let got = Arc::new(Mutex::new(Vec::new()));
    let g = got.clone();
    core.set_pushed_settings(Arc::new(move |v: serde_json::Value| g.lock_ok().push(v)));
    assert!(core.take_site_settings(cfg.clone()));
    assert_eq!(*got.lock_ok(), vec![cfg]);
    assert!(
        sites::NOT_KEPT.contains(&sites::SITE_SETTINGS),
        "not a site setting"
    );
}

/// The settings document (§N.45): the Node's save keeps the modules' keys and any key it
/// doesn't know as they were, and its own read leaves them alone; nothing else is written.
#[test]
fn the_settings_document_keeps_what_isnt_the_nodes() {
    let dir = idn_common::testing::TempDir::new("idn-node-document");
    let p = dir.join(SETTINGS_FILE);
    std::fs::write(
        &p,
        "name = \"BOOTH\"\nfuture_key = 7\n[health]\nenabled = true\nprocesses = [\"a.exe\"]\n\
         [outbox]\nmax_mb = 64\n[video]\nthreads = 4\n[clock]\ndomain = 3\n",
    )
    .unwrap();
    let mut s = Settings::load(&p);
    assert_eq!(s.name, "BOOTH");
    assert_eq!(s.video.threads, Some(4));
    assert_eq!(s.clock.domain, 3);
    s.keep_awake = false;
    s.audio_rate = Some(96_000);
    s.save(&p).unwrap();
    let doc = read_document(&p);
    assert_eq!(
        doc["future_key"].as_integer(),
        Some(7),
        "an unknown key kept"
    );
    assert_eq!(doc["health"]["processes"][0].as_str(), Some("a.exe"));
    assert_eq!(doc["outbox"]["max_mb"].as_integer(), Some(64));
    assert_eq!(doc["keep_awake"].as_bool(), Some(false));
    assert_eq!(doc["audio_rate"].as_integer(), Some(96_000));
    assert_eq!(doc["video"]["threads"].as_integer(), Some(4));
    assert!(
        doc.get("audio").is_none(),
        "a table at its defaults is left out"
    );
    let again = Settings::load(&p);
    assert_eq!(again, s);
    // The modules read their part of the same document.
    let m: idn_link::config::Settings =
        toml::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
    assert_eq!(m.name.as_deref(), Some("BOOTH"));
    assert!(m.health.unwrap().enabled);
    // A stray node.xml is never read.
    std::fs::write(dir.join("node.xml"), "<idn_node name=\"OLD\"/>").unwrap();
    assert_eq!(Settings::load(&p).name, "BOOTH");
    // Bad values: refused by the check, left out (the defaults kept) by the Node's read.
    let bad: toml::Table = toml::from_str("[video]\nthreads = 999\n").unwrap();
    assert!(Settings::check_document(&bad).is_err());
    let bad: toml::Table = toml::from_str("[video]\nnope = 1\n").unwrap();
    assert!(
        Settings::check_document(&bad)
            .unwrap_err()
            .contains("video.nope")
    );
    let bad: toml::Table = toml::from_str("require = \"maybe\"\n").unwrap();
    assert!(Settings::check_document(&bad).is_err());
    std::fs::write(&p, "require = \"maybe\"\n[video]\nthreads = 999\n").unwrap();
    let lenient = Settings::load(&p);
    assert!(!lenient.require);
    assert_eq!(lenient.video.threads, None);
}

/// A document's Node keys as changes (§N.45): only what differs, each key given; what a
/// document can't set refused unless it is as it is; the password and PIN in clear or as
/// the hash kept.
#[test]
fn a_document_changes_only_what_differs() {
    let mut now = Settings::defaults();
    now.site = Some("site-1".into());
    now.psk = Some([1; 32]);
    now.lan_password = Some("$argon2id$v=19$kept".into());
    now.programs = vec![ProgramRule {
        path: "/usr/bin/a".into(),
        allow: true,
        app: "A".into(),
    }];
    let doc = |t: &str| -> toml::Table { toml::from_str(t).unwrap() };
    assert!(
        setting::changes_from_document(&now, &now.to_document())
            .unwrap()
            .is_empty()
    );
    let c = setting::changes_from_document(
        &now,
        &doc("keep_awake = false\n[video]\nthreads = 4\n[sites]\nmax = 3\n[health]\nenabled = true\n"),
    )
    .unwrap();
    assert_eq!(c.len(), 1);
    assert_eq!(c[0].keep_awake, Some(false));
    assert_eq!(c[0].video, [("threads".to_owned(), "4".to_owned())]);
    assert_eq!(c[0].sites, [("max".to_owned(), "3".to_owned())]);
    assert!(c[0].name.is_none() && c[0].require.is_none() && c[0].audio.is_empty());
    // The site, its key and the ports: as they are, or refused.
    assert!(
        setting::changes_from_document(&now, &doc("site = \"site-1\""))
            .unwrap()
            .is_empty()
    );
    assert!(setting::changes_from_document(&now, &doc("site = \"site-2\"")).is_err());
    assert!(setting::changes_from_document(&now, &doc("psk = \"\"")).is_err());
    assert!(setting::changes_from_document(&now, &doc("panel_port = 1")).is_err());
    // The LAN password: the hash kept changes nothing; in clear it is a new one; empty, none.
    assert!(
        setting::changes_from_document(&now, &doc("lan_password = \"$argon2id$v=19$kept\""))
            .unwrap()
            .is_empty()
    );
    let c = setting::changes_from_document(&now, &doc("lan_password = \"a new one\"")).unwrap();
    assert_eq!(c[0].lan_password, Some(Some("a new one".to_owned())));
    let c = setting::changes_from_document(&now, &doc("lan_password = \"\"")).unwrap();
    assert_eq!(c[0].lan_password, Some(None));
    // Taken as given, spaces and all, as the panels take it.
    let c = setting::changes_from_document(&now, &doc("lan_password = \" a new one \"")).unwrap();
    assert_eq!(c[0].lan_password, Some(Some(" a new one ".to_owned())));
    // Program rules: one change each.
    let c = setting::changes_from_document(
        &now,
        &doc("[[programs]]\npath = \"/usr/bin/b\"\nallow = false\n"),
    )
    .unwrap();
    let rules: Vec<_> = c.iter().filter_map(|c| c.program.clone()).collect();
    assert_eq!(
        rules,
        [
            ("forget".to_owned(), "/usr/bin/a".to_owned(), "A".to_owned()),
            ("block".to_owned(), "/usr/bin/b".to_owned(), String::new()),
        ]
    );
    // A bad value: nothing.
    assert!(setting::changes_from_document(&now, &doc("[video]\nthreads = 0")).is_err());
}

/// The Node takes a document's part as `idn-node set` does (§N.45): in force, saved in
/// `node.toml` beside the modules' keys, kept over a restart; a refused one changes
/// nothing.
#[test]
fn the_node_takes_its_part_of_a_document() {
    let dir = idn_common::testing::TempDir::new("idn-node-takes-document");
    std::fs::write(
        dir.join(SETTINGS_FILE),
        "auto_site = false\n[mqtt]\nenabled = false\n",
    )
    .unwrap();
    let core = NodeCore::start(dir.path()).unwrap();
    let part: toml::Table =
        toml::from_str("keep_awake = false\n[video]\nthreads = 6\n[clock]\non = false\n").unwrap();
    core.set_from_document(&part).unwrap();
    let s = core.settings();
    assert!(!s.keep_awake && !s.clock.on);
    assert_eq!(s.video.threads, Some(6));
    let doc = read_document(&dir.join(SETTINGS_FILE));
    assert_eq!(doc["video"]["threads"].as_integer(), Some(6));
    assert_eq!(
        doc["mqtt"]["enabled"].as_bool(),
        Some(false),
        "the modules' part kept"
    );
    assert!(!dir.join("node.xml").exists());
    // All or nothing: one bad key, nothing taken.
    let bad: toml::Table = toml::from_str("keep_awake = true\n[video]\nthreads = 0\n").unwrap();
    assert!(core.set_from_document(&bad).is_err());
    assert!(!core.settings().keep_awake);
    // Through the link's store, as the local API sends it.
    let taken = crate::link::sites::SiteStore::set_node_settings(
        &*core,
        &toml::from_str("[sites]\nmax = 4\n").unwrap(),
    )
    .unwrap();
    assert!(taken);
    assert_eq!(core.settings().sites.max, 4);
    drop(core);
    let again = Settings::load(&dir.join(SETTINGS_FILE));
    assert_eq!(
        (again.video.threads, again.sites.max, again.keep_awake),
        (Some(6), 4, false)
    );
}

/// A restore of the Site Manager this machine runs (idn-site-manager.md, restore):
/// in no site, the certificate from the restored keys goes into a slot that names that
/// site, made the active site; in another site, that site's certificate is left alone
/// and it stays active.
#[test]
fn a_restored_sites_certificate_is_joined_with_and_overwrites_no_other_site() {
    use idn_open_protocol::backup::{HOST_CA, HOST_CERT};
    let dir = idn_common::testing::TempDir::new("idn-node-restored-host");
    let mut s = Settings::defaults();
    s.auto_site = false;
    s.save(&dir.join(SETTINGS_FILE)).unwrap();
    let core = NodeCore::start(dir.path()).unwrap();
    let sm = idn_common::testing::TempDir::new("idn-node-restored-sm");
    std::fs::create_dir_all(sm.join("authority")).unwrap();
    let (ca, cert) = {
        let a = idn_authority::Authority::open(idn_authority::AuthorityConfig {
            state_dir: sm.join("authority"),
            passphrase: None,
        })
        .unwrap();
        let (cert, _) = a
            .enrol_approved(&core.device_key.spki(), "HOST", "app")
            .unwrap();
        (a.ca_der(), cert)
    };
    let hand_over = || {
        std::fs::write(sm.join(HOST_CA), &ca).unwrap();
        std::fs::write(sm.join(HOST_CERT), &cert).unwrap();
    };
    // It can't be taken in now: kept for the next look, with no slot left behind.
    hand_over();
    std::fs::write(sm.join(HOST_CA), b"cut short").unwrap();
    core.take_host_issued(sm.path());
    assert!(sm.join(HOST_CERT).exists() && sm.join(HOST_CA).exists());
    assert_eq!((core.settings().site, core.slots().len()), (None, 0));
    hand_over();
    core.take_host_issued(sm.path());
    assert!(!sm.join(HOST_CERT).exists() && !sm.join(HOST_CA).exists());
    let own = core.settings().site.expect("the restored site active");
    let rec = core.record(&own);
    assert_eq!(rec.server, site_here::OWN_SERVER);
    assert!(!rec.id.is_empty());
    assert_eq!(
        std::fs::read(core.slot_dir(&own).join("device.crt")).unwrap(),
        cert
    );
    // In another site.
    let other = core.new_slot().unwrap();
    core.save_record(
        &other,
        &sites::SiteRecord {
            server: "10.9.9.9:5959".into(),
            ..Default::default()
        },
    );
    core.settings.lock_ok().site = Some(other.clone());
    std::fs::remove_file(core.slot_dir(&own).join("device.crt")).unwrap();
    hand_over();
    core.take_host_issued(sm.path());
    assert_eq!(core.settings().site, Some(other.clone()), "stays active");
    assert!(
        !core.slot_dir(&other).join("ca.crt").exists(),
        "not written over"
    );
    assert!(
        core.slot_dir(&own).join("device.crt").exists(),
        "in the restored one"
    );
}

/// A Site Manager of the hosting program's in the folder the Node's own would have: what it
/// left there is not taken as the Node's own Site Manager's (its files stay, its site keeps
/// its address), no site is made in its place, and no second one is switched on or given a
/// password.
#[test]
fn a_hosted_site_manager_is_left_its_folder_and_its_ports() {
    use idn_open_protocol::backup::{HOST_CA, HOST_CERT};
    let dir = idn_common::testing::TempDir::new("idn-node-hosted-folder");
    let state = dir.join("node");
    std::fs::create_dir_all(&state).unwrap();
    let mut s = Settings::defaults();
    s.auto_site = false;
    s.save(&state.join(SETTINGS_FILE)).unwrap();
    let core = NodeCore::start(&state).unwrap();
    let sm = core.site_manager_dir();
    std::fs::create_dir_all(&sm).unwrap();
    // Said before it has issued anything: nothing to take yet.
    core.set_own_site_manager(Some((sm.clone(), "127.0.0.1:6060".into())));
    std::fs::write(sm.join("ca.key"), b"its key").unwrap();
    std::fs::write(sm.join(HOST_CA), b"its ca").unwrap();
    std::fs::write(sm.join(HOST_CERT), b"its certificate").unwrap();
    core.take_host_issued(&sm);
    assert!(sm.join(HOST_CA).exists() && sm.join(HOST_CERT).exists());
    assert_eq!((core.settings().site, core.settings().server), (None, None));
    let e = core.create_site("a long password").unwrap_err();
    assert!(e.to_string().contains("hosting this Node"), "{e}");
    assert!(sm.join("ca.key").exists(), "not set aside");
    let set = |k: &str, v: &str| {
        core.set(Change {
            sitemanager: vec![(k.into(), v.into())],
            ..Default::default()
        })
    };
    let e = set("on", "true").unwrap_err();
    assert!(e.to_string().contains("hosting this Node"), "{e}");
    assert!(set("password", "a long password").is_err());
    assert!(!sm.join(idn_web::SITE_PASSWORD_FILE).exists());
    assert!(!core.settings().sitemanager.on);
    // Its other settings change as ever; and with none hosted, its own may be switched on.
    set("on", "false").unwrap();
    core.set_own_site_manager(None);
    set("on", "true").unwrap();
    assert!(core.settings().sitemanager.on);
}

/// The Site Manager the hosting program runs beside the Node: the certificate it issues
/// this machine is taken in and its site made active, with the Site Manager's address;
/// one from a restored site's keys (another CA) the same way, in a slot of its own, made
/// active in place of the first; and the same site's again goes into its own slot. A start
/// on another address with no new certificate: its site reached there.
#[test]
fn the_certificate_of_the_site_manager_run_beside_it_makes_its_site_active() {
    use idn_open_protocol::backup::{HOST_CA, HOST_CERT};
    let dir = idn_common::testing::TempDir::new("idn-node-own-sm");
    let mut s = Settings::defaults();
    s.auto_site = false;
    s.save(&dir.join(SETTINGS_FILE)).unwrap();
    let core = NodeCore::start(dir.path()).unwrap();
    let sm = idn_common::testing::TempDir::new("idn-node-own-sm-dir");
    let issue = |sub: &str| {
        std::fs::create_dir_all(sm.join(sub)).unwrap();
        let a = idn_authority::Authority::open(idn_authority::AuthorityConfig {
            state_dir: sm.join(sub),
            passphrase: None,
        })
        .unwrap();
        let (cert, _) = a
            .enrol_approved(&core.device_key.spki(), "HOST", "app")
            .unwrap();
        std::fs::write(sm.join(HOST_CA), a.ca_der()).unwrap();
        std::fs::write(sm.join(HOST_CERT), &cert).unwrap();
        cert
    };
    // Nothing to take: nothing changes.
    core.set_own_site_manager(Some((sm.to_path_buf(), " 192.0.2.5:5959 ".into())));
    assert_eq!(core.settings().site, None);
    // Its first start: in its site, no code.
    let cert = issue("first");
    core.take_own_issued();
    assert!(!sm.join(HOST_CERT).exists() && sm.join(HOST_CA).exists());
    let first = core.settings().site.expect("its site active");
    assert_eq!(core.record(&first).server, "192.0.2.5:5959");
    assert_eq!(
        std::fs::read(core.slot_dir(&first).join("device.crt")).unwrap(),
        cert
    );
    // A restore: the restored site's certificate, its own slot, made active.
    issue("restored");
    core.take_own_issued();
    let restored = core.settings().site.expect("the restored site active");
    assert_ne!(restored, first);
    assert_ne!(core.record(&restored).id, core.record(&first).id);
    assert_eq!(core.record(&restored).server, "192.0.2.5:5959");
    // That site's certificate again: the same slot.
    issue("restored");
    core.take_own_issued();
    assert_eq!(core.settings().site, Some(restored.clone()));
    // A start on another port, no new certificate: its site is reached at the new address.
    core.set_own_site_manager(Some((sm.to_path_buf(), "192.0.2.5:6060".into())));
    assert_eq!(core.settings().site, Some(restored.clone()));
    assert_eq!(core.settings().server.as_deref(), Some("192.0.2.5:6060"));
    // (The membership's round keeps the record as the settings say: the new address.)
    core.settle_site();
    assert_eq!(core.record(&restored).server, "192.0.2.5:6060");
    assert_eq!(core.record(&first).server, "192.0.2.5:5959");
    // This machine runs its active site there (its Node's own Site Manager off): not
    // left, not switched away from, no token join elsewhere.
    assert!(!core.settings().sitemanager.on);
    let e = core.leave_site().unwrap_err();
    assert!(e.text.contains("Site Manager"), "{e}");
    let e = core.switch_site(&first, false).unwrap_err();
    assert!(e.text.contains("Site Manager"), "{e}");
    assert!(core.may_join_by_token().is_err());
    assert_eq!(core.settings().site, Some(restored.clone()));
    // Its programs' folders are that Site Manager's to copy: handed over, under the names
    // their copies have.
    use idn_open_protocol::node::folders::{OwnFolder, handed_over};
    let programs = idn_common::testing::TempDir::new("idn-node-own-sm-programs");
    let desk = |sub: &str| OwnFolder::recordings("desk", programs.join(sub));
    core.cloud().told(vec![desk("one"), desk("two")]).unwrap();
    core.hand_over_folders();
    let handed = handed_over(sm.path()).unwrap().expect("handed over");
    let names: Vec<&str> = handed.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, ["recordings-desk", "recordings-desk-2"]);
    assert_eq!(handed[1].path, programs.join("two"));
    // Put back from a backup, without them: at the Node's next pass again.
    std::fs::remove_file(sm.join(idn_open_protocol::node::folders::HOST_FOLDERS)).unwrap();
    core.hand_over_folders();
    assert_eq!(handed_over(sm.path()).unwrap(), Some(handed));
    // Told none: nothing taken, and the folders taken back.
    core.set_own_site_manager(None);
    assert_eq!(handed_over(sm.path()).unwrap(), None);
    issue("first");
    core.take_own_issued();
    assert!(sm.join(HOST_CERT).exists());
}

/// Beside a hosted Site Manager the Node's own (`[sitemanager] on`, from a site this machine
/// ran before) is ignored: that site doesn't hold the machine, the hosted one's is made
/// active, and only then is the certificate done with.
#[test]
fn an_ignored_site_manager_of_its_own_doesnt_hold_the_machine() {
    use idn_common::sync::LockOk as _;
    use idn_open_protocol::backup::{HOST_CA, HOST_CERT};
    let dir = idn_common::testing::TempDir::new("idn-node-own-ignored");
    let mut s = Settings::defaults();
    s.auto_site = false;
    s.sitemanager.on = true;
    s.save(&dir.join(SETTINGS_FILE)).unwrap();
    let core = NodeCore::start(dir.path()).unwrap();
    let old = core.new_slot().unwrap();
    core.save_record(
        &old,
        &sites::SiteRecord {
            id: "0123456789abcdef".into(),
            server: site_here::OWN_SERVER.into(),
            ..Default::default()
        },
    );
    {
        let mut held = core.settings.lock_ok();
        held.site = Some(old.clone());
        held.server = Some(site_here::OWN_SERVER.into());
        held.site_lock = true;
    }
    assert!(core.runs_own_site_now(&core.settings()));
    let sm = idn_common::testing::TempDir::new("idn-node-own-ignored-sm");
    let a = idn_authority::Authority::open(idn_authority::AuthorityConfig {
        state_dir: sm.join("authority"),
        passphrase: None,
    })
    .unwrap();
    let (cert, _) = a
        .enrol_approved(&core.device_key.spki(), "HOST", "app")
        .unwrap();
    std::fs::write(sm.join(HOST_CA), a.ca_der()).unwrap();
    std::fs::write(sm.join(HOST_CERT), &cert).unwrap();
    // The switch refused (that site's lock): the certificate is kept for the next pass, in
    // one slot however often it is tried.
    core.set_own_site_manager(Some((sm.to_path_buf(), "192.0.2.5:5959".into())));
    core.take_own_issued();
    assert!(!core.runs_own_site_now(&core.settings()));
    assert_eq!(core.settings().site.as_deref(), Some(old.as_str()));
    assert!(sm.join(HOST_CERT).exists());
    assert_eq!(core.slots().len(), 2);
    core.settings.lock_ok().site_lock = false;
    core.take_own_issued();
    let now = core.settings();
    assert_ne!(now.site.as_deref(), Some(old.as_str()));
    assert_eq!(now.server.as_deref(), Some("192.0.2.5:5959"));
    assert!(!sm.join(HOST_CERT).exists());
    assert!(core.runs_own_site_now(&now));
}

/// Two services restarted from the site one after the other, and a refused change of a
/// service meanwhile: each restarted service comes back on (the second restart's change
/// left the first off for good).
#[test]
fn services_restarted_one_after_the_other_both_come_back() {
    use idn_open_protocol::node::command::Command;
    let dir = idn_common::testing::TempDir::new("idn-node-restarts");
    let mut s = Settings::defaults();
    s.auto_site = false;
    s.audio.mic = true;
    s.audio.speaker = true;
    s.save(&dir.join(SETTINGS_FILE)).unwrap();
    let core = NodeCore::start(dir.path()).unwrap();
    let on = |id: &str| {
        core.settings()
            .services()
            .into_iter()
            .any(|x| x.id == id && x.on)
    };
    for id in ["mic", "speaker"] {
        core.do_command(&Command::Restart { service: id.into() })
            .unwrap();
        assert!(!on(id), "{id} off for now");
    }
    assert!(
        core.set(Change {
            service_now: Some(("nope".into(), false)),
            ..Default::default()
        })
        .is_err()
    );
    idn_common::testing::wait_for("both services on again", Duration::from_secs(30), || {
        on("mic") && on("speaker")
    });
}

/// A program's rule replaces the one for the same program however its path is written,
/// where paths ignore letter case (Windows): a block, or a forget, in other letters left
/// the old allow in force.
#[test]
fn a_program_rule_replaces_the_one_for_the_same_path() {
    let mut s = Settings::defaults();
    s.programs = vec![ProgramRule {
        path: "C:\\Program Files\\OBS\\obs64.exe".into(),
        allow: true,
        app: "OBS".into(),
    }];
    let rule = |action: &str| {
        let c = Change {
            program: Some((
                action.into(),
                "c:\\program files\\obs\\obs64.exe".into(),
                "OBS".into(),
            )),
            ..Default::default()
        };
        setting::Prepared::new(c, &Settings::defaults()).unwrap()
    };
    let mut blocked = s.clone();
    setting::apply_to(&mut blocked, &rule("block")).unwrap();
    let mut forgotten = s.clone();
    setting::apply_to(&mut forgotten, &rule("forget")).unwrap();
    let allows = |s: &Settings| s.programs.iter().filter(|r| r.allow).count();
    if cfg!(windows) {
        assert_eq!(blocked.programs.len(), 1, "{:?}", blocked.programs);
        assert!(!blocked.programs[0].allow);
        assert!(forgotten.programs.is_empty(), "{:?}", forgotten.programs);
    } else {
        // Another file elsewhere: both kept.
        assert_eq!((blocked.programs.len(), allows(&blocked)), (2, 1));
        assert_eq!(forgotten.programs, s.programs);
    }
}

/// While programs need approval, the status tells one of the Node's own programs (its
/// session agent) that a link request waits and from whom, never its code; another
/// program is told nothing of it; an administrator gets the code.
#[test]
fn a_waiting_link_is_told_without_its_code_to_the_nodes_own_programs() {
    let dir = idn_common::testing::TempDir::new("idn-node-link-asking");
    let mut s = Settings::defaults();
    s.auto_site = false;
    s.approve_programs = true;
    s.save(&dir.join(SETTINGS_FILE)).unwrap();
    let core = NodeCore::start(dir.path()).unwrap();
    let client = |exe: &str, admin: bool| Client {
        app: "T".into(),
        pid: 1,
        user: String::new(),
        admin,
        uid: None,
        owner: None,
        exe: exe.into(),
        since: SystemTime::now(),
        regs: BTreeMap::new(),
        out: None,
        services: None,
    };
    let Some(programs) = idn_common::paths::programs_dir() else {
        idn_common::testing::skip("programs", "IDN's programs have no folder here");
        return;
    };
    let own = programs.join("idn-session").to_string_lossy().into_owned();
    {
        let mut c = core.clients.lock_ok();
        c.insert(9_101, client(&own, false));
        c.insert(9_102, client("/opt/other/program", false));
        c.insert(9_103, client(&own, true));
    }
    core.pairs.asked_for_test("Laptop (192.0.2.7)", "123456");
    let status = |cid| core.handle(cid, &Element::new("status").with_attr("id", "1"));
    let asked = |e: &Element| e.child("pairs").and_then(|p| p.child("incoming")).cloned();
    let agent = asked(&status(9_101)).expect("the Node's own program is told");
    assert_eq!(agent.attr("by"), Some("Laptop (192.0.2.7)"));
    assert_eq!(agent.attr("code"), None);
    assert!(!status(9_101).to_xml().contains("123456"));
    assert!(
        asked(&status(9_102)).is_none(),
        "another program is told nothing"
    );
    assert!(!status(9_102).to_xml().contains("Laptop"));
    assert_eq!(asked(&status(9_103)).unwrap().attr("code"), Some("123456"));
}

/// A relayed pairing's ticket (§N.42.3) is answered to the program that asked: its file
/// run by its account (a reconnect too), not another account's run of the same file; by
/// its connection when the system didn't say the file or the account.
#[test]
fn a_relayed_pairings_ticket_is_only_the_asking_accounts() {
    use idn_open_protocol::diag::Owner;
    let dir = idn_common::testing::TempDir::new("idn-node-key-tickets");
    let mut s = Settings::defaults();
    s.auto_site = false;
    s.save(&dir.join(SETTINGS_FILE)).unwrap();
    let core = NodeCore::start(dir.path()).unwrap();
    let client = |exe: &str, owner: Option<Owner>| Client {
        app: "Relay".into(),
        pid: 1,
        user: String::new(),
        admin: false,
        uid: None,
        owner,
        exe: exe.into(),
        since: SystemTime::now(),
        regs: BTreeMap::new(),
        out: None,
        services: None,
    };
    let exe = "/usr/bin/idn";
    {
        let mut c = core.clients.lock_ok();
        c.insert(9_001, client(exe, Some(Owner::Uid(1000))));
        c.insert(9_002, client(exe, Some(Owner::Uid(1001))));
        c.insert(9_003, client(exe, Some(Owner::Uid(1000))));
        c.insert(9_004, client(exe, None));
        c.insert(9_005, client(exe, None));
    }
    {
        let mut kt = core.key_tickets.lock_ok();
        kt.insert(3, (exe.into(), Some(Owner::Uid(1000)), 9_001));
        kt.insert(4, (exe.into(), None, 9_004));
    }
    assert!(core.asked_by(3, 9_001));
    assert!(!core.asked_by(3, 9_002), "another account, the same file");
    assert!(core.asked_by(3, 9_003), "the same account, reconnected");
    assert!(!core.asked_by(3, 9_004));
    assert!(core.asked_by(4, 9_004));
    assert!(
        !core.asked_by(4, 9_005),
        "no account said: its connection only"
    );
    assert!(!core.asked_by(5, 9_001), "no such ticket");
}

/// The status's `<sql>` comes from the link's modules once they run: none before, and
/// none while they run no query.
#[test]
fn the_status_lists_the_sql_queries_once_the_modules_run() {
    use idn_common::sync::LockOk as _;
    let dir = idn_common::testing::TempDir::new("idn-node-sql-status");
    let core = NodeCore::start(dir.path()).unwrap();
    assert!(core.status().child("sql").is_none());
    let queries = Arc::new(Mutex::new(
        BTreeMap::<String, crate::link::sql::QueryState>::new(),
    ));
    let q = queries.clone();
    core.set_sql_states(Arc::new(move || q.lock_ok().clone()));
    assert!(core.status().child("sql").is_none());
    queries.lock_ok().insert(
        "orders".to_owned(),
        crate::link::sql::QueryState {
            state: "unavailable".into(),
            error: Some("login failed for user 'reader'".into()),
            last_run_ms: 5,
            last_ok_ms: 0,
            rows: 0,
        },
    );
    let status = core.status();
    let q = status
        .child("sql")
        .and_then(|s| s.child("query"))
        .cloned()
        .unwrap();
    assert_eq!(
        (q.attr("name"), q.attr("state"), q.attr("error")),
        (Some("orders"), Some("unavailable"), None)
    );
    assert!(!status.to_xml().contains("reader"));
}
