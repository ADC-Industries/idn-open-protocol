use super::Running;

/// Voice started with both, as `voice` alone asks for.
const BOTH: idn_voice::model::StartOptions = idn_voice::model::StartOptions {
    voice: true,
    messaging: None,
};

pub(super) fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap()
}

/// A start's result with no Voice in it.
fn nothing_running() -> Running {
    Running::Here(Box::new(idn_voice_server::Running {
        kept: None,
        voice: None,
        ports: Default::default(),
        rt: idn_common::runtime::OwnedRuntime::new(runtime()),
        store: None,
        local: None,
    }))
}

/// Voice dropped inside async code (a host's `Handle` dropped in a task, or while a
/// `#[tokio::test]` unwinds) ends without a panic, as from a plain thread.
#[test]
fn dropped_inside_async_code_without_a_panic() {
    let outer = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let r = nothing_running();
    outer.block_on(async move { drop(r) });
    drop(nothing_running());
}

/// An HTTPS port another program holds is said, as an event too, and taken as soon as it is
/// free: Voice went without it until the Site Manager was started again.
#[test]
fn a_taken_https_port_is_served_once_it_is_free() {
    use std::sync::Arc;
    let dir = idn_common::testing::TempDir::new("idn-sm-voice-port-taken");
    let a = idn_authority::Authority::open(idn_authority::AuthorityConfig {
        state_dir: dir.join("authority"),
        passphrase: Some("voice passphrase".into()),
    })
    .unwrap();
    let sm = dir.join("sm");
    std::fs::create_dir_all(&sm).unwrap();
    let store = idn_store::Store::open_redb(&dir.join("events.redb")).unwrap();
    let journal = crate::journal::Journal::open(&store, &sm, None).unwrap();
    let held = super::bind_tcp("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = held.local_addr().unwrap();
    let parts = super::Parts {
        node: None,
        public_urls: None,
        dir: sm,
        users: Arc::new(crate::users::Users::new(&dir, None)),
        authority: a,
        logins: Default::default(),
        broker: None,
        notices: None,
        data: None,
        backend: None,
        caller: None,
        sessions: None,
        audit: Arc::new(|_: &str, _: &str, _: serde_json::Value| {}),
        trust: Default::default(),
        api_port: None,
        https: Some(Some(addr)),
        door: None,
        door_site: None,
        door_addrs: None,
        log_name: None,
        recordings: Default::default(),
        transcripts: Default::default(),
        options: BOTH,
        journal: Some(journal.clone()),
    };
    let told = || -> Vec<serde_json::Value> {
        let all = journal.after(0, 100).unwrap();
        all.into_iter()
            .filter(|e| e["event"] == super::FAILED)
            .collect()
    };
    let running = super::start_inner(parts).unwrap();
    let found = running.found().unwrap();
    assert_eq!(running.port(), None);
    assert!(running.error().unwrap().contains(&addr.to_string()));
    assert_eq!(found.trouble(), Some(super::trouble::NO_HTTPS));
    let first = told();
    assert_eq!(first.len(), 1, "{first:?}");
    assert_eq!(
        (&first[0]["part"], &first[0]["level"]),
        (&"https".into(), &"error".into())
    );
    drop(held);
    let within = std::time::Duration::from_secs(30);
    idn_common::testing::wait_for("the port served", within, || running.port().is_some());
    assert_eq!(running.port(), Some(addr.port()));
    idn_common::testing::wait_for("its end told", within, || told().len() == 2);
    assert_eq!(told()[1]["over"], true);
    assert_eq!((running.error(), found.trouble()), (None, None));
    assert!(std::net::TcpStream::connect(addr).is_ok());
}

#[test]
fn the_https_port_follows_the_api_on_both_ip_versions() {
    if idn_common::switches::value("IDN_VOICE_HTTPS").is_some() {
        idn_common::testing::skip("host", "IDN_VOICE_HTTPS is set");
        return;
    }
    let a = crate::config::voice_https(None).unwrap().unwrap();
    assert_eq!(a.port(), idn_common::ports::SITE_VOICE);
    assert!(a.ip().is_unspecified() && a.is_ipv6());
    let a = crate::config::voice_https(Some(30000)).unwrap().unwrap();
    assert_eq!(a.port(), 30001);
    let l = super::bind_tcp("[::]:0".parse().unwrap()).unwrap();
    let port = l.local_addr().unwrap().port();
    assert!(
        std::net::TcpStream::connect(("127.0.0.1", port)).is_ok(),
        "IPv4 too"
    );
}

/// A site token for Voice signs its user in with their role now; one for another
/// audience, a stranger's or a withdrawn one doesn't.
#[test]
fn site_tokens_sign_in_the_site_user() {
    use crate::users::{Role, Users};
    use idn_open_protocol::trust::token::Scope;
    let dir = idn_common::testing::TempDir::new("idn-sm-voice-token");
    let a = idn_authority::Authority::open(idn_authority::AuthorityConfig {
        state_dir: dir.join("authority"),
        passphrase: Some("voice passphrase".into()),
    })
    .unwrap();
    let users = Users::new(&dir, None);
    users
        .set("ann", Some("a long password"), Some(Role::Viewer))
        .unwrap();
    let tok = |sub: &str, engine: &str| {
        a.issue_token(sub, sub, engine, "*", Scope::Read, 600)
            .unwrap()
            .0
    };
    let ann = tok("ann", crate::tokens::VOICE_APP);
    let u = super::token_user(&a, &users, &ann)
        .unwrap()
        .expect("signed in");
    assert_eq!((u.name.as_str(), u.admin), ("ann", false));
    assert_eq!(u.roles, vec!["viewer".to_owned()]);
    // Her role now, at most the token's: a read token never an administrator's.
    users.set("ann", None, Some(Role::Admin)).unwrap();
    assert!(!super::token_user(&a, &users, &ann).unwrap().unwrap().admin);
    let control = a
        .issue_token(
            "ann",
            "ann",
            crate::tokens::VOICE_APP,
            "*",
            Scope::Control,
            600,
        )
        .unwrap()
        .0;
    assert!(
        super::token_user(&a, &users, &control)
            .unwrap()
            .unwrap()
            .admin
    );
    users.set("ann", None, Some(Role::Viewer)).unwrap();
    assert!(
        !super::token_user(&a, &users, &control)
            .unwrap()
            .unwrap()
            .admin
    );
    assert!(
        super::token_user(&a, &users, &tok("ann", crate::SITE_API))
            .unwrap()
            .is_none()
    );
    // A name the host issued it for (a PC's, a phone's): a viewer, or an operator for
    // `control`, never an administrator.
    let phone = super::token_user(&a, &users, &tok("phone:alice", crate::tokens::VOICE_APP))
        .unwrap()
        .expect("a host's name signs in");
    assert_eq!(phone.name, "phone:alice");
    assert_eq!(phone.roles, vec!["viewer".to_owned()]);
    let pc = a
        .issue_token(
            "app:pc1",
            "app:pc1",
            crate::tokens::VOICE_APP,
            "*",
            Scope::Control,
            600,
        )
        .unwrap()
        .0;
    let pc = super::token_user(&a, &users, &pc).unwrap().unwrap();
    assert_eq!((pc.roles[0].as_str(), pc.admin), ("operator", false));
    assert!(super::token_user(&a, &users, "idn1.x.y").unwrap().is_none());
    // An operator with a control token is an operator in Voice (not more); with read,
    // a viewer.
    users
        .set("dan", Some("a long password"), Some(Role::Operator))
        .unwrap();
    let dan = a
        .issue_token(
            "dan",
            "dan",
            crate::tokens::VOICE_APP,
            "*",
            Scope::Control,
            600,
        )
        .unwrap()
        .0;
    let dan = super::token_user(&a, &users, &dan).unwrap().unwrap();
    assert_eq!((dan.roles[0].as_str(), dan.admin), ("operator", false));
    let dan_read = super::token_user(&a, &users, &tok("dan", crate::tokens::VOICE_APP))
        .unwrap()
        .unwrap();
    assert_eq!(dan_read.roles, vec!["viewer".to_owned()]);
    // A name of Voice's own principals (a handset's, a guest's, a program's) or the
    // API key's: no sign-in, whoever signed it.
    for name in [
        "handset:7",
        "driver:D1",
        "Ann (guest)",
        "Stage (feed)",
        "key:link",
    ] {
        assert!(
            super::token_user(&a, &users, &tok(name, crate::tokens::VOICE_APP))
                .unwrap()
                .is_none(),
            "{name}"
        );
    }
}

#[test]
fn phones_are_told_the_host_they_came_by() {
    let host = |h: &str| super::request_host(Some(h));
    assert_eq!(host("Site.Example:29202").as_deref(), Some("site.example"));
    assert_eq!(host("10.0.0.5:29202").as_deref(), Some("10.0.0.5"));
    assert_eq!(host("[2001:DB8::5]:29202").as_deref(), Some("2001:db8::5"));
    assert_eq!(host("2001:db8::5").as_deref(), Some("2001:db8::5"));
    // Link-local IPv6 can't be dialled without its zone: the machine's name instead.
    assert_eq!(host("[fe80::1]:29202"), None);
    assert_eq!(host("[FEBF::1]"), None);
    // Neither a name nor an address.
    assert_eq!(host("foo:bar"), None);
    assert_eq!(host("a:b:c"), None);
    assert_eq!(host("[foo:bar]:29202"), None);
    assert_eq!(host("evil/x"), None);
    assert_eq!(host(""), None);
    assert_eq!(super::request_host(None), None);
    assert_eq!(
        super::with_port("2001:db8::5", 29203),
        "[2001:db8::5]:29203"
    );
    assert_eq!(super::with_port("10.0.0.5", 29203), "10.0.0.5:29203");
    // The origin a request came by on the link component's HTTP port.
    assert_eq!(
        super::reached_origin(Some("Hub.Example.com"), true).as_deref(),
        Some("https://hub.example.com")
    );
    assert_eq!(
        super::reached_origin(Some("10.0.0.5:29200"), false).as_deref(),
        Some("http://10.0.0.5:29200")
    );
    assert_eq!(
        super::reached_origin(Some("[2001:db8::5]"), true).as_deref(),
        Some("https://[2001:db8::5]")
    );
    assert_eq!(super::reached_origin(Some("foo:bar"), true), None);
    assert_eq!(super::reached_origin(None, true), None);
    assert_eq!(
        super::info(None, Some("x"), Some("https://x")),
        serde_json::json!({"enabled": false})
    );
}

/// The answer with Voice running: the addresses that work (the origin the request came
/// by, Voice's HTTPS port at the host it came by, the configured ones; HTTPS off, the
/// others still), the latency, the talkback channels in order; off once Voice stops.
#[test]
fn phones_are_told_where_a_running_voice_is() {
    use serde_json::json;
    use std::sync::Arc;
    let dir = idn_common::testing::TempDir::new("idn-sm-voice-info");
    let rt = runtime();
    let _g = rt.enter();
    let a = idn_authority::Authority::open(idn_authority::AuthorityConfig {
        state_dir: dir.join("authority"),
        passphrase: Some("voice passphrase".into()),
    })
    .unwrap();
    let parts = super::Parts {
        node: None,
        public_urls: None,
        dir: dir.join("sm"),
        users: Arc::new(crate::users::Users::new(&dir, None)),
        authority: a,
        logins: Default::default(),
        broker: None,
        notices: None,
        data: None,
        backend: None,
        caller: None,
        sessions: None,
        audit: Arc::new(|_: &str, _: &str, _: serde_json::Value| {}),
        trust: Default::default(),
        api_port: None,
        https: None,
        door: None,
        door_site: None,
        door_addrs: None,
        log_name: None,
        recordings: Default::default(),
        transcripts: Default::default(),
        options: BOTH,
        journal: None,
    };
    let mut cfg = idn_voice::VoiceConfig::new(dir.join("voice"));
    std::fs::create_dir_all(&cfg.dir).unwrap();
    cfg.urls = vec!["https://hub.example.com/voice".into()];
    let v =
        idn_voice::Voice::start(cfg, Arc::new(super::SiteHost(parts, Default::default()))).unwrap();
    let channel = |name: &str, talkback: bool| {
        let c: idn_voice::model::Channel = serde_json::from_value(json!({"id": 0,
                "name": name, "kind": "walkie", "access": "open", "talkback": talkback}))
        .unwrap();
        v.hub.put_channel(c).unwrap();
    };
    channel("Stage", true);
    channel("Crew", false);
    channel("Booth", true);
    let mut set = v.hub.settings();
    set.latency = idn_voice::model::Latency::Low;
    v.hub.put_settings(set).unwrap();
    let found = |https: bool| super::Found {
        hub: Arc::downgrade(&v.hub),
        ports: super::Ports::serving(https.then(|| (29203, Some("AA:BB".to_owned())))),
        urls: v.cfg.urls.clone(),
        elsewhere: None,
    };
    // Its health while it runs: nothing wrong.
    let health = serde_json::to_value(found(true).health().unwrap()).unwrap();
    assert_eq!(health["problems"], json!([]));
    assert_eq!(health["settings_unread"], false);
    // On the LAN API: Voice's HTTPS port at the host it came by, then the configured.
    let lan = super::info(Some(&found(true)), Some("10.0.0.5:29202"), None);
    assert_eq!(lan["enabled"], true);
    assert_eq!(lan["https"], "https://10.0.0.5:29203");
    assert_eq!(lan["cert_sha256"], "AA:BB");
    assert_eq!(
        lan["urls"],
        json!([
            "https://10.0.0.5:29203/voice",
            "https://hub.example.com/voice"
        ])
    );
    assert_eq!(lan["latency"], "low");
    assert_eq!(lan["talkback"], json!(["Stage", "Booth"]));
    assert!(lan.get("link").is_none(), "no link served: {lan}");
    // Through the tunnel to the link component's HTTP port: that origin first, no
    // repeat of the configured one.
    let tunnel = super::info(
        Some(&found(true)),
        Some("hub.example.com"),
        Some("https://hub.example.com"),
    );
    assert_eq!(
        tunnel["urls"],
        json!([
            "https://hub.example.com/voice",
            "https://hub.example.com:29203/voice"
        ])
    );
    // `IDN_VOICE_HTTPS=off`: on, with the addresses that work.
    let off = super::info(
        Some(&found(false)),
        Some("hub.example.com"),
        Some("https://hub.example.com"),
    );
    assert_eq!(off["enabled"], true);
    assert!(off.get("https").is_none(), "{off}");
    assert_eq!(off["urls"], json!(["https://hub.example.com/voice"]));
    // The link component's plain HTTP port reached on the network: not told (a phone
    // would send its token there in the clear first), Voice's HTTPS port instead.
    let plain = super::info(
        Some(&found(true)),
        Some("10.0.0.5:29202"),
        Some("http://10.0.0.5:29202"),
    );
    assert_eq!(
        plain["urls"],
        json!([
            "https://10.0.0.5:29203/voice",
            "https://hub.example.com/voice"
        ])
    );
    // ... but on loopback it never leaves the machine: told first.
    let local = super::info(
        Some(&found(false)),
        Some("127.0.0.1:29202"),
        Some("http://127.0.0.1:29202"),
    );
    assert_eq!(
        local["urls"],
        json!([
            "http://127.0.0.1:29202/voice",
            "https://hub.example.com/voice"
        ])
    );
    // An unusable Host: the machine's name, never the header's text.
    let odd = super::info(Some(&found(true)), Some("foo:bar"), None);
    let name = idn_open_protocol::discovery::hostname().to_lowercase();
    assert_eq!(odd["https"], format!("https://{name}:29203"));
    // Voice stopped: off (once its tick thread, which holds it a moment each quarter
    // second, has let go).
    let kept = found(true);
    drop(v);
    let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while super::info(Some(&kept), Some("x"), None)["enabled"] == true {
        assert!(std::time::Instant::now() < end, "Voice let go");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// With a storage location set, the recordings waiting to be sent there are told from the
/// ones from before it was set, which stay in the folder.
#[test]
fn recordings_waiting_for_their_location_are_told_from_older_ones() {
    use serde_json::json;
    use std::sync::Arc;
    let dir = idn_common::testing::TempDir::new("idn-sm-voice-waiting");
    let rt = runtime();
    let _g = rt.enter();
    let a = idn_authority::Authority::open(idn_authority::AuthorityConfig {
        state_dir: dir.join("authority"),
        passphrase: Some("voice passphrase".into()),
    })
    .unwrap();
    let parts = super::Parts {
        node: None,
        public_urls: None,
        dir: dir.join("sm"),
        users: Arc::new(crate::users::Users::new(&dir, None)),
        authority: a,
        logins: Default::default(),
        broker: None,
        notices: None,
        data: None,
        backend: None,
        caller: None,
        sessions: None,
        audit: Arc::new(|_: &str, _: &str, _: serde_json::Value| {}),
        trust: Default::default(),
        api_port: None,
        https: None,
        door: None,
        door_site: None,
        door_addrs: None,
        log_name: None,
        recordings: Default::default(),
        transcripts: Default::default(),
        options: BOTH,
        journal: None,
    };
    let mut cfg = idn_voice::VoiceConfig::new(dir.join("voice"));
    std::fs::create_dir_all(cfg.dir.join("rec")).unwrap();
    // (No such location yet: what is recorded waits for it.)
    let set =
        crate::link::server::RecordingsStore::Location(crate::link::server::RecordingsLocation {
            location: "loc-clips".into(),
            ..Default::default()
        });
    cfg.recordings = super::recordings(&set, "0123456789abcdef", &dir);
    let v =
        idn_voice::Voice::start(cfg, Arc::new(super::SiteHost(parts, Default::default()))).unwrap();
    let found = super::Found {
        hub: Arc::downgrade(&v.hub),
        ports: Default::default(),
        urls: Vec::new(),
        elsewhere: None,
    };
    let talk = |id: u64| -> idn_voice::store::Transmission {
        std::fs::write(idn_voice::record::path(&v.hub.dir, id), b"sound").unwrap();
        serde_json::from_value(json!({"id": id, "from": "ann", "start_ms": 1, "end_ms": 2,
            "frames": 1}))
        .unwrap()
    };
    assert!(!found.keeps_recordings(), "nothing there");
    // One being recorded, with no entry yet; one that waits.
    drop(talk(1));
    let waits = talk(2);
    v.hub
        .store
        .put_transmission_when_recorded(move || Some(waits));
    assert_eq!(found.waiting_to_be_sent(), [2]);
    assert!(!found.keeps_recordings());
    // One from before the location was set: it stays.
    v.hub.store.put_transmission(&talk(3)).unwrap();
    assert!(found.keeps_recordings());
    assert_eq!(found.waiting_to_be_sent(), [2]);
}

/// The "where is Voice" routes take a token for Voice: a site user's valid one; not one
/// for another audience, a named machine, a withdrawn one; and a token for Voice can't
/// be asked for a named machine.
#[test]
fn a_voice_token_reads_where_voice_is() {
    use crate::users::{Role, Users};
    use idn_open_protocol::trust::token::Scope;
    let dir = idn_common::testing::TempDir::new("idn-sm-voice-token-ok");
    let a = idn_authority::Authority::open(idn_authority::AuthorityConfig {
        state_dir: dir.join("authority"),
        passphrase: Some("voice passphrase".into()),
    })
    .unwrap();
    let users = Users::new(&dir, None);
    users
        .set("ann", Some("a long password"), Some(Role::Operator))
        .unwrap();
    let tok = |sub: &str, engine: &str, machine: &str| {
        a.issue_token(sub, sub, engine, machine, Scope::Read, 600)
            .unwrap()
            .0
    };
    let voice = tok("ann", crate::tokens::VOICE_APP, "*");
    assert!(super::voice_token_ok(&a, &users, &voice));
    assert!(!super::voice_token_ok(
        &a,
        &users,
        &tok("ann", crate::SITE_API, "*")
    ));
    assert!(!super::voice_token_ok(&a, &users, &tok("ann", "desk", "*")));
    assert!(!super::voice_token_ok(
        &a,
        &users,
        &tok("ann", crate::tokens::VOICE_APP, "ab12")
    ));
    assert!(!super::voice_token_ok(&a, &users, "not a token"));
    let named = serde_json::json!({"aud": {"engine": crate::tokens::VOICE_APP,
            "machine": "ab12"}, "scope": "read"});
    assert!(crate::tokens::Ask::parse(&named).is_err());
    // Withdrawn (her "not before" set): no longer.
    crate::tokens::withdraw_on(&a, &dir, "ann").unwrap();
    assert!(!super::voice_token_ok(&a, &users, &voice));
}

/// Origins a credential may go to: HTTPS anywhere, plain HTTP on loopback only.
#[test]
fn credentials_go_to_https_or_loopback_origins() {
    for ok in [
        "https://hub.example.com",
        "https://10.0.0.5:29202",
        "http://127.0.0.1:29202",
        "http://localhost:29202",
        "http://[::1]:29202",
        "http://[::1]",
    ] {
        assert!(super::safe_origin(ok), "{ok}");
    }
    for bad in [
        "http://10.0.0.5:29202",
        "http://hub.example.com",
        "http://[2001:db8::5]:29202",
        "http://localhost.evil.example",
        "ftp://127.0.0.1",
    ] {
        assert!(!super::safe_origin(bad), "{bad}");
    }
}

#[test]
fn handsets_are_told_the_public_addresses() {
    assert_eq!(
        super::voice_urls(
            "wss://hub.example.com/idn/link, idn://hub.example.com:29206,ws://10.0.0.5:8080/idn/link"
        ),
        vec![
            "https://hub.example.com/voice",
            "http://10.0.0.5:8080/voice"
        ]
    );
    assert!(super::voice_urls("").is_empty());
}

/// With the site's door and no HTTPS port of its own (an endpoint's Voice), the link is
/// served there all the same: with the certificate in Voice's folder (the HTTPS port's,
/// were it served), told as `link` with no `https`, each host the door's outside addresses
/// name told as forwarded there, the rest of them after. Stopped, Voice leaves the door
/// and holds it no longer.
#[test]
fn the_link_is_served_on_the_door_without_https() {
    use serde_json::json;
    use std::sync::Arc;
    let dir = idn_common::testing::TempDir::new("idn-sm-voice-link-alone");
    let rt = runtime();
    let _g = rt.enter();
    let a = idn_authority::Authority::open(idn_authority::AuthorityConfig {
        state_dir: dir.join("authority"),
        passphrase: Some("voice passphrase".into()),
    })
    .unwrap();
    let door = Arc::new(
        idn_nat::door::Door::bind("127.0.0.1:0".parse().unwrap(), Default::default()).unwrap(),
    );
    let port = door.local_addr().unwrap().port();
    let site = idn_link::tls::site_name_of(&a.ca_der()).unwrap();
    let parts = super::Parts {
        node: None,
        public_urls: Some(Arc::new(|| {
            vec!["wss://hub.example.com/idn/link".to_owned()]
        })),
        door_addrs: Some(Arc::new(|| {
            vec![
                "hub.example.com:40000".to_owned(),
                "203.0.113.5:41000".to_owned(),
            ]
        })),
        dir: dir.join("sm"),
        users: Arc::new(crate::users::Users::new(&dir, None)),
        authority: a,
        logins: Default::default(),
        broker: None,
        notices: None,
        data: None,
        backend: None,
        caller: None,
        sessions: None,
        audit: Arc::new(|_: &str, _: &str, _: serde_json::Value| {}),
        trust: Default::default(),
        api_port: None,
        https: Some(None),
        door: Some(door.clone()),
        door_site: None,
        log_name: Some("acme".into()),
        recordings: Default::default(),
        transcripts: Default::default(),
        options: BOTH,
        journal: None,
    };
    let running = super::start_inner(parts).unwrap();
    assert_eq!(running.port(), None, "no HTTPS port");
    assert!(door.services().contains(&"voice"), "{:?}", door.services());
    // The pin: the certificate in Voice's folder.
    let crt = std::fs::read(dir.join("sm").join("voice").join("panel-p256.crt")).unwrap();
    let pin = idn_common::hex::hex_upper_colons(&idn_open_protocol::hash::sha256(&crt));
    let found = running.found().unwrap();
    let info = super::info(Some(&found), Some("10.0.0.5:29200"), None);
    assert_eq!(info["enabled"], true);
    assert!(info.get("https").is_none(), "{info}");
    assert!(info.get("cert_sha256").is_none(), "{info}");
    assert_eq!(info["link"]["port"], port);
    assert_eq!(info["link"]["cert_sha256"], pin.as_str());
    // The site's name told on a door of its own too (any name is taken there).
    assert_eq!(info["link"]["server_name"], site.as_str());
    // (Exact where no configured addresses of the process's own come in between.)
    let plain = idn_common::switches::value("IDN_VOICE_URLS").is_none();
    let addrs = |info: &serde_json::Value| info["link"]["addrs"].clone();
    if plain {
        assert_eq!(
            addrs(&info),
            json!([
                format!("10.0.0.5:{port}"),
                "hub.example.com:40000",
                "203.0.113.5:41000"
            ])
        );
        // Reached by a host the door's outside addresses name: as forwarded there.
        let by_name = super::info(Some(&found), Some("hub.example.com"), None);
        assert_eq!(
            addrs(&by_name),
            json!(["hub.example.com:40000", "203.0.113.5:41000"])
        );
        // In process (no host named): the machine's name last.
        let name = idn_open_protocol::discovery::hostname().to_lowercase();
        let inside = super::info(Some(&found), None, None);
        assert_eq!(addrs(&inside)[0], "hub.example.com:40000");
        assert_eq!(
            addrs(&inside).as_array().and_then(|a| a.last()).cloned(),
            Some(json!(super::with_port(&name, port)))
        );
    } else {
        assert!(
            addrs(&info)
                .as_array()
                .unwrap()
                .contains(&json!("203.0.113.5:41000"))
        );
    }
    // A handset dials it, pinning that certificate, and is answered.
    rt.block_on(async {
        let mut roots = rustls::RootCertStore::empty();
        roots
            .add(rustls::pki_types::CertificateDer::from(crt.clone()))
            .unwrap();
        let mut tls = rustls::ClientConfig::builder_with_provider(
            idn_open_protocol::secure::crypto_provider(),
        )
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
        tls.alpn_protocols = vec![idn_voice::link::ALPN.as_bytes().to_vec()];
        let cfg = quinn::ClientConfig::new(Arc::new(
            quinn::crypto::rustls::QuicClientConfig::try_from(tls).unwrap(),
        ));
        let ep = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        let conn = ep
            .connect_with(cfg, ([127, 0, 0, 1], port).into(), "localhost")
            .unwrap()
            .await
            .unwrap();
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        let auth = json!({"t": "auth", "credential": "idnv1.not-enrolled"}).to_string();
        let mut f = (auth.len() as u32 + 1).to_le_bytes().to_vec();
        f.push(0);
        f.extend_from_slice(auth.as_bytes());
        send.write_all(&f).await.unwrap();
        let mut len = [0u8; 4];
        recv.read_exact(&mut len).await.unwrap();
        let mut b = vec![0u8; u32::from_le_bytes(len) as usize];
        recv.read_exact(&mut b).await.unwrap();
        assert_eq!(b[0], 0, "a JSON frame");
        let m: serde_json::Value = serde_json::from_slice(&b[1..]).unwrap();
        assert_eq!(
            (&m["t"], &m["what"]),
            (&json!("error"), &json!("auth")),
            "{m}"
        );
        conn.close(0u32.into(), b"done");
    });
    // Stopped: the door no longer held by Voice, its service gone.
    drop(found);
    drop(running);
    assert_eq!(
        Arc::strong_count(&door),
        1,
        "the door held by the test alone"
    );
    let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while door.services().contains(&"voice") {
        assert!(std::time::Instant::now() < end, "Voice left the door");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// Takes the one certificate whose SHA-256 is `.0`, whatever its name (a handset's pin).
#[derive(Debug)]
struct Pinned([u8; 32], Arc<rustls::crypto::CryptoProvider>);

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use std::sync::Arc;

impl rustls::client::danger::ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if idn_open_protocol::hash::sha256(end_entity.as_ref()) == self.0 {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General("not the pinned certificate".into()))
        }
    }
    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("TLS 1.3 only".into()))
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.1.signature_verification_algorithms,
        )
    }
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.1.signature_verification_algorithms.supported_schemes()
    }
}

/// A handset's QUIC to Voice at `port` on loopback, sending `name` as the server name
/// and pinning `pin`: Voice's answer to an `auth` that signs nobody in, or why the
/// connection didn't come up.
async fn dial(port: u16, name: &str, pin: [u8; 32]) -> Result<serde_json::Value, String> {
    let provider = idn_open_protocol::secure::crypto_provider();
    let mut tls = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Pinned(pin, provider)))
        .with_no_client_auth();
    tls.alpn_protocols = vec![idn_voice::link::ALPN.as_bytes().to_vec()];
    let cfg = quinn::ClientConfig::new(Arc::new(
        quinn::crypto::rustls::QuicClientConfig::try_from(tls).unwrap(),
    ));
    let ep = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    let conn = ep
        .connect_with(cfg, ([127, 0, 0, 1], port).into(), name)
        .map_err(|e| e.to_string())?
        .await
        .map_err(|e| e.to_string())?;
    let (mut send, mut recv) = conn.open_bi().await.map_err(|e| e.to_string())?;
    let auth = serde_json::json!({"t": "auth", "credential": "idnv1.not-enrolled"}).to_string();
    let mut f = (auth.len() as u32 + 1).to_le_bytes().to_vec();
    f.push(0);
    f.extend_from_slice(auth.as_bytes());
    send.write_all(&f).await.map_err(|e| e.to_string())?;
    let mut len = [0u8; 4];
    recv.read_exact(&mut len).await.map_err(|e| e.to_string())?;
    let mut b = vec![0u8; u32::from_le_bytes(len) as usize];
    recv.read_exact(&mut b).await.map_err(|e| e.to_string())?;
    conn.close(0u32.into(), b"done");
    serde_json::from_slice(&b[1..]).map_err(|e| e.to_string())
}

/// Two sites' Voices on one door several sites share: each added for its site's name
/// (told to handsets as `link.server_name`), a handset sending a site's name reaches that
/// site's Voice (its certificate, its answer), a name of no site on the door or none at
/// all reaches neither; one Voice stopped leaves the door, the other stays.
#[test]
fn two_sites_voices_share_a_door_each_by_its_name() {
    use serde_json::json;
    let dir = idn_common::testing::TempDir::new("idn-sm-voice-shared-door");
    let rt = runtime();
    let _g = rt.enter();
    let door = Arc::new(
        idn_nat::door::Door::bind("127.0.0.1:0".parse().unwrap(), Default::default()).unwrap(),
    );
    let port = door.local_addr().unwrap().port();
    let site = |n: &str| {
        let a = idn_authority::Authority::open(idn_authority::AuthorityConfig {
            state_dir: dir.join(n).join("authority"),
            passphrase: Some("voice passphrase".into()),
        })
        .unwrap();
        let name = idn_link::tls::site_name_of(&a.ca_der()).unwrap();
        let parts = super::Parts {
            node: None,
            public_urls: None,
            door_addrs: None,
            dir: dir.join(n).join("sm"),
            users: Arc::new(crate::users::Users::new(&dir.join(n), None)),
            authority: a,
            logins: Default::default(),
            broker: None,
            notices: None,
            data: None,
            backend: None,
            caller: None,
            sessions: None,
            audit: Arc::new(|_: &str, _: &str, _: serde_json::Value| {}),
            trust: Default::default(),
            api_port: None,
            https: Some(None),
            door: Some(door.clone()),
            door_site: Some(name.clone()),
            log_name: Some(n.into()),
            recordings: Default::default(),
            transcripts: Default::default(),
            options: BOTH,
            journal: None,
        };
        let running = super::start_inner(parts).unwrap();
        let crt =
            std::fs::read(dir.join(n).join("sm").join("voice").join("panel-p256.crt")).unwrap();
        (running, name, idn_open_protocol::hash::sha256(&crt))
    };
    let (one, name_one, pin_one) = site("one");
    let (two, name_two, pin_two) = site("two");
    assert_ne!(name_one, name_two);
    assert_ne!(pin_one, pin_two);
    assert_eq!(door.services_of(&name_one), ["voice"]);
    assert_eq!(door.services_of(&name_two), ["voice"]);
    // Each told with its own name.
    for (r, name) in [(&one, &name_one), (&two, &name_two)] {
        let info = super::info(r.found().as_ref(), Some("10.0.0.5:29200"), None);
        assert_eq!(info["link"]["port"], port);
        assert_eq!(info["link"]["server_name"], name.as_str(), "{info}");
    }
    rt.block_on(async {
        // Each name reaches its own site's Voice: its certificate, and Voice answering.
        for (name, pin) in [(&name_one, pin_one), (&name_two, pin_two)] {
            let m = dial(port, name, pin).await.unwrap();
            assert_eq!(
                (&m["t"], &m["what"]),
                (&json!("error"), &json!("auth")),
                "{m}"
            );
        }
        // A site's name never reaches the other's Voice.
        assert!(dial(port, &name_one, pin_two).await.is_err());
        // A name of no site on the door, or an address (no name sent): turned away.
        let unknown = "ffffffffffffffffffffffffffffffff.site.idn";
        assert!(dial(port, unknown, pin_one).await.is_err());
        assert!(dial(port, "127.0.0.1", pin_one).await.is_err());
    });
    assert!(door.turned_away(&name_one).unknown_site >= 2);
    // One stopped: its Voice leaves the door, the other's stays and answers.
    drop(one);
    let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !door.services_of(&name_one).is_empty() {
        assert!(
            std::time::Instant::now() < end,
            "site one's Voice left the door"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(door.services_of(&name_two), ["voice"]);
    rt.block_on(async {
        assert!(dial(port, &name_one, pin_one).await.is_err());
        assert!(dial(port, &name_two, pin_two).await.is_ok());
    });
    drop(two);
}

/// The folder `at` as a storage location of the state folder `dir`.
fn folder_location(dir: &std::path::Path, at: &std::path::Path, mount: Option<&std::path::Path>) {
    let l = idn_storage::Location {
        id: "loc-clips".into(),
        name: "Clips".into(),
        remote: idn_rclone::Remote::Folder {
            path: at.display().to_string(),
            mount: mount.map(|m| m.display().to_string()),
            create: false,
        },
        scope: idn_storage::Scope::Machine(idn_storage::SITE_MANAGER.into()),
        limit: String::new(),
    };
    let storage = idn_storage::Storage::at(dir);
    storage.locations().put(l).unwrap();
}

/// Voice's recordings in the folder `voice` of the location `loc-clips` of the state folder
/// `dir`, as [`super::recordings`] makes them.
fn clips(dir: &std::path::Path) -> std::sync::Arc<dyn idn_voice::ClipStore> {
    let set =
        crate::link::server::RecordingsStore::Location(crate::link::server::RecordingsLocation {
            location: "loc-clips".into(),
            ..Default::default()
        });
    match super::recordings(&set, "0123456789abcdef", dir) {
        idn_voice::Recordings::Bucket(c) => c.store,
        other => panic!("{other:?}"),
    }
}

/// Recordings lie in a location as plain files under their names, are read back and are
/// removed (the emptied folders with them); the location says that Voice uses it and how it
/// does.
#[test]
fn a_location_keeps_recordings_as_plain_files() {
    let base = idn_common::testing::TempDir::new("sm-voice-location");
    let (state, dest) = (base.join("state"), base.join("dest"));
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&dest).unwrap();
    let storage = idn_storage::Storage::at(&state);
    let store = clips(&state);
    let rt = runtime();
    let key = "site/2026-01-02/direct/101500-person-a-1.opus";
    let put =
        |what: &[u8]| rt.block_on(store.put(key, what.to_vec(), idn_voice::clips::CONTENT_TYPE));
    // Not set up yet: they wait, and nobody is told of an outage.
    put(b"OggS").unwrap_err();
    folder_location(&state, &dest, None);
    put(b"OggS").unwrap();
    assert_eq!(
        std::fs::read(dest.join("voice").join(key)).unwrap(),
        b"OggS"
    );
    assert_eq!(rt.block_on(store.get(key)).unwrap().unwrap(), b"OggS");
    // (What the check after a sending reads back.)
    let piece = |key: &str| rt.block_on(store.piece(key, 2, 10)).unwrap();
    assert_eq!(piece(key).unwrap(), b"gS");
    assert_eq!(piece("site/none.opus").unwrap(), b"");
    let h = storage.health("loc-clips");
    assert_eq!(h.state, idn_storage::State::Ok);
    assert_eq!(h.used_by, ["voice recordings"]);
    let e = storage.remove("loc-clips", &[]).unwrap_err().to_string();
    assert!(e.contains("voice recordings"), "{e}");
    rt.block_on(store.delete(key)).unwrap();
    assert_eq!(rt.block_on(store.get(key)).unwrap(), None);
    rt.block_on(store.delete(key)).unwrap();
    assert!(!dest.join("voice/site").exists());
    // (Nothing left of what was on its way.)
    let work = state.join(crate::link::server::VOICE_REC_WORK);
    assert_eq!(std::fs::read_dir(work).unwrap().count(), 0);
}

/// A location changed is followed with no restart; one whose share isn't mounted is not
/// written to, and its outage is its health's.
#[test]
fn a_changed_location_is_followed_without_a_restart() {
    let base = idn_common::testing::TempDir::new("sm-voice-location-changed");
    let state = base.join("state");
    let (one, two, share) = (base.join("one"), base.join("two"), base.join("share"));
    for d in [&state, &one, &two, &share.join("idn")] {
        std::fs::create_dir_all(d).unwrap();
    }
    let storage = idn_storage::Storage::at(&state);
    folder_location(&state, &one, None);
    let store = clips(&state);
    let rt = runtime();
    let put =
        |key: &str| rt.block_on(store.put(key, b"OggS".to_vec(), idn_voice::clips::CONTENT_TYPE));
    put("site/a.opus").unwrap();
    assert!(one.join("voice/site/a.opus").exists());

    folder_location(&state, &two, None);
    put("site/b.opus").unwrap();
    assert!(two.join("voice/site/b.opus").exists());
    assert!(!one.join("voice/site/b.opus").exists());

    folder_location(&state, &share.join("idn"), Some(&share));
    let e = put("site/c.opus").unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::NotConnected, "{e}");
    assert!(!share.join("idn/voice").exists());
    let h = storage.health("loc-clips");
    assert_eq!(h.state, idn_storage::State::NotMounted);

    folder_location(&state, &two, None);
    put("site/c.opus").unwrap();
    assert!(two.join("voice/site/c.opus").exists());
    let h = storage.health("loc-clips");
    assert_eq!(h.state, idn_storage::State::Ok);
}

/// The place an earlier recording was put in is opened by its own location and folder,
/// whatever the store is now; one taken off the list says so, and is out of reach.
#[test]
fn a_place_of_before_is_opened_by_its_own_name() {
    let base = idn_common::testing::TempDir::new("sm-voice-location-before");
    let (state, dest) = (base.join("state"), base.join("dest"));
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(dest.join("before/site")).unwrap();
    std::fs::write(dest.join("before/site/a.opus"), b"OggS").unwrap();
    folder_location(&state, &dest, None);
    let places = super::recording_places(&state);
    let place = idn_voice::ClipPlace {
        location: "loc-clips".into(),
        folder: "before".into(),
    };
    let store = places.open(&place);
    let rt = runtime();
    let key = "site/a.opus";
    assert_eq!(rt.block_on(store.get(key)).unwrap().unwrap(), b"OggS");
    assert!(rt.block_on(store.has(key)).unwrap());
    assert!(!rt.block_on(store.has("site/b.opus")).unwrap());
    let storage = idn_storage::Storage::at(&state);
    storage.remove("loc-clips", &[]).unwrap();
    let e = rt.block_on(store.delete(key)).unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::NotConnected, "{e}");
    assert_eq!(
        idn_common::code::code_of(&e),
        idn_common::code::Code::NotFound
    );
    assert!(dest.join("before/site/a.opus").exists());
}

/// The database needs no location, and no use of one is kept.
#[test]
fn the_database_uses_no_location() {
    let base = idn_common::testing::TempDir::new("sm-voice-database");
    let storage = idn_storage::Storage::at(base.path());
    drop(clips(base.path()));
    assert_eq!(storage.used_by("loc-clips"), ["voice recordings"]);
    let r = super::recordings(&Default::default(), "", base.path());
    assert!(matches!(r, idn_voice::Recordings::Database));
    assert!(storage.used_by("loc-clips").is_empty());
}

/// Which of the recordings' files the store's copy has goes by their entries: the sound of
/// one that is here in both settings, a talk being recorded only while recordings are kept
/// here, a file set aside as long as it is there.
#[test]
fn the_stores_copy_of_recordings_follows_their_entries() {
    let d = idn_common::testing::TempDir::new("sm-voice-copied");
    let s = idn_voice::store::Store::open(d.path(), None).unwrap();
    // The entries not read yet: everything is kept.
    let unread = super::copied(s.sounds_here(), true);
    assert!(unread("7.vfr", true) && unread("7.vfr", false));
    drop(s);
    let base = idn_common::testing::TempDir::new("sm-voice-copied-hub");
    let s = idn_voice::store::Store::open(base.path(), None).unwrap();
    let hub = idn_voice::hub::Hub::new(s, base.path().to_owned(), quiet_host(), None).unwrap();
    hub.store.put_transmission(&talk(1)).unwrap();
    hub.store.flush().unwrap();
    for sends in [false, true] {
        let keep = super::copied(hub.store.sounds_here(), sends);
        for there in [false, true] {
            assert!(keep("1.vfr", there));
            assert_eq!(keep("2.vfr", there), there && !sends);
            assert_eq!(keep("2.talk", there), there && !sends);
            assert_eq!(keep("unlisted/2026-01-02/3.vfr", there), there);
        }
    }
}

/// A user removed while Voice didn't run is forgotten at its next start: what was said by
/// them is a former user's then, and the name is owed no longer. One Voice forgot itself
/// is not owed either. (A new user of the name read the removed one's direct messages.)
#[test]
fn a_user_removed_while_voice_was_stopped_is_forgotten_at_its_start() {
    let d = idn_common::testing::TempDir::new("sm-voice-forget-owed");
    let owed = d.path().join(super::FORGET_OWED);
    super::owe_forget(d.path(), "ann").unwrap();
    super::owe_forget(d.path(), "ann").unwrap();
    super::owe_forget(d.path(), "cy").unwrap();
    assert_eq!(std::fs::read_to_string(&owed).unwrap(), "ann\ncy\n");
    super::forget_done(d.path(), "cy").unwrap();
    assert_eq!(super::forgets_owed(d.path()).unwrap(), ["ann"]);
    let base = idn_common::testing::TempDir::new("sm-voice-forget-owed-hub");
    let s = idn_voice::store::Store::open(base.path(), None).unwrap();
    let hub = idn_voice::hub::Hub::new(s, base.path().to_owned(), quiet_host(), None).unwrap();
    let direct = idn_voice::store::Transmission {
        channel: None,
        to: vec!["bob".into()],
        ..talk(1)
    };
    hub.store.put_transmission(&direct).unwrap();
    hub.store.flush().unwrap();
    super::pay_forgets(d.path(), &hub).unwrap();
    let t = hub.store.transmission(1).unwrap().unwrap();
    assert!(
        t.from_key().starts_with(idn_voice::store::FORMER_PREFIX),
        "{}",
        t.from_key()
    );
    assert!(!owed.exists(), "nothing owed is no file");
    super::forget_done(d.path(), "ann").unwrap();
    super::pay_forgets(d.path(), &hub).unwrap();
}

/// A recording's entry, its sound on this machine.
fn talk(id: u64) -> idn_voice::store::Transmission {
    idn_voice::store::Transmission {
        id,
        channel: Some(1),
        from: "ann".into(),
        start_ms: 1_797_775_389_000,
        end_ms: 1_797_775_390_000,
        frames: 1,
        // (Whatever the retention is.)
        protected: true,
        ..Default::default()
    }
}

/// A host for a Voice of a test's own: no users.
fn quiet_host() -> std::sync::Arc<dyn idn_voice::Host> {
    struct Quiet;
    impl idn_voice::Host for Quiet {
        fn session_user(&self, _: &axum::http::HeaderMap) -> Option<idn_voice::User> {
            None
        }
        fn login(
            &self,
            _: &str,
            _: &str,
            _: std::net::IpAddr,
        ) -> Result<idn_voice::User, idn_voice::LoginRefused> {
            Err(idn_voice::LoginRefused::Wrong)
        }
        fn users(&self) -> Vec<idn_voice::User> {
            Vec::new()
        }
        fn audit(&self, _: &str, _: &str, _: serde_json::Value) {}
    }
    std::sync::Arc::new(Quiet)
}

/// Recordings made with `database` outlive a change to a location and back, each start on
/// an empty state folder; removed (most of the files at once), they are gone from the
/// folder and from the database; with none left a talk's file isn't copied while
/// recordings go to a location.
#[cfg(feature = "postgres")]
#[test]
fn recordings_kept_here_outlive_a_change_of_the_setting() {
    use crate::link::server::{RecordingsLocation, RecordingsStore, VoiceRecordings};
    use std::sync::Arc;
    use std::time::Duration;
    let Some(url) = idn_common::testing::need_value("postgres", "IDN_TEST_POSTGRES") else {
        return;
    };
    let schema = format!("idn_sm_test_{}", idn_open_protocol::random::token_hex(6));
    let cfg = idn_store::PgConfig::new(&url, &schema)
        .unwrap()
        .migrate(true);
    let backend = idn_store::Backend::Postgres(cfg);
    let base = idn_common::testing::TempDir::new("sm-voice-kept-here");
    std::fs::create_dir_all(base.join("dest")).unwrap();
    let authority = idn_authority::Authority::open(idn_authority::AuthorityConfig {
        state_dir: base.join("authority"),
        passphrase: Some("voice passphrase".into()),
    })
    .unwrap();
    // One run in the empty folder `name`: started as the Site Manager does, `f` with
    // Voice's hub and folder, a sync, and everything closed.
    let run =
        |name: &str, set: RecordingsStore, f: &dyn Fn(&idn_voice::hub::Hub, &std::path::Path)| {
            let dir = base.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            let store = idn_store::Store::open(&backend).unwrap();
            let recordings = VoiceRecordings {
                store: set.clone(),
                ..Default::default()
            };
            store.files_skip(recordings.folders_left_out(&dir));
            store.files_start(&dir).unwrap();
            std::fs::write(dir.join("settings.json"), b"{}").unwrap();
            folder_location(&dir, &base.join("dest"), None);
            let kept = crate::files::keep_store(&dir, &store, None);
            let running = super::start_inner(super::Parts {
                node: None,
                public_urls: None,
                door_addrs: None,
                dir: dir.clone(),
                users: Arc::new(crate::users::Users::new(&base, None)),
                authority: authority.clone(),
                logins: Default::default(),
                broker: None,
                notices: None,
                data: None,
                backend: Some(backend.clone()),
                caller: None,
                sessions: None,
                audit: Arc::new(|_: &str, _: &str, _: serde_json::Value| {}),
                trust: Default::default(),
                api_port: None,
                https: Some(None),
                door: None,
                door_site: None,
                log_name: None,
                recordings: set,
                transcripts: Default::default(),
                options: BOTH,
                journal: None,
            })
            .unwrap();
            f(&running.voice().unwrap().hub, &dir.join("voice"));
            store.files_sync(&dir).unwrap();
            let closed = [running.store().unwrap(), store.probe()];
            drop(running);
            drop(kept);
            drop(store);
            idn_common::testing::wait_for("the stores closed", Duration::from_secs(20), || {
                closed.iter().all(idn_store::Probe::is_closed)
            });
        };
    let location = || {
        RecordingsStore::Location(RecordingsLocation {
            location: "loc-clips".into(),
            ..Default::default()
        })
    };
    let sound = |voice: &std::path::Path, id: u64| {
        let path = idn_voice::record::path(voice, id);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, [0, 0, 0, 0, 3, 0, 0xF8, 1, 1]).unwrap();
    };
    let all_play = |hub: &idn_voice::hub::Hub, voice: &std::path::Path| {
        for id in 1..=20 {
            assert!(hub.store.transmission(id).unwrap().is_some());
            let frames = idn_voice::record::read(voice, id).unwrap();
            assert_eq!(frames, [(0, vec![0xF8, 1, 1])], "recording {id}");
        }
    };
    run("a", RecordingsStore::Database, &|hub, voice| {
        for id in 1..=20 {
            sound(voice, id);
            hub.store.put_transmission(&talk(id)).unwrap();
        }
        hub.store.flush().unwrap();
    });
    run("b", location(), &all_play);
    run("c", location(), &all_play);
    run("d", RecordingsStore::Database, &all_play);
    run("e", location(), &|hub, voice| {
        all_play(hub, voice);
        for id in 1..=20 {
            hub.store.remove_transmission(id).unwrap();
            idn_voice::record::remove(voice, id);
        }
        // A talk being recorded.
        sound(voice, 30);
    });
    run("f", location(), &|_, voice| {
        assert!(idn_voice::record::files(voice).is_empty());
    });
    let voices = backend.sibling(&base.join("x"), "voice").unwrap();
    for b in [&voices, &backend] {
        idn_store::Store::open(b).unwrap().drop_schema().unwrap();
    }
}

/// The names' site part: the one set, else the site CA's fingerprint's first 16 hex
/// digits, lower case; the timings as set.
#[test]
fn how_recordings_are_sent_comes_from_the_site_managers_settings() {
    use crate::link::server::RecordingsLocation;
    let fp = "0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF";
    let l = RecordingsLocation {
        uploads: 3,
        retry_min: std::time::Duration::from_secs(7),
        ..Default::default()
    };
    let c = super::clip_settings(&l, fp);
    assert_eq!(c.site, "0123456789abcdef");
    assert_eq!(c.uploads, 3);
    assert_eq!(c.retry_first, std::time::Duration::from_secs(7));
    let c = super::clip_settings(
        &RecordingsLocation {
            site: Some("north-campus".into()),
            ..Default::default()
        },
        fp,
    );
    assert_eq!(c.site, "north-campus");
}

/// What Voice is started with on `dir`, with the options `voice` and `messaging`; what is
/// audited goes to `audited`.
pub(super) fn parts_on(
    dir: &std::path::Path,
    a: &idn_authority::Authority,
    (voice, messaging): (bool, Option<bool>),
    audited: &Arc<std::sync::Mutex<Vec<(String, String)>>>,
) -> super::Parts {
    use idn_common::sync::LockOk as _;
    let audited = audited.clone();
    super::Parts {
        public_urls: None,
        door_addrs: None,
        dir: dir.to_owned(),
        users: Arc::new(crate::users::Users::new(dir, None)),
        authority: a.clone(),
        logins: Default::default(),
        broker: None,
        notices: None,
        data: None,
        backend: None,
        caller: None,
        sessions: None,
        node: None,
        audit: Arc::new(move |who: &str, what: &str, _: serde_json::Value| {
            audited.lock_ok().push((who.to_owned(), what.to_owned()));
        }),
        trust: Default::default(),
        api_port: None,
        https: Some(None),
        door: None,
        door_site: None,
        log_name: None,
        recordings: Default::default(),
        transcripts: Default::default(),
        options: idn_voice::model::StartOptions { voice, messaging },
        journal: None,
    }
}

/// Voice started on `dir` as the Site Manager does ([`parts_on`]); `None`: it has nothing to
/// run with.
fn started(
    dir: &std::path::Path,
    a: &idn_authority::Authority,
    options: (bool, Option<bool>),
    audited: &Arc<std::sync::Mutex<Vec<(String, String)>>>,
) -> Option<Running> {
    let parts = parts_on(dir, a, options, audited);
    parts
        .options
        .runs()
        .then(|| super::start_inner(parts).unwrap())
}

/// How each try went, as the Site Manager is told: whether Voice runs.
type Tried = Arc<std::sync::Mutex<Vec<bool>>>;

/// What is told of the tries, into `tried`.
fn into(tried: &Tried) -> super::Told {
    use idn_common::sync::LockOk as _;
    let tried = tried.clone();
    Box::new(move |now| tried.lock_ok().push(now.is_ok()))
}

/// The status and the code `kept`'s routes answer `GET /api/channels` with.
fn asked(kept: &super::Kept) -> (u16, serde_json::Value) {
    use tower::ServiceExt as _;
    let app = axum::Router::new().nest_service("/voice", kept.router());
    runtime().block_on(async move {
        let req = axum::http::Request::get("/voice/api/channels")
            .body(axum::body::Body::empty())
            .unwrap();
        let answer = app.oneshot(req).await.unwrap();
        let status = answer.status().as_u16();
        let body = axum::body::to_bytes(answer.into_body(), 1 << 20)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
        (status, v["code"].clone())
    })
}

/// A Voice that couldn't start is tried again until it runs: said once, with when the next try
/// is, everything that needs it `not_running` meanwhile, its routes there from then on. It
/// stayed off until the Site Manager was started again.
#[test]
fn a_voice_that_could_not_start_is_tried_again_until_it_runs() {
    use idn_common::sync::LockOk as _;
    use std::time::Duration;
    let dir = idn_common::testing::TempDir::new("idn-sm-voice-again");
    let a = authority_in(&dir);
    let sm = dir.join("sm");
    std::fs::create_dir_all(&sm).unwrap();
    let store = idn_store::Store::open_redb(&dir.join("events.redb")).unwrap();
    let journal = crate::journal::Journal::open(&store, &sm, None).unwrap();
    // (A file where its folder is to be.)
    std::fs::write(sm.join("voice"), "x").unwrap();
    let tried = Tried::default();
    let mut parts = parts_on(&sm, &a, (true, None), &Arc::default());
    parts.journal = Some(journal.clone());
    let gaps = (Duration::from_millis(500), Duration::from_millis(500));
    let kept = super::Kept::start_every(parts, into(&tried), gaps).unwrap();
    assert!(kept.error().is_some());
    assert!(kept.voice().is_none() && kept.found().is_none());
    assert_eq!(asked(&kept), (503, "not_running".into()));
    let within = Duration::from_secs(30);
    idn_common::testing::wait_for("the time of a next try", within, || {
        kept.retry_at_ms().is_some()
    });
    idn_common::testing::wait_for("more tries", within, || tried.lock_ok().len() >= 3);
    let told = || -> Vec<serde_json::Value> {
        let all = journal.after(0, 100).unwrap();
        all.into_iter()
            .filter(|e| e["event"] == super::FAILED)
            .collect()
    };
    let first = told();
    assert_eq!(first.len(), 1, "once, not at each try: {first:?}");
    assert_eq!(
        (&first[0]["part"], &first[0]["level"]),
        (&"start".into(), &"error".into())
    );
    assert!(first[0]["retry_at"].as_u64().is_some(), "{first:?}");
    // What was in the way gone: it runs, once, and nothing is tried any more.
    std::fs::remove_file(sm.join("voice")).unwrap();
    idn_common::testing::wait_for("Voice running", within, || kept.voice().is_some());
    idn_common::testing::wait_for("its end told", within, || told().len() == 2);
    assert_eq!(told()[1]["over"], true);
    assert_eq!((kept.error(), kept.retry_at_ms()), (None, None));
    let (status, code) = asked(&kept);
    assert!(status != 503 && code != "not_running", "{status} {code}");
    let tries = tried.lock_ok().clone();
    assert_eq!(tries.iter().filter(|ok| **ok).count(), 1);
    assert_eq!(tries.last(), Some(&true));
    std::thread::sleep(gaps.0 * 2);
    assert_eq!(tried.lock_ok().len(), tries.len(), "tried beside the first");
}

/// A stop while Voice waits for its next try ends that wait at once, and no try follows; one
/// with nothing to run with (switched off) is never tried.
#[test]
fn a_stop_ends_the_wait_for_the_next_try() {
    use idn_common::sync::LockOk as _;
    use std::time::{Duration, Instant};
    let dir = idn_common::testing::TempDir::new("idn-sm-voice-wait-ends");
    let a = authority_in(&dir);
    let sm = dir.join("sm");
    std::fs::create_dir_all(&sm).unwrap();
    std::fs::write(sm.join("voice"), "x").unwrap();
    let start = |options, tried: &Tried, wait| {
        let parts = parts_on(&sm, &a, options, &Arc::default());
        super::Kept::start_every(parts, into(tried), (wait, wait))
    };
    let tried = Tried::default();
    let long = Duration::from_secs(600);
    let kept = start((true, None), &tried, long).unwrap();
    assert!(kept.retry_at_ms().is_some());
    let from = Instant::now();
    drop(kept);
    assert!(from.elapsed() < Duration::from_secs(10), "waited it out");
    assert_eq!(*tried.lock_ok(), [false]);
    // Stopping (its app data off first): no try from then on, though what was in the way is
    // gone.
    let tried = Tried::default();
    let gap = Duration::from_millis(500);
    let kept = start((true, None), &tried, gap).unwrap();
    kept.data_off();
    let before = tried.lock_ok().len();
    std::fs::remove_file(sm.join("voice")).unwrap();
    std::thread::sleep(gap * 3);
    assert_eq!(tried.lock_ok().len(), before);
    assert!(kept.voice().is_none());
    drop(kept);
    let tried = Tried::default();
    assert!(start((false, None), &tried, gap).is_none());
    assert!(tried.lock_ok().is_empty());
}

/// A damaged database isn't tried again for ever, nor made anew: what must be done is said.
#[test]
fn a_damaged_database_is_not_tried_again() {
    use idn_common::sync::LockOk as _;
    use std::time::Duration;
    let dir = idn_common::testing::TempDir::new("idn-sm-voice-damaged");
    let a = authority_in(&dir);
    let sm = dir.join("sm");
    std::fs::create_dir_all(sm.join("voice")).unwrap();
    let file = sm.join("voice").join("voice.redb");
    let bytes = vec![b'x'; 8192];
    std::fs::write(&file, &bytes).unwrap();
    let store = idn_store::Store::open_redb(&dir.join("events.redb")).unwrap();
    let journal = crate::journal::Journal::open(&store, &sm, None).unwrap();
    let mut parts = parts_on(&sm, &a, (true, None), &Arc::default());
    parts.journal = Some(journal.clone());
    let tried = Tried::default();
    let gap = Duration::from_millis(10);
    let kept = super::Kept::start_every(parts, into(&tried), (gap, gap)).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(*tried.lock_ok(), [false]);
    assert!(kept.error().is_some() && kept.retry_at_ms().is_none());
    let all = journal.after(0, 100).unwrap();
    let e = all.iter().find(|e| e["event"] == super::FAILED).unwrap();
    assert!(e["retry_at"].is_null(), "{e}");
    assert!(e["text"].as_str().unwrap().contains("backup"), "{e}");
    assert_eq!(std::fs::read(&file).unwrap(), bytes, "left as it was");
}

/// `running` stopped, its database closed: the folder is free for the next start.
fn stopped(running: Running) {
    let store = running.store().unwrap();
    drop(running);
    idn_common::testing::wait_for(
        "Voice's store closed",
        std::time::Duration::from_secs(20),
        || store.is_closed(),
    );
}

/// What is on for the site, as phones and the health are told it.
fn features(running: &Running) -> (bool, bool) {
    let found = running.found().unwrap();
    let told = super::info(Some(&found), None, None)["features"].clone();
    let health = serde_json::to_value(found.health().unwrap()).unwrap();
    assert_eq!(health["features"], told);
    (
        told["voice"].as_bool().unwrap(),
        told["messaging"].as_bool().unwrap(),
    )
}

pub(super) fn authority_in(dir: &std::path::Path) -> idn_authority::Authority {
    idn_authority::Authority::open(idn_authority::AuthorityConfig {
        state_dir: dir.join("authority"),
        passphrase: Some("voice passphrase".into()),
    })
    .unwrap()
}

/// What Voice runs with at its first start, for each way to give the two options.
#[test]
fn the_options_say_what_voice_starts_with() {
    let dir = idn_common::testing::TempDir::new("idn-sm-voice-options");
    let a = authority_in(&dir);
    let audited = Arc::default();
    let rows = [
        ((false, None), None),
        ((false, Some(false)), None),
        ((true, None), Some((true, true))),
        ((false, Some(true)), Some((false, true))),
        ((true, Some(false)), Some((true, false))),
    ];
    for (i, (given, want)) in rows.into_iter().enumerate() {
        let r = started(&dir.join(format!("sm{i}")), &a, given, &audited);
        assert_eq!(r.as_ref().map(features), want, "{given:?}");
        if let Some(r) = r {
            stopped(r);
        }
    }
}

/// A switch changed while Voice ran stays as it is over a restart with the same options, a
/// start without Voice in between or not; an option given otherwise sets its own alone.
#[test]
fn a_switch_changed_live_outlives_a_restart() {
    let dir = idn_common::testing::TempDir::new("idn-sm-voice-live");
    let a = authority_in(&dir);
    let audited = Arc::default();
    let sm = dir.join("sm");
    let r = started(&sm, &a, (true, None), &audited).unwrap();
    super::set_features(r.asked(), Some(false), None, None, "ann").unwrap();
    stopped(r);
    let r = started(&sm, &a, (true, None), &audited).unwrap();
    assert_eq!(features(&r), (false, true));
    stopped(r);
    assert!(started(&sm, &a, (false, None), &audited).is_none());
    let r = started(&sm, &a, (true, None), &audited).unwrap();
    assert_eq!(features(&r), (false, true), "a start without Voice counts");
    stopped(r);
    let r = started(&sm, &a, (true, Some(false)), &audited).unwrap();
    assert_eq!(features(&r), (false, false));
    stopped(r);
}

/// The switches changed while Voice runs: one not given stays, both off leave it running,
/// each change is audited as one of the settings, and there is nothing to change without it.
#[test]
fn the_switches_are_changed_while_voice_runs() {
    use idn_common::sync::LockOk as _;
    let dir = idn_common::testing::TempDir::new("idn-sm-voice-features");
    let a = authority_in(&dir);
    let audited = Arc::default();
    let r = started(&dir.join("sm"), &a, (true, None), &audited).unwrap();
    let set = |voice, messaging| {
        let now = super::set_features(r.asked(), voice, messaging, None, "ann").unwrap();
        assert_eq!(features(&r), (now.voice, now.messaging));
        (now.voice, now.messaging)
    };
    assert_eq!(set(None, None), (true, true));
    assert_eq!(set(None, Some(false)), (true, false));
    assert_eq!(set(Some(true), None), (true, false));
    assert_eq!(set(Some(false), None), (false, false));
    assert_eq!(set(None, Some(true)), (false, true));
    // (Voice hands its audit records on from a thread of its own, in their order: the
    // next change's record comes after all of these.)
    let changes = || {
        audited
            .lock_ok()
            .iter()
            .filter(|(who, what)| who == "ann" && what == "voice.settings")
            .count()
    };
    // App data's by itself, whatever the other two are.
    let now = super::set_features(r.asked(), None, None, Some(false), "ann").unwrap();
    assert_eq!((now.voice, now.messaging, now.data), (false, true, false));
    idn_common::testing::wait_for(
        "the changes audited",
        std::time::Duration::from_secs(10),
        || changes() >= 4,
    );
    assert_eq!(changes(), 4, "a call that changes nothing isn't one");
    let e = super::send_data(r.asked(), &["person:ann".into()], "t", "p").unwrap_err();
    assert_eq!(e.code, crate::Code::TurnedOff);
    let now = super::set_features(r.asked(), Some(false), Some(false), Some(true), "ann").unwrap();
    assert_eq!((now.voice, now.messaging, now.data), (false, false, true));
    let sent = super::send_data(r.asked(), &["person:ann".into()], "t", "p").unwrap();
    assert_eq!((sent.sessions, sent.kept), (0, 0), "nobody is connected");
    assert!(super::data_state(r.asked(), sent.push).unwrap().is_empty());
    let e = super::data_state(r.asked(), sent.push + 1).unwrap_err();
    assert_eq!(e.code, crate::Code::NotFound);
    let e = super::send_data(r.asked(), &["person:ann".into()], "no spaces", "p").unwrap_err();
    assert_eq!(e.code, crate::Code::BadRequest);
    assert!(super::sessions(r.asked()).unwrap().is_empty());
    let e = super::set_features(None, Some(true), None, None, "ann").unwrap_err();
    assert_eq!(e.code, crate::Code::NotRunning);
    stopped(r);
}

/// The origins whose pages may use Voice set while it runs: one that is none is refused, each
/// change is audited, and there is nothing to change without it.
#[test]
fn the_origins_are_set_while_voice_runs() {
    use idn_common::sync::LockOk as _;
    let dir = idn_common::testing::TempDir::new("idn-sm-voice-origins");
    let a = authority_in(&dir);
    let audited = Arc::default();
    let r = started(&dir.join("sm"), &a, (true, None), &audited).unwrap();
    let app = ["https://app.example.com".to_owned()];
    super::set_origins(r.asked(), &app, "ann").unwrap();
    let e = super::set_origins(r.asked(), &["not an origin".to_owned()], "ann").unwrap_err();
    assert_eq!(e.code, crate::Code::BadRequest);
    // (Voice hands its audit records on from a thread of its own.)
    let changes = || {
        audited
            .lock_ok()
            .iter()
            .filter(|(who, what)| who == "ann" && what == "voice.origins")
            .count()
    };
    idn_common::testing::wait_for(
        "the change audited",
        std::time::Duration::from_secs(10),
        || changes() >= 1,
    );
    assert_eq!(changes(), 1, "the refused one isn't audited");
    let e = super::set_origins(None, &app, "ann").unwrap_err();
    assert_eq!(e.code, crate::Code::NotRunning);
    stopped(r);
}

/// The site as its users' changes see it, with the Voice given.
struct Side {
    authority: idn_authority::Authority,
    dir: std::path::PathBuf,
    users: crate::users::Users,
    voice: Option<super::Found>,
}

impl crate::site_api::SiteSide for Side {
    fn authority(&self) -> &idn_authority::Authority {
        &self.authority
    }
    fn dir(&self) -> &std::path::Path {
        &self.dir
    }
    fn users(&self) -> &crate::users::Users {
        &self.users
    }
    fn user_changed(&self, _: &str) {}
    fn voice(&self) -> Option<super::Found> {
        self.voice.clone()
    }
    fn revoke(&self, _: &str, _: &str) -> std::io::Result<bool> {
        Ok(false)
    }
    fn files_changed(&self) {}
}

/// Whoever is given a removed user's name has nothing of theirs in Voice, also when Voice
/// didn't run at the removal; a change of a user leaves theirs.
#[test]
fn a_name_given_again_has_nothing_of_the_one_before() {
    use crate::site_api::{user_remove, user_set};
    use idn_voice::model::{InstantFrom, UserSettings};
    let dir = idn_common::testing::TempDir::new("idn-sm-voice-forget");
    let a = authority_in(&dir);
    let sm = dir.join("sm");
    std::fs::create_dir_all(&sm).unwrap();
    let r = started(&sm, &a, (true, None), &Arc::default()).unwrap();
    let mut side = Side {
        authority: a.clone(),
        users: crate::users::Users::new(&sm, None),
        dir: sm,
        voice: r.found(),
    };
    let voice = r.voice().unwrap();
    let own = |from: InstantFrom| {
        let s = UserSettings {
            instant_from: from,
            ..Default::default()
        };
        voice.hub.store.put_user_settings("sam", &s).unwrap();
    };
    let kept = || {
        let s = voice.hub.store.try_user_settings("sam").unwrap();
        s.instant_from == InstantFrom::Never
    };
    assert!(!user_set(&side, "sam", Some("password1"), None).unwrap());
    own(InstantFrom::Never);
    assert!(user_set(&side, "sam", Some("password2"), None).unwrap());
    assert!(kept(), "a new password only");
    user_remove(&side, "sam").unwrap();
    assert!(!kept(), "gone with the user");
    // Removed while Voice couldn't be told.
    assert!(!user_set(&side, "sam", Some("password1"), None).unwrap());
    own(InstantFrom::Never);
    let found = side.voice.take();
    user_remove(&side, "sam").unwrap();
    assert!(kept());
    side.voice = found;
    assert!(user_set(&side, "sam", Some("short"), None).is_err());
    assert!(kept(), "a refused one changes nothing");
    assert!(!user_set(&side, "sam", Some("password3"), None).unwrap());
    assert!(!kept(), "the new sam starts afresh");
    drop(voice);
    stopped(r);
}

/// Voice dropped by the site's program within a call to it (the last handle let go there)
/// stops, and that call returns.
#[test]
fn voice_may_be_dropped_in_a_call_to_the_program() {
    use idn_common::sync::LockOk as _;
    use idn_voice::data::{DataFrom, DataHost, DataReply, DataRequest, SessionEvent};
    use std::sync::atomic::{AtomicBool, Ordering};
    #[derive(Default)]
    struct Holds {
        running: std::sync::Mutex<Option<Running>>,
        dropped: AtomicBool,
    }
    impl DataHost for Holds {
        fn request(&self, _: DataRequest, _: DataReply) {}
        fn session(&self, _: SessionEvent, _: DataFrom) {
            let r = self.running.lock_ok().take();
            if r.is_some() {
                drop(r);
                self.dropped.store(true, Ordering::Relaxed);
            }
        }
    }
    let dir = idn_common::testing::TempDir::new("idn-sm-voice-dropped-within");
    let a = authority_in(&dir);
    let r = started(&dir.join("sm"), &a, (true, None), &Arc::default()).unwrap();
    let store = r.store().unwrap();
    let v = r.voice().unwrap();
    let holds = Arc::new(Holds::default());
    *holds.running.lock_ok() = Some(r);
    v.set_data_host(Some(holds.clone()));
    let ann = idn_voice::hub::Who {
        name: "ann".into(),
        user: true,
        ..Default::default()
    };
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    // (Told at the next tick.)
    v.hub.connect(ann, tx).unwrap();
    drop(v);
    let within = std::time::Duration::from_secs(20);
    idn_common::testing::wait_for("Voice dropped", within, || {
        holds.dropped.load(Ordering::Relaxed)
    });
    idn_common::testing::wait_for("its store closed", within, || store.is_closed());
}

/// A moment the users or the site password can't be read: the users and the password
/// stamps are as last read, so Voice ends nobody's login or session, and a sign-in is
/// busy, not wrong.
#[test]
fn unreadable_users_and_password_are_given_as_last_read() {
    use idn_voice::Host as _;
    use std::sync::Arc;
    let dir = idn_common::testing::TempDir::new("idn-sm-voice-unreadable");
    let sm = dir.join("sm");
    std::fs::create_dir_all(&sm).unwrap();
    let a = idn_authority::Authority::open(idn_authority::AuthorityConfig {
        state_dir: dir.join("authority"),
        passphrase: Some("voice passphrase".into()),
    })
    .unwrap();
    let users = Arc::new(crate::users::Users::new(&sm, None));
    users
        .set("sam", Some("password1"), Some(crate::users::Role::Operator))
        .unwrap();
    crate::set_password(&sm, "password-admin").unwrap();
    let parts = super::Parts {
        node: None,
        public_urls: None,
        dir: sm.clone(),
        users,
        authority: a,
        logins: Default::default(),
        broker: None,
        notices: None,
        data: None,
        backend: None,
        caller: None,
        sessions: None,
        audit: Arc::new(|_: &str, _: &str, _: serde_json::Value| {}),
        trust: Default::default(),
        api_port: None,
        https: None,
        door: None,
        door_site: None,
        door_addrs: None,
        log_name: None,
        recordings: Default::default(),
        transcripts: Default::default(),
        options: BOTH,
        journal: None,
    };
    let host = super::SiteHost(parts, Default::default());
    let from = std::net::IpAddr::from([127, 0, 0, 1]);
    let sam = host.password_stamp("sam");
    let admin = host.password_stamp("admin");
    assert!(sam.is_some() && admin.is_some());
    let listed = host.users();
    assert_eq!(listed.len(), 2);
    for file in [crate::users::USERS_FILE, crate::PASSWORD_FILE] {
        std::fs::remove_file(sm.join(file)).unwrap();
        std::fs::create_dir(sm.join(file)).unwrap();
    }
    assert_eq!(host.users(), listed);
    assert_eq!(host.password_stamp("sam"), sam);
    assert_eq!(host.password_stamp("admin"), admin);
    for (name, password) in [("sam", "password1"), ("admin", "password-admin")] {
        assert_eq!(
            host.login(name, password, from),
            Err(idn_voice::LoginRefused::Busy),
            "{name}"
        );
    }
}
