use super::*;

/// A value that goes on a bridge's command line is never taken when it would read as
/// an option there.
#[test]
fn option_like_values_are_refused() {
    let mut a = AudioBridges::default();
    assert!(a.set("mic_name", "--seconds").is_err());
    assert!(a.set("mic_device", "-x").is_err());
    assert!(a.set("apps", "--sdp-file=Name").is_err());
    assert!(a.set("apps", "spotify=-Name").is_err());
    assert!(
        a.set("mic_name", "Booth mic - left").is_ok(),
        "a dash inside is fine"
    );
    assert!(Aes67Send::parse("--sdp-file=Program").is_err());
    assert!(Aes67Send::parse("BOOTH (Program)=--name").is_err());
    assert!(Aes67Recv::parse("--sdp-file").is_err());
    assert!(Aes67Recv::parse("Stage=-x").is_err());
    assert!(parse_list("capture.screens", "-1=Name", &|w| w.to_owned(), true).is_err());
    // (A key the site link has: one it hasn't is refused whatever the value.)
    let mut l = SiteLinkSetting::default();
    assert!(l.set("groups", "--port").is_err());
    assert!(l.set("groups", "-x, Choir").is_err());
    assert!(
        l.set("groups", "Choir, Band-2").is_ok(),
        "a dash inside is fine"
    );
}

#[test]
fn bridges_round_trip_and_make_their_commands() {
    let mut b = AudioBridges::default();
    assert_eq!(b.to_element().to_xml(), Element::new("audio").to_xml());
    b.set("mic", "on").unwrap();
    b.set("apps", "spotify=Spotify, teams.exe, chrome=Browser sound")
        .unwrap();
    assert_eq!(b.apps[1], ("teams.exe".into(), "Teams".into()));
    assert_eq!(AudioBridges::from_element(&b.to_element()), b);
    assert!(b.set("mic", "maybe").is_err());
    assert!(b.set("apps", "a=\"b\"").is_err());
    let c = b.commands();
    assert_eq!(c[0], ["audio", "mic", "--name", MIC_NAME]);
    assert_eq!(
        c[3],
        [
            "audio",
            "send",
            "--app",
            "chrome",
            "--name",
            "Browser sound"
        ]
    );
    b.set("apps", "").unwrap();
    b.set("mic", "").unwrap();
    assert!(b.commands().is_empty());
    b.set("speaker", "on").unwrap();
    assert_eq!(AudioBridges::from_element(&b.to_element()), b);
    assert_eq!(b.commands(), [["audio", "speaker", "--name", SPEAKER_NAME]]);
}

#[test]
fn capture_bridges_round_trip_and_make_their_commands() {
    let mut c = CaptureBridges::default();
    c.set("screens", "1, 2=Slides|cpu").unwrap();
    c.set("webcams", "HD Pro Webcam C920=Pulpit cam|force")
        .unwrap();
    assert_eq!(
        c.screens[0],
        CaptureSource {
            what: "1".into(),
            name: "Screen 1".into(),
            encoding: None,
            format: None,
            control: false,
            game: false,
            sound: None,
        }
    );
    assert_eq!(c.screens[1].encoding, Some(Encoding::Cpu));
    assert_eq!(CaptureBridges::from_element(&c.to_element()), c);
    assert!(c.clone().set("screens", "1=A|fast").is_err());
    // A screen that takes control (R.25), with its encoding or without; not a webcam.
    let mut k = CaptureBridges::default();
    k.set("screens", "1=Booth|control, 2=Slides|cpu|control")
        .unwrap();
    assert!(k.screens.iter().all(|s| s.control));
    assert_eq!(k.screens[1].encoding, Some(Encoding::Cpu));
    assert_eq!(CaptureBridges::from_element(&k.to_element()), k);
    assert_eq!(
        k.commands()[0],
        [
            "capture",
            "--screen",
            "1",
            "--name",
            "Booth",
            "--control",
            "--sound"
        ]
    );
    assert!(k.clone().set("webcams", "Cam=Pulpit|control").is_err());
    // For games (R.25 stage 2): kept, and given to the capture; not a webcam.
    let mut g = CaptureBridges::default();
    g.set("screens", "1=Game|control|game").unwrap();
    assert!(g.screens[0].game && g.screens[0].control);
    assert_eq!(CaptureBridges::from_element(&g.to_element()), g);
    assert_eq!(
        g.commands()[0],
        [
            "capture",
            "--screen",
            "1",
            "--name",
            "Game",
            "--control",
            "--game",
            "--sound"
        ]
    );
    assert!(g.clone().set("webcams", "Cam=Pulpit|game").is_err());
    // The computer's sound: with control unless `|nosound`, without
    // it when `|sound`; kept as written; not a webcam.
    let mut a = CaptureBridges::default();
    a.set(
        "screens",
        "1=Booth|control|nosound, 2=Slides|sound, 3=Plain",
    )
    .unwrap();
    assert_eq!(a.screens[0].sound, Some(false));
    assert!(!a.screens[0].with_sound() && a.screens[1].with_sound() && !a.screens[2].with_sound());
    assert_eq!(CaptureBridges::from_element(&a.to_element()), a);
    assert!(!a.commands()[0].contains(&"--sound".to_owned()));
    assert_eq!(a.commands()[1].last().map(String::as_str), Some("--sound"));
    assert!(!a.commands()[2].contains(&"--sound".to_owned()));
    assert!(a.clone().set("webcams", "Cam=Pulpit|sound").is_err());
    let status = Element::new("status")
        .with_child(Element::new("audio").with_attr("mic", "true"))
        .with_child(c.to_element());
    let all = commands_of(&status);
    assert_eq!(all.len(), 4);
    assert_eq!(all[1], ["capture", "--screen", "1", "--name", "Screen 1"]);
    assert_eq!(
        all[2],
        [
            "capture",
            "--screen",
            "2",
            "--name",
            "Slides",
            "--encoding",
            "cpu"
        ]
    );
    assert_eq!(
        all[3],
        [
            "capture",
            "--webcam",
            "HD Pro Webcam C920",
            "--name",
            "Pulpit cam",
            "--encoding",
            "force"
        ]
    );
}

#[test]
fn captions_run_with_a_source() {
    let mut c = CaptionsSetting::default();
    c.set("on", "true").unwrap();
    assert!(c.command().is_none(), "no source: no service");
    c.set("source", "MIXER (Sermon)").unwrap();
    c.set("model", "small.en").unwrap();
    c.set("words", "Pastor Okafor, Ephesians").unwrap();
    c.set("name", "Main Hall Captions").unwrap();
    assert_eq!(CaptionsSetting::from_element(&c.to_element()), c);
    assert_eq!(
        c.command().unwrap(),
        [
            "captions",
            "MIXER (Sermon)",
            "--model",
            "small.en",
            "--words",
            "Pastor Okafor, Ephesians",
            "--name",
            "Main Hall Captions"
        ]
    );
    // A desk's matrix: channels 37 and 38 of its source.
    c.set("source", "BOOTH (Mixer)|ch=37").unwrap();
    assert_eq!(CaptionsSetting::from_element(&c.to_element()), c);
    assert_eq!(
        c.command().unwrap()[1..4],
        ["BOOTH (Mixer)", "--channels", "37,38"]
    );
    assert!(c.set("source", "BOOTH (Mixer)|ch=x").is_err());
    // Another language: passed on; an English-only model with it runs as auto.
    c.set("lang", "es").unwrap();
    assert_eq!(CaptionsSetting::from_element(&c.to_element()), c);
    let cmd = c.command().unwrap();
    assert!(cmd.windows(2).any(|w| w == ["--lang", "es"]), "{cmd:?}");
    assert!(
        !cmd.iter().any(|a| a == "--model"),
        "small.en isn't Spanish: {cmd:?}"
    );
    c.set("model", "small").unwrap();
    assert!(
        c.command()
            .unwrap()
            .windows(2)
            .any(|w| w == ["--model", "small"])
    );
    assert!(c.set("lang", "Spanish").is_err() && c.set("lang", "e").is_err());
    c.set("lang", "EN").unwrap();
    assert!(c.lang.is_none(), "English is the default");
    c.set("model", "auto").unwrap();
    assert!(c.model.is_none());
    assert!(c.set("model", "gpt").is_err() && c.set("name", "A (B)").is_err());
    // Where whisper runs: auto by default (nothing passed), the CPU as --cpu, anything
    // else as --gpu.
    assert!(c.gpu.is_none());
    let no_gpu = |c: &CaptionsSetting| {
        let cmd = c.command().unwrap();
        !cmd.iter().any(|a| a == "--gpu" || a == "--cpu")
    };
    assert!(no_gpu(&c));
    c.set("gpu", "CPU").unwrap();
    assert_eq!(c.gpu.as_deref(), Some("cpu"));
    assert_eq!(CaptionsSetting::from_element(&c.to_element()), c);
    assert_eq!(
        c.command().unwrap().last().map(String::as_str),
        Some("--cpu")
    );
    for (v, arg) in [
        ("integrated", "integrated"),
        ("Integrated", "integrated"),
        ("1", "1"),
        ("RTX 3060", "RTX 3060"),
    ] {
        c.set("gpu", v).unwrap();
        assert_eq!(CaptionsSetting::from_element(&c.to_element()), c);
        let cmd = c.command().unwrap();
        assert!(cmd.windows(2).any(|w| w == ["--gpu", arg]), "{v}: {cmd:?}");
    }
    assert!(c.set("gpu", "--cpu").is_err() && c.set("gpu", "a \"b\"").is_err());
    // `any` kept as `integrated`; the explicit forms passed as they are.
    c.set("gpu", "Any").unwrap();
    assert_eq!(c.gpu.as_deref(), Some("integrated"));
    c.set("gpu", "name:3060").unwrap();
    assert!(
        c.command()
            .unwrap()
            .windows(2)
            .any(|w| w == ["--gpu", "name:3060"])
    );
    // No control characters (a tab, an escape, NUL, a line break inside).
    for bad in [
        "RTX\t3060",
        "RTX\u{1b}[0m",
        "a\0b",
        "RTX\n3060",
        "RTX\u{85}3060",
    ] {
        assert!(c.set("gpu", bad).is_err(), "{bad:?}");
    }
    assert_eq!(
        c.gpu.as_deref(),
        Some("name:3060"),
        "a refused value changes nothing"
    );
    c.set("gpu", "auto").unwrap();
    assert!(c.gpu.is_none() && no_gpu(&c));
    c.set("gpu", "integrated").unwrap();
    c.set("gpu", "").unwrap();
    assert!(c.gpu.is_none(), "empty: auto");
    let status = Element::new("status").with_child(c.to_element());
    assert!(services_of(&status).iter().any(|s| s.id == "captions"));
}

#[test]
fn routers_are_listed_and_switched_and_run_by_the_node_itself() {
    let mut r = RoutersSetting::default();
    r.set(
        "list",
        "Lobby=BOOTH (Program); Stage=\nOverflow=CAM-1 (Main)",
    )
    .unwrap();
    assert_eq!(
        r.text(),
        "Lobby=BOOTH (Program); Stage=; Overflow=CAM-1 (Main)"
    );
    assert_eq!(RoutersSetting::from_element(&r.to_element()), r);
    r.set("route", "stage = CAM-2 (Main)").unwrap();
    assert_eq!(r.routers[1], ("Stage".into(), "CAM-2 (Main)".into()));
    for (k, v) in [
        ("list", "A=X (1); a=Y (2)"),
        // The same name to the router set, which lower-cases any letter.
        ("list", "É=X (1); é=Y (2)"),
        ("list", "A (B)=X (1)"),
        ("list", "-x=X (1)"),
        ("list", "A=X (1)|ch=3"),
        ("route", "Nobody=X (1)"),
        ("colour", "red"),
    ] {
        assert!(r.set(k, v).is_err(), "{k}={v} refused");
    }
    assert_eq!(r.routers.len(), 3, "a refused list leaves it as it was");
    // Switched by its name in any letter's case, as the list's check.
    let mut e = RoutersSetting::default();
    e.set("list", "Église=X (1)").unwrap();
    e.set("route", "ÉGLISE=Y (2)").unwrap();
    assert_eq!(e.routers[0], ("Église".into(), "Y (2)".into()));
    // Run in the Node's own process (a RouterSet), not as a service of their own.
    let status = Element::new("status").with_child(r.to_element());
    assert!(!services_of(&status).iter().any(|s| s.id == "routers"));
}

#[test]
fn omt_bridges_round_trip_and_make_their_commands() {
    let mut o = OmtBridges::default();
    o.set("sends", "BOOTH (Program)=Program; MIXER (Main)=Main mix")
        .unwrap();
    o.set(
        "recvs",
        "VMIX (Output 1)=vMix out; omt://10.0.0.9:6400=Camera",
    )
    .unwrap();
    assert_eq!(OmtBridges::from_element(&o.to_element()), o);
    let status = Element::new("status").with_child(o.to_element());
    let s = services_of(&status);
    let x = s.iter().find(|x| x.id == "omt-send:Program").unwrap();
    assert_eq!(
        x.args.as_deref().unwrap(),
        ["omt", "send", "BOOTH (Program)", "--name", "Program"]
    );
    let y = s.iter().find(|x| x.id == "omt-recv:Camera").unwrap();
    assert_eq!((y.kind, y.runs), ("omt_recv", Runs::Node));
    assert_eq!(y.args.as_deref().unwrap()[2], "omt://10.0.0.9:6400");
    for bad in [
        "X (Y)",
        "X (Y)=",
        "X (Y)=a (b)",
        "-x=Name",
        "A (B)=n; C (D)=n",
    ] {
        assert!(o.clone().set("sends", bad).is_err(), "{bad}");
    }
}

/// How far back restarts are counted: an hour unless set, within its limits.
#[test]
fn the_restart_window_is_an_hour_unless_set() {
    let mut a = AppsSetting::default();
    assert_eq!(a.window().as_secs(), 3600);
    assert_eq!(a.to_element().attr("restart_window"), None);
    a.set("restart_window", "600").unwrap();
    assert_eq!(a.window().as_secs(), 600);
    assert_eq!(AppsSetting::from_element(&a.to_element()), a);
    for bad in ["59", "86401", "-1", "on"] {
        assert!(a.set("restart_window", bad).is_err(), "{bad}");
    }
    a.set("restart_window", "").unwrap();
    assert_eq!(a, AppsSetting::default());
}

/// A crash is an event of its own with how often it was lately; a restart asked for is
/// only told.
#[test]
fn a_restart_as_an_event() {
    use idn_common::supervisor::{Restart, Told, Why};
    use std::time::{Duration, Instant};
    let mut t = Told {
        args: vec!["mixer".into()],
        restart: Restart {
            at: Instant::now(),
            code: None,
            signal: Some(11),
            ran: Duration::from_secs(754),
            why: Why::Crashed,
        },
        again_in: Duration::ZERO,
        restarts_in_window: 4,
        crashes_in_window: 3,
        window: Duration::from_secs(3600),
    };
    let e = restart_event("mixer", "IDN Mixer", &t);
    assert_eq!((e.name, e.level), ("service_crashed", "warning"));
    assert_eq!(
        e.text,
        "IDN Mixer crashed (signal 11) after running 12 min: started again at once; \
         3 crashes in the last 60 min"
    );
    assert_eq!(e.fields["service"], "mixer");
    assert_eq!(e.fields["crashes_in_window"], 3);
    assert_eq!(e.fields["ran_s"], 754);
    t.restart.why = Why::Asked;
    t.restart.signal = None;
    t.restart.code = Some(75);
    t.again_in = Duration::from_secs(5);
    let e = restart_event("mixer", "IDN Mixer", &t);
    assert_eq!((e.name, e.level), ("service_restarted", "info"));
    assert_eq!(
        e.text,
        "IDN Mixer asked to be started again after running 12 min: started again in 5 s"
    );
}

#[test]
fn the_switcher_and_mixer_start_in_the_session_when_set() {
    let mut a = AppsSetting::default();
    a.set("switcher", "true").unwrap();
    assert_eq!(AppsSetting::from_element(&a.to_element()), a);
    assert!(a.set("mixer", "maybe").is_err() && a.set("player", "true").is_err());
    let status = Element::new("status")
        .with_child(a.to_element())
        .with_child(ServicesOff::parse("").to_element());
    let s = services_of(&status);
    let x = s.iter().find(|x| x.id == "switcher").unwrap();
    assert_eq!((x.runs, x.on), (Runs::Session, true));
    assert_eq!(x.args.as_deref(), Some(&["switcher".to_owned()][..]));
    // Listed while its autostart is off (switched on from the panel), not running.
    let m = s.iter().find(|x| x.id == "mixer").unwrap();
    assert_eq!((m.on, m.auto), (false, false), "the mixer not set");
    // The display service (idn-display.md §D.8): `apps.display`, `idn display --service`.
    let d = s.iter().find(|x| x.id == "display").unwrap();
    assert_eq!((d.runs, d.on), (Runs::Session, false));
    a.set("display", "on").unwrap();
    assert_eq!(AppsSetting::from_element(&a.to_element()), a);
    let s = services_of(&Element::new("status").with_child(a.to_element()));
    let d = s.iter().find(|x| x.id == "display").unwrap();
    assert_eq!((d.on, d.auto), (true, true));
    assert_eq!(
        d.args.as_deref(),
        Some(&["display".to_owned(), "--service".to_owned()][..])
    );
    // From boot by the Node instead (Linux, no desktop: KMS, §D.8.9).
    a.set("display_boot", "true").unwrap();
    assert_eq!(AppsSetting::from_element(&a.to_element()), a);
    let s = services_of(&Element::new("status").with_child(a.to_element()));
    let d = s.iter().find(|x| x.id == "display").unwrap();
    let runs = if cfg!(target_os = "linux") {
        Runs::Node
    } else {
        Runs::Session
    };
    assert_eq!((d.runs, d.on), (runs, true));
}

#[test]
fn the_site_manager_is_a_node_service_when_on() {
    let mut m = SiteManagerSetting::default();
    assert!(m.command().is_none());
    m.set("on", "true").unwrap();
    assert_eq!(m.command().unwrap(), ["discovery-server", "--site-manager"]);
    m.set("port", "29203").unwrap();
    assert_eq!(SiteManagerSetting::from_element(&m.to_element()), m);
    assert_eq!(
        m.command().unwrap(),
        [
            "discovery-server",
            "--site-manager",
            "--panel-port",
            "29203"
        ]
    );
    assert!(m.set("on", "maybe").is_err() && m.set("port", "0").is_err());
    m.set("http_port", "8081").unwrap();
    m.set("quic_port", "off").unwrap();
    assert_eq!(SiteManagerSetting::from_element(&m.to_element()), m);
    assert_eq!(
        m.command().unwrap()[4..],
        ["--http-port", "8081", "--quic-port", "off"]
    );
    assert!(m.set("http_port", "off").is_err());
    let status = Element::new("status").with_child(m.to_element());
    let x = services_of(&status)
        .into_iter()
        .find(|x| x.id == "sitemanager")
        .unwrap();
    assert_eq!((x.kind, x.runs, x.on), ("sitemanager", Runs::Node, true));
}

#[test]
fn idn_data_is_a_node_service_when_on() {
    let mut d = DataSetting::default();
    assert!(d.command().is_none());
    d.set("on", "true").unwrap();
    d.set("port", "7976").unwrap();
    d.set("library", "on").unwrap();
    assert!(d.library);
    assert_eq!(DataSetting::from_element(&d.to_element()), d);
    assert_eq!(d.command().unwrap(), ["data", "--port", "7976"]);
    assert!(d.set("on", "maybe").is_err() && d.set("port", "0").is_err());
    let status = Element::new("status").with_child(d.to_element());
    let s = services_of(&status);
    let x = s.iter().find(|x| x.id == "data").unwrap();
    assert_eq!((x.kind, x.runs, x.on), ("data", Runs::Node, true));
}

#[test]
fn listening_round_trips_and_makes_its_command() {
    let mut l = ListenSetting::default();
    assert!(l.command().is_none(), "no channels: no service");
    l.set(
        "channels",
        "English=MIXER (Main); Español = BOOTH (Mixer)|ch=39\nASL=CAM (Interpreter)",
    )
    .unwrap();
    l.set("port", "8080").unwrap();
    l.set("title", "Grace Church").unwrap();
    l.set("kbps", "48").unwrap();
    assert_eq!(ListenSetting::from_element(&l.to_element()), l);
    assert_eq!(
        l.command().unwrap(),
        [
            "listen",
            "--port",
            "8080",
            "--title",
            "Grace Church",
            "--kbps",
            "48",
            "English=MIXER (Main)",
            "Español=BOOTH (Mixer)|ch=39",
            "ASL=CAM (Interpreter)",
        ]
    );
    let s = services(
        "BOX",
        48_000,
        &AudioBridges::default(),
        &CaptureBridges::default(),
        &SiteLinkSetting::default(),
        &Aes67Bridges::default(),
        &l,
        &DataSetting::default(),
        &OmtBridges::default(),
        &CaptionsSetting::default(),
        &SiteManagerSetting::default(),
        &AppsSetting::default(),
        &NetAudioSetting::default(),
        &ServicesOff::default(),
        &ServicesNow::default(),
    );
    let x = s.iter().find(|x| x.id == "listen").unwrap();
    assert_eq!((x.runs, x.on), (Runs::Node, true));
    assert!(
        !s.iter().any(|x| x.id == "data"),
        "IDN Data off: no service"
    );
    // Refused, the setting left as it was.
    for (k, v) in [
        ("channels", "English"),
        ("channels", "=MIXER (Main)"),
        ("channels", "-x=MIXER (Main)"),
        ("channels", "A=X (1)|ch=0"),
        ("channels", "A=X (1)|ch=64"),
        ("channels", "A=X (1); A=X (2)"),
        ("port", "0"),
        ("kbps", "999"),
        ("title", "--port"),
    ] {
        assert!(l.clone().set(k, v).is_err(), "{k}={v}");
    }
    // Emptied: no channels, no service.
    l.set("channels", "").unwrap();
    assert!(l.command().is_none());
}

#[test]
fn aes67_bridges_round_trip_and_make_their_commands() {
    let mut a = Aes67Bridges::default();
    a.set(
        "sends",
        "BOOTH (Program)=Program, main|ch=8; BOOTH (Pulpit)=Pulpit|group=239.69.1.2",
    )
    .unwrap();
    a.set("recvs", "Stage box 1=Stage|low\nConsole out")
        .unwrap();
    assert_eq!(
        a.sends[0],
        Aes67Send {
            source: "BOOTH (Program)".into(),
            name: "Program, main".into(),
            channels: Some(8),
            group: None
        }
    );
    assert_eq!(
        a.recvs[1],
        Aes67Recv {
            stream: "Console out".into(),
            name: None,
            low_latency: false
        }
    );
    assert_eq!(Aes67Bridges::from_element(&a.to_element()), a);
    assert!(
        a.clone().set("sends", "BOOTH (Program)").is_err(),
        "no stream name"
    );
    assert!(a.clone().set("sends", "A (b)=X|ch=65").is_err());
    assert!(
        a.clone().set("sends", "A (b)=X|group=10.0.0.1").is_err(),
        "not multicast"
    );
    assert!(
        a.clone().set("sends", "A (b)=X; C (d)=X").is_err(),
        "two streams of one name"
    );
    assert!(a.clone().set("recvs", "S|fast").is_err());
    let st = Element::new("status").with_child(a.to_element());
    let s = services_of(&st);
    let send = s
        .iter()
        .find(|s| s.id == "aes67-send:Program, main")
        .unwrap();
    assert_eq!(send.runs, Runs::Node);
    assert_eq!(
        send.args.as_deref().unwrap(),
        [
            "audio",
            "aes67",
            "send",
            "BOOTH (Program)",
            "--name",
            "Program, main",
            "--channels",
            "8"
        ]
    );
    let recv = s.iter().find(|s| s.id == "aes67-recv:Stage box 1").unwrap();
    assert_eq!(recv.title, "Stage");
    assert_eq!(
        recv.args.as_deref().unwrap(),
        [
            "audio",
            "aes67",
            "recv",
            "Stage box 1",
            "--name",
            "Stage",
            "--low-latency"
        ]
    );
    assert!(
        commands_of(&st).is_empty(),
        "run by the Node service, not the session"
    );
}

#[test]
fn services_switch_off_and_keep_their_settings() {
    let mut audio = AudioBridges::default();
    audio.set("apps", "spotify=Spotify").unwrap();
    let mut capture = CaptureBridges::default();
    capture.set("screens", "1=Slides").unwrap();
    let mut link = SiteLinkSetting::default();
    link.set("mode", "remote").unwrap();
    let off = ServicesOff::parse("screen:1\nsitelink");
    let st = Element::new("status")
        .with_child(audio.to_element())
        .with_child(capture.to_element())
        .with_child(link.to_element())
        .with_child(off.to_element());
    let s = services_of(&st);
    let on = |id: &str| s.iter().find(|s| s.id == id).map(|s| s.on);
    assert_eq!(
        on("mic"),
        Some(false),
        "listed while off, switched by audio.mic"
    );
    assert_eq!(on("app:spotify"), Some(true));
    assert_eq!(on("screen:1"), Some(false));
    assert_eq!(on("sitelink"), Some(false));
    if cfg!(windows) || cfg!(target_os = "linux") {
        assert_eq!(
            commands_of(&st),
            [["audio", "send", "--app", "spotify", "--name", "Spotify"]]
        );
    } else {
        assert!(
            commands_of(&st).is_empty(),
            "a program's sound alone is Windows'"
        );
        assert!(
            s.iter()
                .any(|s| s.id == "app:spotify" && s.unsupported.is_some())
        );
    }
    assert_eq!(ServicesOff::parse(&off.text()), off);
}

/// The panel's two switches (2026-11-05): on now (until the Node starts again) and started
/// by itself; the switcher and the mixer listed always, their autostart the second.
#[test]
fn services_switch_on_now_apart_from_starting_by_themselves() {
    let mut capture = CaptureBridges::default();
    capture.set("screens", "1=Slides").unwrap();
    let off = ServicesOff::parse("screen:1");
    let now = ServicesNow::parse("screen:1=1\nmixer=1\nmic=0");
    assert_eq!(ServicesNow::parse(&now.text()), now);
    let mut apps = AppsSetting::default();
    apps.set("switcher", "true").unwrap();
    let st = Element::new("status")
        .with_child(capture.to_element())
        .with_child(apps.to_element())
        .with_child(off.element_with(&now));
    let s = services_of(&st);
    let get = |id: &str| s.iter().find(|s| s.id == id).map(|s| (s.on, s.auto));
    assert_eq!(
        get("screen:1"),
        Some((true, false)),
        "on now, not by itself"
    );
    assert_eq!(get("switcher"), Some((true, true)), "its autostart");
    assert_eq!(get("mixer"), Some((true, false)), "listed, on now");
    assert_eq!(get("mic"), Some((false, false)));
    let cmds = commands_of(&st);
    let with_rate = |id: &str| vec![id.to_owned()];
    assert!(cmds.contains(&with_rate("mixer")), "{cmds:?}");
    assert!(cmds.contains(&with_rate("switcher")), "{cmds:?}");
}

#[test]
fn the_site_link_setting_round_trips_and_makes_its_command() {
    let mut l = SiteLinkSetting::default();
    assert_eq!(l.command(), None);
    l.set("mode", "remote").unwrap();
    l.set("limit", "25").unwrap();
    assert_eq!(SiteLinkSetting::from_element(&l.to_element()), l);
    assert_eq!(l.command().unwrap(), ["link", "connect", "--limit", "25"]);
    assert!(l.set("mode", "gateway").is_err());
    assert!(l.set("mode", "both").is_err());
    assert!(l.set("limit", "0").is_err());
    // Run by the Node service, not as a bridge.
    let status = Element::new("status").with_child(l.to_element());
    assert!(commands_of(&status).is_empty());
}

/// `v` with each of `values` set by `set` (a bad value fails the test).
fn set_all<T>(
    mut v: T,
    set: fn(&mut T, &str, &str) -> Result<(), String>,
    values: &[(&str, &str)],
) -> T {
    for (k, x) in values {
        set(&mut v, k, x).unwrap_or_else(|e| panic!("{k}={x}: {e}"));
    }
    v
}

fn every_capture() -> CaptureBridges {
    set_all(
        CaptureBridges::default(),
        CaptureBridges::set,
        &[
            (
                "screens",
                "1=Main|cpu|control|sound, 2|h264|game, :0=X|nosound",
            ),
            ("webcams", "Cam A=Lectern|offer"),
        ],
    )
}

fn every_sitelink() -> SiteLinkSetting {
    set_all(
        SiteLinkSetting::default(),
        SiteLinkSetting::set,
        &[
            ("mode", "remote"),
            ("limit", "40"),
            ("groups", "public,stage"),
            ("sound", "opus"),
            ("direct", "off"),
        ],
    )
}

fn every_aes67() -> Aes67Bridges {
    set_all(
        Aes67Bridges::default(),
        Aes67Bridges::set,
        &[
            (
                "sends",
                "BOOTH (Program)=Program|ch=2|group=239.69.1.2; BOOTH (Aux)=Aux",
            ),
            ("recvs", "Stage=Stage In|low; Lobby"),
        ],
    )
}

fn every_listen() -> ListenSetting {
    set_all(
        ListenSetting::default(),
        ListenSetting::set,
        &[
            (
                "channels",
                "English=MIXER (Main); Spanish=MIXER (Spanish)|ch=3",
            ),
            ("port", "8080"),
            ("title", "Listen here"),
            ("kbps", "96"),
        ],
    )
}

fn every_data() -> DataSetting {
    set_all(
        DataSetting::default(),
        DataSetting::set,
        &[("on", "on"), ("port", "29299"), ("library", "on")],
    )
}

fn every_omt() -> OmtBridges {
    set_all(
        OmtBridges::default(),
        OmtBridges::set,
        &[
            ("sends", "BOOTH (Program)=Program"),
            ("recvs", "OMTPC (Cam)=Cam 1"),
        ],
    )
}

fn every_netaudio() -> NetAudioSetting {
    set_all(
        NetAudioSetting::default(),
        NetAudioSetting::set,
        &[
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
            ("controllers", "10.0.0.4,10.0.0.5"),
        ],
    )
}

/// The writers as they were before each value's text came from one accessor,
/// kept to hold the elements to the same bytes.
fn old_capture(c: &CaptureBridges) -> Element {
    let mut e = Element::new("capture");
    if !c.screens.is_empty() {
        e = e.with_attr("screens", &list_text(&c.screens));
    }
    if !c.webcams.is_empty() {
        e = e.with_attr("webcams", &list_text(&c.webcams));
    }
    e
}

fn old_sitelink(s: &SiteLinkSetting) -> Element {
    let mut e = Element::new("sitelink");
    match s.mode {
        SiteLinkMode::Off => {}
        SiteLinkMode::Remote => e = e.with_attr("mode", "remote"),
    }
    if let Some(l) = s.limit {
        e = e.with_attr("limit", &l.to_string());
    }
    if let Some(g) = &s.groups {
        e = e.with_attr("groups", g);
    }
    if let Some(v) = &s.sound {
        e = e.with_attr("sound", v);
    }
    if let Some(v) = &s.direct {
        e = e.with_attr("direct", v);
    }
    e
}

fn old_aes67(a: &Aes67Bridges) -> Element {
    let mut e = Element::new("aes67");
    if !a.sends.is_empty() {
        let t: Vec<String> = a.sends.iter().map(Aes67Send::text).collect();
        e = e.with_attr("sends", &t.join("; "));
    }
    if !a.recvs.is_empty() {
        let t: Vec<String> = a.recvs.iter().map(Aes67Recv::text).collect();
        e = e.with_attr("recvs", &t.join("; "));
    }
    e
}

fn old_listen(l: &ListenSetting) -> Element {
    let mut e = Element::new("listen");
    if !l.channels.is_empty() {
        e = e.with_attr("channels", &l.channels_text());
    }
    if let Some(p) = l.port {
        e = e.with_attr("port", &p.to_string());
    }
    if let Some(t) = &l.title {
        e = e.with_attr("title", t);
    }
    if let Some(k) = l.kbps {
        e = e.with_attr("kbps", &k.to_string());
    }
    e
}

fn old_data(d: &DataSetting) -> Element {
    let b = |x: bool| if x { "true" } else { "false" };
    let mut e = Element::new("data")
        .with_attr("on", b(d.on))
        .with_attr("library", b(d.library));
    if let Some(p) = d.port {
        e = e.with_attr("port", &p.to_string());
    }
    e
}

fn old_omt(o: &OmtBridges) -> Element {
    Element::new("omt")
        .with_attr("sends", &OmtBridges::list_text(&o.sends))
        .with_attr("recvs", &OmtBridges::list_text(&o.recvs))
}

fn old_netaudio(n: &NetAudioSetting) -> Element {
    let num = |n: Option<u32>| n.map(|n| n.to_string()).unwrap_or_default();
    Element::new("netaudio")
        .with_attr("on", if n.on { "true" } else { "false" })
        .with_attr("device", n.device.as_deref().unwrap_or(""))
        .with_attr("channels", &num(n.channels.map(u32::from)))
        .with_attr("latency", &num(n.latency_ms))
        .with_attr("receivers_latency", &num(n.receivers_latency_ms))
        .with_attr(
            "interface",
            &n.interface.map(|a| a.to_string()).unwrap_or_default(),
        )
        .with_attr("desk", if n.desk { "true" } else { "false" })
        .with_attr("desk_name", n.desk_name.as_deref().unwrap_or(""))
        .with_attr("desk_block", &num(n.desk_block))
        .with_attr("desk_outputs", &num(n.desk_outputs.map(u32::from)))
        .with_attr("read_only", if n.read_only { "true" } else { "false" })
        .with_attr("locked", if n.locked { "true" } else { "false" })
        .with_attr("controllers", &n.controllers_text())
}

/// Each section whose values' texts now come from its accessors writes the same element,
/// byte for byte, as before: all unset and all set.
#[test]
fn the_sections_write_what_they_wrote_before() {
    let xml = |e: Element| e.to_xml();
    for c in [CaptureBridges::default(), every_capture()] {
        assert_eq!(xml(c.to_element()), xml(old_capture(&c)));
    }
    for s in [SiteLinkSetting::default(), every_sitelink()] {
        assert_eq!(xml(s.to_element()), xml(old_sitelink(&s)));
    }
    for a in [Aes67Bridges::default(), every_aes67()] {
        assert_eq!(xml(a.to_element()), xml(old_aes67(&a)));
    }
    for l in [ListenSetting::default(), every_listen()] {
        assert_eq!(xml(l.to_element()), xml(old_listen(&l)));
    }
    for d in [DataSetting::default(), every_data()] {
        assert_eq!(xml(d.to_element()), xml(old_data(&d)));
    }
    for o in [OmtBridges::default(), every_omt()] {
        assert_eq!(xml(o.to_element()), xml(old_omt(&o)));
    }
    for n in [NetAudioSetting::default(), every_netaudio()] {
        assert_eq!(xml(n.to_element()), xml(old_netaudio(&n)));
    }
    // The accessors give each value as the element has it ("" where it isn't written).
    let c = every_capture();
    assert_eq!(
        c.to_element().attr("screens"),
        Some(c.screens_text().as_str())
    );
    assert_eq!(
        c.to_element().attr("webcams"),
        Some(c.webcams_text().as_str())
    );
    let s = every_sitelink();
    assert_eq!(s.to_element().attr("mode"), s.mode.name());
    assert_eq!(SiteLinkSetting::default().mode.name(), None);
    assert_eq!(s.to_element().attr("limit"), s.limit_text().as_deref());
    let n = every_netaudio();
    assert_eq!(n.interface_text(), "10.0.0.9");
    assert_eq!(n.desk_block_text(), "128");
    assert_eq!(NetAudioSetting::default().channels_text(), "");
}

/// Every section, all set, writes exactly the keys the settings document and the
/// settings table take for it (`*_KEYS`): the document's keys are the element's
/// attributes.
#[test]
fn every_key_is_an_attribute_of_its_section() {
    fn names(e: Element) -> Vec<String> {
        let mut n: Vec<String> = e.attrs.into_iter().map(|(k, _)| k).collect();
        n.sort();
        n
    }
    fn keys(k: &[&str]) -> Vec<String> {
        let mut n: Vec<String> = k.iter().map(|k| (*k).to_owned()).collect();
        n.sort();
        n
    }
    let audio = set_all(
        AudioBridges::default(),
        AudioBridges::set,
        &[
            ("mic", "on"),
            ("mic_name", "Pulpit"),
            ("mic_device", "CABLE Input"),
            ("apps", "spotify=Spotify, teams.exe"),
            ("speaker", "on"),
            ("speaker_name", "Desk"),
            ("x32", "on"),
            ("x32_name", "FOH"),
        ],
    );
    let captions = set_all(
        CaptionsSetting::default(),
        CaptionsSetting::set,
        &[
            ("on", "on"),
            ("source", "MIXER (Sermon)|ch=3"),
            ("model", "base.en"),
            ("words", "Calvary, Hesed"),
            ("name", "Captions EN"),
            ("lang", "es"),
            ("gpu", "cpu"),
        ],
    );
    let routers = set_all(
        RoutersSetting::default(),
        RoutersSetting::set,
        &[("list", "Lobby=BOOTH (Program); Stage=")],
    );
    let sitemanager = set_all(
        SiteManagerSetting::default(),
        SiteManagerSetting::set,
        &[
            ("on", "on"),
            ("port", "29202"),
            ("http_port", "8080"),
            ("quic_port", "off"),
        ],
    );
    let apps = set_all(
        AppsSetting::default(),
        AppsSetting::set,
        &[
            ("switcher", "on"),
            ("mixer", "on"),
            ("display", "on"),
            ("display_boot", "on"),
            ("restart_window", "600"),
        ],
    );
    assert_eq!(names(audio.to_element()), keys(&AUDIO_KEYS));
    assert_eq!(names(every_capture().to_element()), keys(&CAPTURE_KEYS));
    assert_eq!(names(every_sitelink().to_element()), keys(&SITELINK_KEYS));
    assert_eq!(names(every_aes67().to_element()), keys(&AES67_KEYS));
    assert_eq!(names(every_listen().to_element()), keys(&LISTEN_KEYS));
    assert_eq!(names(every_data().to_element()), keys(&DATA_KEYS));
    assert_eq!(names(every_omt().to_element()), keys(&OMT_KEYS));
    assert_eq!(names(captions.to_element()), keys(&CAPTIONS_KEYS));
    assert_eq!(names(every_netaudio().to_element()), keys(&NETAUDIO_KEYS));
    assert_eq!(names(routers.to_element()), keys(&ROUTERS_KEYS));
    assert_eq!(names(sitemanager.to_element()), keys(&SITE_MANAGER_KEYS));
    assert_eq!(names(apps.to_element()), keys(&APPS_KEYS));
}
