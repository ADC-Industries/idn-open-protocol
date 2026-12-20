use super::Running;

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap()
}

/// Voice dropped inside async code (a host's `Handle` dropped in a task, or while a
/// `#[tokio::test]` unwinds) ends without a panic, as from a plain thread.
#[test]
fn dropped_inside_async_code_without_a_panic() {
    let outer = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let r = Running {
        voice: None,
        _link: None,
        _rt: idn_common::runtime::OwnedRuntime::new(runtime()),
        port: None,
        _kept: None,
    };
    outer.block_on(async move { drop(r) });
    drop(Running {
        voice: None,
        _link: None,
        _rt: idn_common::runtime::OwnedRuntime::new(runtime()),
        port: None,
        _kept: None,
    });
}

#[test]
fn the_https_port_follows_the_api_on_both_ip_versions() {
    if idn_common::switches::value("IDN_VOICE_HTTPS").is_some() {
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
        passphrase: Some("voice".into()),
    })
    .unwrap();
    let users = Users::new(&dir);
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
        passphrase: Some("voice".into()),
    })
    .unwrap();
    let parts = super::Parts {
        public_urls: None,
        dir: dir.join("sm"),
        users: Arc::new(crate::users::Users::new(&dir)),
        authority: a,
        logins: Default::default(),
        broker: None,
        backend: None,
        caller: None,
        sessions: None,
        audit: Arc::new(|_: &str, _: &str, _: serde_json::Value| {}),
        trust: Default::default(),
        api_port: None,
        https: None,
        door: None,
        door_addrs: None,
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
        https: https.then(|| (29203, Some("AA:BB".to_owned()))),
        urls: v.cfg.urls.clone(),
    };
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
        passphrase: Some("voice".into()),
    })
    .unwrap();
    let users = Users::new(&dir);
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
        passphrase: Some("voice".into()),
    })
    .unwrap();
    let door = Arc::new(
        idn_nat::door::Door::bind("127.0.0.1:0".parse().unwrap(), Default::default()).unwrap(),
    );
    let port = door.local_addr().unwrap().port();
    let parts = super::Parts {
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
        users: Arc::new(crate::users::Users::new(&dir)),
        authority: a,
        logins: Default::default(),
        broker: None,
        backend: None,
        caller: None,
        sessions: None,
        audit: Arc::new(|_: &str, _: &str, _: serde_json::Value| {}),
        trust: Default::default(),
        api_port: None,
        https: Some(None),
        door: Some(door.clone()),
    };
    let running = super::start_inner(parts).unwrap();
    assert_eq!(running.port, None, "no HTTPS port");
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
