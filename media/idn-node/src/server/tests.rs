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
        server: Some("192.168.1.10".into()),
        site: Some("site-2".into()),
        interface: None,
        psk: Some(SiteKey::psk("St Mark's \"AV\" <team>").unwrap()),
        require: true,
        panel_port: 29201,
        saved_ports: None,
        lan_password: Some(idn_open_protocol::web::hash_password("door").unwrap()),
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
            screens: vec![idn_open_protocol::node::bridges::CaptureSource {
                what: "1".into(),
                name: "Slides".into(),
                encoding: Some(idn_open_protocol::node::video::Encoding::Cpu),
                format: None,
                control: true,
                game: false,
                sound: None,
            }],
            webcams: vec![idn_open_protocol::node::bridges::CaptureSource {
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
            mode: idn_open_protocol::node::bridges::SiteLinkMode::Remote,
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
        panel_pin: Some(idn_open_protocol::web::hash_password("2468").unwrap()),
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

/// A state folder from before remembered sites (§N.43.4): its membership's files beside
/// `node.toml` move into a slot with the site's id; the machine's own settings are kept
/// apart; nothing to approve again.
#[test]
fn an_old_state_folder_moves_into_a_slot() {
    let dir = idn_common::testing::TempDir::new("idn-node-slots");
    let auth = idn_common::testing::TempDir::new("idn-node-slots-auth");
    let authority =
        idn_open_protocol::trust::Authority::open(idn_open_protocol::trust::AuthorityConfig {
            state_dir: auth.to_path_buf(),
            passphrase: None,
        })
        .unwrap();
    let ca = authority.ca_der();
    std::fs::write(dir.join("ca.crt"), &ca).unwrap();
    std::fs::write(dir.join("device.crt"), b"cert").unwrap();
    std::fs::write(dir.join("options.xml"), b"<o/>").unwrap();
    std::fs::write(dir.join("routes.xml"), b"<routes/>").unwrap();
    std::fs::write(dir.join("device.key"), b"key").unwrap();
    let mut s = Settings::defaults();
    s.server = Some("10.0.0.5:5959".into());
    s.psk = Some([7; 32]);
    s.require = true;
    s.site_lock = true;
    s.save(&dir.join(SETTINGS_FILE)).unwrap();
    sites::move_to_slots(&dir, &mut s).unwrap();
    assert_eq!(s.site.as_deref(), Some("site-1"));
    let slot = dir.join("sites/site-1");
    for f in [
        "ca.crt",
        "device.crt",
        "options.xml",
        "routes.xml",
        "device.key",
    ] {
        assert!(slot.join(f).exists(), "{f} in the slot");
    }
    for f in ["ca.crt", "device.crt", "options.xml", "routes.xml"] {
        assert!(!dir.join(f).exists(), "{f} moved, not copied");
    }
    let saved = Settings::load(&dir.join(SETTINGS_FILE));
    assert_eq!(
        (saved.site.as_deref(), saved.server.as_deref()),
        (Some("site-1"), Some("10.0.0.5:5959"))
    );
    let rec = std::fs::read_to_string(slot.join("site.xml")).unwrap();
    assert!(rec.contains(&authority.ca_fingerprint()[..16]), "{rec}");
    assert!(rec.contains("10.0.0.5:5959"), "{rec}");
    // The machine's own: its settings without the site (nor its passphrase).
    let own = Settings::load(&dir.join(sites::OWN));
    assert_eq!(
        (own.server, own.site, own.psk, own.require),
        (None, None, None, true)
    );
    // The site's lock stays the site's: not the machine's own, or every later site
    // started locked (bug run 2026-12-02).
    assert!(!own.site_lock);
    assert!(
        !slot.join("moving").exists(),
        "the move's mark gone once done"
    );
    // Once moved, nothing again.
    let mut again = saved.clone();
    sites::move_to_slots(&dir, &mut again).unwrap();
    assert_eq!(again, saved);
    assert!(!dir.join("sites/site-2").exists());
    // A move cut short (files in the slot, node.toml not saved): finished in that slot,
    // not a second one (the first was swept with its certificates; bug run 2026-12-02).
    let cut = idn_common::testing::TempDir::new("idn-node-slots-cut");
    std::fs::create_dir_all(cut.join("sites/site-1")).unwrap();
    std::fs::write(cut.join("sites/site-1/moving"), b"").unwrap();
    std::fs::write(cut.join("sites/site-1/ca.crt"), &ca).unwrap();
    std::fs::write(cut.join("device.crt"), b"cert").unwrap();
    let mut c = Settings::defaults();
    c.server = Some("10.0.0.5:5959".into());
    sites::move_to_slots(&cut, &mut c).unwrap();
    assert_eq!(c.site.as_deref(), Some("site-1"));
    assert!(cut.join("sites/site-1/ca.crt").exists());
    assert!(cut.join("sites/site-1/device.crt").exists());
    assert!(cut.join("sites/site-1/site.xml").exists());
    assert!(!cut.join("sites/site-2").exists());
    // A site's files left with no site set: gone.
    let lone = idn_common::testing::TempDir::new("idn-node-slots-lone");
    std::fs::write(lone.join("ca.crt"), &ca).unwrap();
    let mut none = Settings::defaults();
    sites::move_to_slots(&lone, &mut none).unwrap();
    assert!(!lone.join("ca.crt").exists());
    assert!(!lone.join("sites").exists());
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
    let (cert, _) = ca
        .issue(&core.device_key.spki(), "PC", "app", false)
        .unwrap();
    let slot = core
        .join_by_token(&Joined {
            ca: ca.cert_der(),
            cert,
            crl: Vec::new(),
            urls: vec!["wss://sm.example/link".into()],
            name: "PC".into(),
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
