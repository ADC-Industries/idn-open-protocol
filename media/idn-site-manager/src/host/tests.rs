//! The hosted Site Manager's tests.

use super::*;

/// Started in this process: its authority, discovery server and API answer; a
/// password set through the handle; stopped (no Voice, no mDNS from tests).
#[test]
fn a_site_manager_hosted_in_this_process() {
    // SAFETY: set before the Site Manager reads it; this test is its module's only one.
    unsafe { std::env::set_var("IDN_VOICE_HTTPS", "off") };
    let dir = idn_common::testing::TempDir::new("idn-sm-host");
    let lines = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let seen = lines.clone();
    let config = Config {
        discovery_port: idn_common::testing::test_port(),
        api_port: Some(idn_common::testing::test_port()),
        announce: false,
        open_new_site: Some(Duration::from_secs(60)),
        password: Some("a-long-site-password".into()),
        voice: true,
        ..Config::new(dir.to_path_buf())
    };
    let site = start(config.clone(), move |l| seen.lock_ok().push(l)).expect("it starts");
    assert!(!site.authority().ca_fingerprint().is_empty());
    let (port, fp) = site.api().expect("its API serves");
    assert!(!fp.is_empty());
    assert!(std::net::TcpStream::connect(("127.0.0.1", port)).is_ok());
    assert!(std::net::TcpStream::connect(("127.0.0.1", site.discovery_port())).is_ok());
    let mut left_open = events_channel(port);
    // Typed commands, as a user: their role checked, audited as theirs.
    use crate::typed::SiteCommand;
    site.run("admin", &SiteCommand::Pairing { seconds: Some(60) })
        .expect("the admin may open the site");
    events_health_and_callers(&site);
    assert!(
        site.run("nobody", &SiteCommand::Close {}).is_err(),
        "no such user: refused"
    );
    cloud_backup_hosted(&site, &dir);
    // The matrix's cells, copies and templates answered (no machines here).
    let cell = SiteCommand::RouteCell {
        receiver_id: "idn/ab/Desk".into(),
        ch: 0,
        tx_id: "A (Mic)".into(),
        tx_ch: 0,
        on: Some(true),
    };
    let e = site.run("admin", &cell).unwrap_err();
    assert!(e.text.contains("no receiver"), "{e}");
    let copy = SiteCommand::CopySettings {
        from: "ab".into(),
        to: vec!["cd".into()],
        groups: vec![],
        pin: None,
    };
    let e = site.run("admin", &copy).unwrap_err();
    assert!(e.text.contains("no such machine"), "{e}");
    let tpl = SiteCommand::ApplyTemplate {
        name: "Booth".into(),
        to: vec!["cd".into()],
    };
    assert!(
        site.run("admin", &tpl)
            .unwrap_err()
            .text
            .contains("no template")
    );
    // A machine named many times is sent the settings once.
    let apply = SiteCommand::Apply {
        to: vec!["cd".into(); 5],
        settings: [("audio.mic".to_owned(), serde_json::json!(true))]
            .into_iter()
            .collect(),
    };
    let sent = site.run("admin", &apply).expect("answered");
    assert_eq!(sent["results"].as_array().map(Vec::len), Some(1), "{sent}");
    // Join codes (extensions §E.10.10): a new site takes them; issued to an operator
    // and up, shown once, listed without the code, audited.
    assert_eq!(
        site.authority().join_mode(),
        idn_open_protocol::trust::JoinMode::CodeOrApproval
    );
    assert_eq!(
        crate::users::needs("/api/v1/join_code", &serde_json::Value::Null),
        crate::users::Role::Admin,
        "a join code lets a machine in, as approving does"
    );
    let issued = site
        .run("admin", &SiteCommand::JoinCode { cancel: None })
        .expect("a join code");
    let code = issued["code"].as_str().unwrap_or("");
    assert!(
        code.len() == 6 && code.bytes().all(|b| b.is_ascii_digit()),
        "{issued}"
    );
    assert!(issued["expires"].as_u64().is_some(), "{issued}");
    let listed = site.authority().join_codes();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].issuer, "admin");
    let audit = site.api.as_ref().unwrap().state.users.audit_log(50);
    let entry = audit
        .iter()
        .find(|e| e["action"] == "join_code")
        .expect("the issue audited");
    assert!(
        !entry.to_string().contains(code),
        "the code isn't in the audit"
    );
    site.run(
        "admin",
        &SiteCommand::JoinCode {
            cancel: Some(listed[0].id),
        },
    )
    .expect("taken back");
    assert!(site.authority().join_codes().is_empty());
    tokens_by_role(&site);
    shared_front(&site);
    voice_where(&site);
    site.set_password("another-long-password").unwrap();
    // The site password is the admin's: their tokens withdrawn.
    let nb = idn_open_protocol::trust::token::not_before_key(crate::users::ADMIN);
    assert!(
        site.authority()
            .options()
            .entries()
            .iter()
            .any(|(_, k, _)| *k == nb),
        "the admin's not-before is a site option"
    );
    let said = lines.lock_ok().join("\n");
    assert!(said.contains("site authority: CA fingerprint"), "{said}");
    assert!(said.contains("window for machines is open"), "{said}");
    let ds_port = site.discovery_port();
    site.stop();
    // Stopped is stopped: the API's port free at once, its push channel ended.
    assert!(
        std::net::TcpListener::bind(("0.0.0.0", port)).is_ok(),
        "the API's port is free once stop() returns"
    );
    left_open
        .get_ref()
        .sock
        .set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    let end = std::time::Instant::now() + Duration::from_secs(3);
    loop {
        match left_open.read() {
            Ok(_) => {}
            Err(tungstenite::Error::Io(e))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(_) => break,
        }
        assert!(
            std::time::Instant::now() < end,
            "the push channel ended with the Site Manager"
        );
    }
    // A password too short is said, not a failed start; started again on the same
    // ports.
    let seen = lines.clone();
    let again = start(
        Config {
            password: Some("short".into()),
            ..config.clone()
        },
        move |l| seen.lock_ok().push(l),
    )
    .expect("it starts again, a bad password said");
    assert_eq!(again.discovery_port(), ds_port);
    assert_eq!(again.api().map(|a| a.0), Some(port));
    let said = lines.lock_ok().join("\n");
    assert!(said.contains("site password not taken"), "{said}");
    assert_eq!(again.api_error(), None);
    // Its API port taken by another program: no other port tried, the start not failed;
    // the site runs without the API and says why.
    let other = idn_common::testing::TempDir::new("idn-sm-host-taken");
    let seen = lines.clone();
    let taken = start(
        Config {
            dir: other.to_path_buf(),
            discovery_port: idn_common::testing::test_port(),
            password: None,
            ..config
        },
        move |l| seen.lock_ok().push(l),
    )
    .expect("it starts without its API");
    assert_eq!(taken.api(), None);
    let why = taken.api_error().expect("why the API isn't served");
    assert!(why.contains(&port.to_string()), "{why}");
    assert!(
        std::net::TcpStream::connect(("127.0.0.1", taken.discovery_port())).is_ok(),
        "its discovery server serves"
    );
    taken.stop();
    again.stop();
}

/// Tokens for the engines (idn-site-manager.md §SM.3.5): each role gets the scopes it may have, signed by
/// the site; a host's own user gets one without a role; a user changed has their
/// tokens withdrawn (a not-before every machine gets); the audit says who asked.
/// The host's typed view: a machine asking to join, approved for a
/// caller, coming online and going: typed events in order, waited for; its health; the
/// audit with the caller's address and client.
/// The cloud backup set up and read by the host, as a user: the typed commands, and the
/// status's `cloud` part.
fn cloud_backup_hosted(site: &Handle, dir: &std::path::Path) {
    use crate::typed::SiteCommand;
    let copies = dir.join("copies");
    std::fs::create_dir_all(&copies).unwrap();
    let add = |id: &str, name: &str, remote: serde_json::Value| {
        let add = SiteCommand::StorageLocationAdd {
            name: name.into(),
            remote: crate::typed::SignIn(remote),
            scope: None,
            machine: None,
            limit: None,
            id: Some(id.into()),
        };
        site.run("admin", &add)
    };
    let disk = serde_json::json!({"kind": "folder", "path": copies});
    add("loc-disk", "Disk", disk.clone()).unwrap();
    // (An id given is a new one's.)
    assert!(add("loc-disk", "Another", disk).is_err());
    let set = SiteCommand::CloudBackup {
        on: None,
        location: Some("loc-disk".into()),
        folder: Some("Church".into()),
        from_hour: Some(1),
        to_hour: Some(5),
        keep_days: None,
        hold_back_percent: Some(80),
        leftover_hours: Some(48),
        overdue_days: Some(3),
        site: None,
        library: Some(true),
        recordings: None,
        settings: None,
    };
    assert_eq!(site.run("admin", &set).unwrap()["ok"], true);
    let c = site.cloud_status().expect("with the API");
    assert_eq!(c["location"], "loc-disk");
    assert_eq!(
        (
            c["folder"].as_str(),
            c["from_hour"].as_u64(),
            c["overdue_days"].as_u64()
        ),
        (Some("Church"), Some(1), Some(3))
    );
    assert_eq!(
        (c["on"].as_bool(), c["library"].as_bool()),
        (Some(false), Some(true))
    );
    assert_eq!(c["hold_back_percent"], 80);
    assert_eq!(c["leftover_hours"], 48);
    assert_eq!(c["location_error"], "");
    assert!(c["machines"].is_object() && c["machine"].is_string(), "{c}");
    // Checked as over HTTP: a bad hour, a copy now while it is off.
    let bad = SiteCommand::CloudBackup {
        on: None,
        location: None,
        folder: None,
        from_hour: Some(30),
        to_hour: None,
        keep_days: None,
        hold_back_percent: None,
        leftover_hours: None,
        overdue_days: None,
        site: None,
        library: None,
        recordings: None,
        settings: None,
    };
    assert!(
        site.run("admin", &bad)
            .unwrap_err()
            .text
            .contains("0 to 23")
    );
    let state = &site.api.as_ref().expect("its API serves").state;
    for wrong in [serde_json::json!(101), serde_json::json!("half")] {
        let e = state
            .cloud_backup(&serde_json::json!({ "hold_back_percent": wrong }))
            .unwrap_err();
        assert!(e.text.contains("0 to 100"), "{e}");
    }
    assert!(
        site.run("admin", &SiteCommand::CloudBackupNow {})
            .unwrap_err()
            .text
            .contains("off")
    );
    // A pasted address with no sign-in under way.
    let finish = SiteCommand::StorageDriveFinish {
        url: "http://127.0.0.1:53682/?code=x".into(),
        id: None,
        name: Some("Drive".into()),
        folder: None,
        shared_drive: None,
        client_id: None,
        client_secret: None,
        limit: None,
        moved: None,
    };
    assert!(
        site.run("admin", &finish)
            .unwrap_err()
            .text
            .contains("no sign-in")
    );
    // A location in use isn't removed, the backup on or not; it can't be gone from.
    let remove = |id: &str| {
        site.run(
            "admin",
            &SiteCommand::StorageLocationRemove {
                id: id.into(),
                force: None,
            },
        )
    };
    let e = remove("loc-disk").unwrap_err();
    assert!(e.text.contains("cloud copy"), "{e}");
    for (v, why) in [
        (serde_json::json!({"location": "loc-none"}), "no storage"),
        (serde_json::json!({"location": "", "on": true}), "location"),
        (
            serde_json::json!({"remote": {"kind": "folder", "path": "/srv/copies"}}),
            "`remote`",
        ),
        (serde_json::json!({"limit": "2M"}), "`limit`"),
    ] {
        let e = state.cloud_backup(&v).unwrap_err();
        assert!(e.text.contains(why), "{e}");
    }
    // A storage's sign-in: sealed in the list, masked in the status, and neither in
    // the audit nor anywhere in the Site Manager's folder in plain.
    let (access, secret) = ("AKIAEXAMPLEKEY7890", "s3-secret-example-0123456789");
    let s3 = serde_json::json!({"kind": "s3", "provider": "Minio",
        "endpoint": "http://s3.example.invalid:9000", "region": "us-east-1",
        "bucket": "church-backup", "path": "", "access_key": access,
        "secret_key": secret});
    add("loc-s3", "Store", s3).unwrap();
    state
        .cloud_backup(&serde_json::json!({"location": "loc-s3"}))
        .unwrap();
    remove("loc-disk").unwrap();
    let c = state.storage_state().to_string();
    assert!(c.contains("church-backup") && !c.contains(secret), "{c}");
    let audit = site.api.as_ref().unwrap().state.users.audit_log(50);
    let entry = audit
        .iter()
        .find(|e| e["action"] == "storage.location_add" && e["detail"]["remote"]["kind"] == "s3")
        .unwrap_or_else(|| panic!("the change audited: {audit:?}"));
    assert_eq!(entry["detail"]["remote"]["bucket"], "church-backup");
    let all = serde_json::Value::Array(audit).to_string();
    assert!(!all.contains(secret) && !all.contains(access), "{all}");
    fn holds(dir: &std::path::Path, what: &[u8]) -> Option<std::path::PathBuf> {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                if let Some(f) = holds(&p, what) {
                    return Some(f);
                }
            } else if std::fs::read(&p).is_ok_and(|b| b.windows(what.len()).any(|w| w == what)) {
                return Some(p);
            }
        }
        None
    }
    assert_eq!(holds(dir, secret.as_bytes()), None, "the secret in plain");
}

fn events_health_and_callers(site: &Handle) {
    use crate::typed::{SiteCommand, TokenAud};
    use idn_open_protocol::trust::{DeviceRole, Enrollment, EnrollmentConfig};
    let start = site.events(0).next;
    let ddir = idn_common::testing::TempDir::new("idn-sm-host-dev");
    let dev = Enrollment::start(EnrollmentConfig {
        discovery_server: format!("127.0.0.1:{}", site.discovery_port()),
        state_dir: ddir.to_path_buf(),
        name: "Stage PC".into(),
        role: DeviceRole::App,
        passphrase: None,
    })
    .unwrap();
    // Waits for an event `pick` takes; the place after it.
    let wait_for = |from: u64, what: &str, pick: &dyn Fn(&SiteEvent) -> bool| {
        let end = std::time::Instant::now() + Duration::from_secs(15);
        let mut at = from;
        while std::time::Instant::now() < end {
            let got = site.events_wait(at, Duration::from_millis(500));
            assert!(!got.missed);
            for e in &got.events {
                if pick(&e.event) {
                    return (e.clone(), e.seq);
                }
            }
            at = got.next;
        }
        panic!("no {what} event: {:?}", site.events(from).events);
    };
    let (asked, at) = wait_for(
        start,
        "join_requested",
        &|e| matches!(e, SiteEvent::JoinRequested { name, .. } if name == "Stage PC"),
    );
    let SiteEvent::JoinRequested {
        id, fingerprint, ..
    } = asked.event
    else {
        unreachable!()
    };
    assert_eq!(asked.level, "info");
    let hostapp = Caller {
        address: "192.168.1.20".into(),
        client: "Host web".into(),
    };
    // Named as it is approved: the name it asked with gives way.
    site.run_from(
        "admin",
        &hostapp,
        &SiteCommand::Approve {
            id,
            name: Some(" Booth ".into()),
        },
    )
    .expect("approved");
    let fp = fingerprint.clone();
    let (_, at) = wait_for(
        at,
        "joined",
        &|e| matches!(e, SiteEvent::DeviceJoined { fingerprint, .. } if *fingerprint == fp),
    );
    let fp = fingerprint.clone();
    let (_, at) = wait_for(
        at,
        "online",
        &|e| matches!(e, SiteEvent::DeviceOnline { fingerprint, .. } if *fingerprint == fp),
    );
    let h = site.device_health();
    let me = h
        .iter()
        .find(|d| d.fingerprint == fingerprint)
        .expect("listed");
    assert!(me.online && me.attention.is_empty(), "{me:?}");
    assert_eq!((me.name.as_str(), me.kind.as_str()), ("Booth", "app"));
    assert!(me.services.is_empty(), "no Node: {me:?}");
    assert!(
        me.machine.is_none() && me.node_started.is_none(),
        "no Node: {me:?}"
    );
    let listed = site.authority().devices();
    let rec = listed
        .iter()
        .find(|d| d.fingerprint == fingerprint)
        .unwrap();
    assert_eq!(rec.name, "Booth");
    assert_eq!(dev.name_in_site().as_deref(), Some("Booth"));
    drop(dev);
    let fp = fingerprint.clone();
    let (_, at) = wait_for(
        at,
        "offline",
        &|e| matches!(e, SiteEvent::DeviceOffline { fingerprint, .. } if *fingerprint == fp),
    );
    // Typed, one for each change (`online` and `offline` in turn), none of them again as an
    // event with no type.
    let told: Vec<&str> = site
        .events(start)
        .events
        .iter()
        .filter_map(|e| match &e.event {
            SiteEvent::DeviceJoined { fingerprint: f, .. } if *f == fingerprint => Some("joined"),
            SiteEvent::DeviceOnline { fingerprint: f, .. } if *f == fingerprint => Some("online"),
            SiteEvent::DeviceOffline { fingerprint: f, .. } if *f == fingerprint => Some("offline"),
            SiteEvent::Other { name, .. }
                if matches!(name.as_str(), "joined" | "online" | "offline") =>
            {
                Some("other")
            }
            _ => None,
        })
        .collect();
    assert_eq!(told[0], "joined", "{told:?}");
    assert!(
        told[1..].chunks(2).all(|c| c == ["online", "offline"]),
        "{told:?}"
    );
    let app = TokenAud {
        engine: "app:hostapp".into(),
        machine: None,
    };
    assert!(
        !site
            .device_health()
            .iter()
            .any(|d| d.fingerprint == fingerprint && d.online)
    );
    // A relay: another machine joins, relays a client app's pairing (with its PIN) and a
    // second one; the host sees them, approves the first (the key comes back through
    // the relay, which keeps nothing), refuses the second; then the machine leaves.
    let rdir = idn_common::testing::TempDir::new("idn-sm-host-relay");
    let relay = Enrollment::start(EnrollmentConfig {
        discovery_server: format!("127.0.0.1:{}", site.discovery_port()),
        state_dir: rdir.to_path_buf(),
        name: "Balcony box".into(),
        role: DeviceRole::App,
        passphrase: None,
    })
    .unwrap();
    let (asked, at) = wait_for(
        at,
        "the relay's join",
        &|e| matches!(e, SiteEvent::JoinRequested { name, .. } if name == "Balcony box"),
    );
    let SiteEvent::JoinRequested {
        id,
        fingerprint: rfp,
        ..
    } = asked.event
    else {
        unreachable!()
    };
    site.run_from("admin", &hostapp, &SiteCommand::Approve { id, name: None })
        .expect("approved");
    let fp = rfp.clone();
    let (_, at) = wait_for(
        at,
        "the relay online",
        &|e| matches!(e, SiteEvent::DeviceOnline { fingerprint, .. } if *fingerprint == fp),
    );
    let ticket = relay
        .request_key("Presenter iPad", Some("2468"))
        .expect("relayed");
    let (asked, at) = wait_for(
        at,
        "key_requested",
        &|e| matches!(e, SiteEvent::KeyRequested { client, .. } if client == "Presenter iPad"),
    );
    let SiteEvent::KeyRequested {
        id: kid, via, pin, ..
    } = asked.event
    else {
        unreachable!()
    };
    assert_eq!((via.as_str(), pin), ("Balcony box", true));
    let waiting = site.key_requests();
    let w = waiting.iter().find(|r| r.id == kid).expect("listed");
    assert_eq!(
        w.pin.as_deref(),
        Some("2468"),
        "the PIN, for the host's PIN level"
    );
    assert!(relay.key_answer(ticket).is_none(), "still waiting");
    let made = site
        .approve_key_request(kid, "admin", &hostapp, &app, "control", Some(365))
        .expect("approved");
    let end = std::time::Instant::now() + Duration::from_secs(10);
    let grant = loop {
        if let Some(g) = relay.key_answer(ticket) {
            break g;
        }
        assert!(
            std::time::Instant::now() < end,
            "no answer through the relay"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(grant.approved, "{grant:?}");
    assert_eq!(grant.key, made["key"].as_str().unwrap());
    let c = site
        .verify_token(&grant.key, "hostapp")
        .expect("the relayed key works");
    assert!(c.exp - c.iat <= 365 * 86_400 && c.exp - c.iat > 364 * 86_400);
    let listed = site.api_keys();
    let k = listed
        .iter()
        .find(|k| k.id == grant.id)
        .expect("in the list");
    assert_eq!(
        (k.name.as_str(), k.by.as_str()),
        ("Presenter iPad", "admin (via Balcony box)")
    );
    assert_eq!(
        (k.engine.as_str(), k.scope.as_str(), k.revoked),
        ("app:hostapp", "control", false)
    );
    let t2 = relay.request_key("Stranger", None).unwrap();
    let (asked, at) = wait_for(
        at,
        "the second",
        &|e| matches!(e, SiteEvent::KeyRequested { client, .. } if client == "Stranger"),
    );
    let SiteEvent::KeyRequested { id: k2, pin, .. } = asked.event else {
        unreachable!()
    };
    assert!(!pin);
    site.deny_key_request(k2, "admin", &hostapp, "not now")
        .unwrap();
    let end = std::time::Instant::now() + Duration::from_secs(10);
    let no = loop {
        if let Some(g) = relay.key_answer(t2) {
            break g;
        }
        assert!(std::time::Instant::now() < end);
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(!no.approved && no.error == "not now", "{no:?}");
    // The pairing code comes from the site: the relay asks for it and
    // shows it; a client typing it is told to the host as `code_ok` (checked here, used
    // up); a wrong one isn't. Only to a machine marked as a pairing relay;
    // before that, it is refused one.
    let e = relay.pairing_code(Duration::from_secs(5)).unwrap_err();
    assert!(e.to_string().contains("pairing relay"), "{e}");
    site.run(
        "admin",
        &crate::typed::SiteCommand::Relay {
            fingerprint: rfp.clone(),
            on: true,
        },
    )
    .expect("marked a relay");
    assert!(
        site.device_health()
            .iter()
            .any(|d| d.fingerprint == rfp && d.relay)
    );
    let (code, until) = relay.pairing_code(Duration::from_secs(5)).expect("a code");
    assert!(
        code.len() == 6 && code.bytes().all(|b| b.is_ascii_digit()),
        "{code}"
    );
    assert!(until > idn_common::epoch::secs());
    assert_eq!(
        relay.pairing_code(Duration::from_secs(5)).unwrap().0,
        code,
        "the same while it lasts"
    );
    let right = relay.request_key("Presenter Phone", Some(&code)).unwrap();
    let (asked, at) = wait_for(
        at,
        "the coded one",
        &|e| matches!(e, SiteEvent::KeyRequested { client, .. } if client == "Presenter Phone"),
    );
    let SiteEvent::KeyRequested {
        id: kc, code_ok, ..
    } = asked.event
    else {
        unreachable!()
    };
    assert!(code_ok, "the site's code, typed right");
    assert!(site.key_requests().iter().any(|r| r.id == kc && r.code_ok));
    site.deny_key_request(kc, "admin", &hostapp, "test")
        .unwrap();
    let _ = right;
    let used = relay.request_key("Presenter Again", Some(&code)).unwrap();
    let (asked, at) = wait_for(
        at,
        "the reused one",
        &|e| matches!(e, SiteEvent::KeyRequested { client, .. } if client == "Presenter Again"),
    );
    let SiteEvent::KeyRequested {
        id: ku, code_ok, ..
    } = asked.event
    else {
        unreachable!()
    };
    assert!(!code_ok, "a used code is gone");
    site.deny_key_request(ku, "admin", &hostapp, "test")
        .unwrap();
    let _ = used;
    let (fresh, _, left) = relay.pairing_code_left(Duration::from_secs(5)).unwrap();
    assert!(
        left > Duration::ZERO && left <= Duration::from_secs(600),
        "{left:?}"
    );
    let wrong = if fresh == "000000" {
        "111111"
    } else {
        "000000"
    };
    let tw = relay.request_key("Presenter Wrong", Some(wrong)).unwrap();
    // The relay is told the code was wrong at once (and it still waits for a person).
    let end = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        match relay.key_status(tw) {
            idn_open_protocol::trust::KeyStatus::Waiting { code_wrong: true } => break,
            idn_open_protocol::trust::KeyStatus::Waiting { .. } => {}
            other => panic!("answered already: {other:?}"),
        }
        assert!(
            std::time::Instant::now() < end,
            "never told the code was wrong"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let (asked, at) = wait_for(
        at,
        "the wrong one",
        &|e| matches!(e, SiteEvent::KeyRequested { client, .. } if client == "Presenter Wrong"),
    );
    let SiteEvent::KeyRequested {
        id: kw, code_ok, ..
    } = asked.event
    else {
        unreachable!()
    };
    assert!(!code_ok, "a wrong code");
    // Its client asks again: the relay takes the first back, gone from the host's list
    // at once.
    relay.withdraw_key_request(tw).unwrap();
    let (_, at) = wait_for(
        at,
        "the wrong one taken back",
        &|e| matches!(e, SiteEvent::KeyRequestCancelled { id } if *id == kw),
    );
    assert!(site.key_requests().iter().all(|r| r.id != kw));
    assert!(relay.withdraw_key_request(tw).is_err(), "once");
    assert!(
        site.deny_key_request(kw, "admin", &hostapp, "test")
            .is_err()
    );
    // A code's life shortened (tests): the code now in use was made with the long
    // life, so it is used up first; the next lives 600 ms, then a new one comes.
    site.authority()
        .set_pairing_code_life(Duration::from_millis(600));
    let (cur, _) = relay.pairing_code(Duration::from_secs(5)).unwrap();
    relay.request_key("Presenter Burn", Some(&cur)).unwrap();
    let (asked, at) = wait_for(
        at,
        "the burning one",
        &|e| matches!(e, SiteEvent::KeyRequested { client, .. } if client == "Presenter Burn"),
    );
    let SiteEvent::KeyRequested { id: kb, .. } = asked.event else {
        unreachable!()
    };
    site.deny_key_request(kb, "admin", &hostapp, "test")
        .unwrap();
    let (c1, _) = relay.pairing_code(Duration::from_secs(5)).unwrap();
    std::thread::sleep(Duration::from_millis(900));
    let (c2, _) = relay.pairing_code(Duration::from_secs(5)).unwrap();
    assert_ne!(c1, c2, "a new code after its life");
    site.authority()
        .set_pairing_code_life(Duration::from_secs(600));
    // A pairing nobody answers ends: the relay is told (refused), not left waiting.
    site.authority()
        .set_key_request_life(Duration::from_millis(800));
    let t3 = relay.request_key("Forgotten", None).unwrap();
    let (asked, at) = wait_for(
        at,
        "the third",
        &|e| matches!(e, SiteEvent::KeyRequested { client, .. } if client == "Forgotten"),
    );
    let SiteEvent::KeyRequested { id: k3, .. } = asked.event else {
        unreachable!()
    };
    let (_, at) = wait_for(
        at,
        "key_request_cancelled",
        &|e| matches!(e, SiteEvent::KeyRequestCancelled { id } if *id == k3),
    );
    let end = std::time::Instant::now() + Duration::from_secs(10);
    let ended = loop {
        if let Some(g) = relay.key_answer(t3) {
            break g;
        }
        assert!(std::time::Instant::now() < end, "the relay was never told");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(
        !ended.approved && ended.error.contains("ended unanswered"),
        "{ended:?}"
    );
    site.authority()
        .set_key_request_life(Duration::from_secs(600));
    // The relay leaves: listed no more; the key it relayed still works.
    relay.tell_leaving().unwrap();
    let fp = rfp.clone();
    wait_for(
        at,
        "left",
        &|e| matches!(e, SiteEvent::DeviceLeft { fingerprint, .. } if *fingerprint == fp),
    );
    assert!(!site.device_health().iter().any(|d| d.fingerprint == rfp));
    assert!(site.verify_token(&grant.key, "hostapp").is_ok());
    drop(relay);
    drop(rdir);
    // A service on this machine joins its own site at once, no click (and again: as it
    // is).
    let odir = idn_common::testing::TempDir::new("idn-sm-host-own");
    let own = site
        .join_own_site(&odir, "Media library", DeviceRole::App)
        .expect("joined its own site");
    assert!(own.creds().is_some());
    assert!(
        site.authority()
            .devices()
            .iter()
            .any(|d| d.fingerprint == own.fingerprint() && !d.revoked)
    );
    drop(own);
    let again = site
        .join_own_site(&odir, "Media library", DeviceRole::App)
        .expect("still a member");
    assert!(again.creds().is_some());
    // A membership of another site in its folder (this site restored from another's
    // backup): set aside, joined here anew with the same
    // identity.
    let oauth = idn_common::testing::TempDir::new("idn-sm-host-other-auth");
    let other = idn_authority::Authority::open(idn_authority::AuthorityConfig {
        state_dir: oauth.to_path_buf(),
        passphrase: Some("other passphrase".into()),
    })
    .unwrap();
    let ods = other.discovery_server(0).unwrap();
    let xdir = idn_common::testing::TempDir::new("idn-sm-host-other");
    let x =
        idn_open_protocol::trust::Enrollment::start(idn_open_protocol::trust::EnrollmentConfig {
            discovery_server: format!("127.0.0.1:{}", ods.port()),
            state_dir: xdir.to_path_buf(),
            name: "Media library".into(),
            role: DeviceRole::App,
            passphrase: Some("other passphrase".into()),
        })
        .unwrap();
    idn_common::testing::wait_for("in the other site", Duration::from_secs(10), || {
        x.creds().is_some()
    });
    let (xfp, xsite) = (x.fingerprint(), x.ca_id().unwrap());
    assert_ne!(xsite, site.authority().site_id());
    drop(x);
    let moved = site
        .join_own_site(&xdir, "Media library", DeviceRole::App)
        .expect("joined this site anew");
    assert_eq!(moved.ca_id(), Some(site.authority().site_id()));
    assert_eq!(moved.fingerprint(), xfp, "the same identity");
    assert!(
        site.authority()
            .devices()
            .iter()
            .any(|d| d.fingerprint == xfp && !d.revoked)
    );
    assert!(xdir.join(format!("old-site-{xsite}/device.crt")).is_file());
    drop(moved);
    drop(ods);
    drop(xdir);
    drop(oauth);
    // An embedding application's media library on this machine: served with its own
    // membership; a show box of the site finds it and reads the catalog.
    let ldir = idn_common::testing::TempDir::new("idn-sm-host-lib");
    std::fs::create_dir_all(ldir.join("Media")).unwrap();
    std::fs::write(ldir.join("Media/Walk in.mp4"), b"walk-in loop").unwrap();
    let library = idn_library::server::LibraryServer::open(&ldir, "Media library").unwrap();
    let _serving = library.serve(again.clone()).expect("served");
    let sdir = idn_common::testing::TempDir::new("idn-sm-host-show");
    let show = site
        .join_own_site(&sdir, "Show box", DeviceRole::App)
        .unwrap();
    let lib = idn_library::Library::find(show, Duration::from_secs(20)).expect("the library found");
    assert_eq!(lib.host_name(), "Media library");
    let cat = lib.catalog().unwrap();
    let item = cat
        .items
        .iter()
        .find(|i| i.path == "Media/Walk in.mp4")
        .expect("listed");
    let got = sdir.join("got.mp4");
    lib.fetch(&item.id, &got, &mut |_, _| {}).unwrap();
    assert_eq!(std::fs::read(&got).unwrap(), b"walk-in loop");
    drop(lib);
    drop(_serving);
    drop(library);
    drop(again);
    drop((odir, ldir, sdir));
    // The audit: the approval and a token, with whom the host made them for.
    site.issue_token_from(
        "hostapp:ipad",
        &hostapp,
        &TokenAud {
            engine: "desk".into(),
            machine: None,
        },
        "read",
        Some(Duration::from_secs(60)),
    )
    .expect("a token");
    let audit = site.api.as_ref().unwrap().state.users.audit_log(50);
    for action in ["approve", "token (host)"] {
        let e = audit
            .iter()
            .find(|e| e["action"].as_str().is_some_and(|a| a.ends_with(action)))
            .unwrap_or_else(|| panic!("{action} audited: {audit:?}"));
        assert_eq!(
            (e["peer"].as_str(), e["client"].as_str()),
            (Some("192.168.1.20"), Some("Host web")),
            "{e}"
        );
    }
    // A token for the host program's own API (`app:hostapp`), checked by the host;
    // withdrawn with its user; another app's refused.
    let got = site
        .issue_token_from("hostapp:ann", &hostapp, &app, "control", None)
        .expect("an app token");
    let tok = got["token"].as_str().unwrap().to_owned();
    let c = site.verify_token(&tok, "hostapp").expect("valid");
    // A name of the host's own, with a control token: an operator, never an administrator.
    assert_eq!(c.role, crate::users::Role::Operator);
    assert_eq!(
        (c.sub.as_str(), c.engine.as_str()),
        ("hostapp:ann", "app:hostapp")
    );
    assert!(site.verify_token(&tok, "other").is_err());
    assert!(site.verify_token(&tok, "Bad Name").is_err());
    let desk = site
        .issue_token(
            "hostapp:ann",
            &TokenAud {
                engine: "desk".into(),
                machine: None,
            },
            "read",
            None,
        )
        .unwrap();
    assert!(
        site.verify_token(desk["token"].as_str().unwrap(), "hostapp")
            .is_err()
    );
    assert!(
        site.issue_token(
            "x",
            &TokenAud {
                engine: "app:".into(),
                machine: None
            },
            "read",
            None
        )
        .is_err()
    );
    // A booth's named API key for the host program, made through the handle: checked here, its
    // use noted (`last_used`), revoked.
    let made = site
        .run_from(
            "admin",
            &hostapp,
            &SiteCommand::ApiKey {
                name: "Booth Presenter".into(),
                aud: app.clone(),
                scope: "read".into(),
                days: None,
            },
        )
        .expect("an API key");
    let (key, key_id) = (
        made["key"].as_str().unwrap().to_owned(),
        made["id"].as_str().unwrap().to_owned(),
    );
    let c = site.verify_token(&key, "hostapp").expect("the key is good");
    assert!(c.key && c.sub == format!("key:{key_id}"), "{c:?}");
    let state = &site.api.as_ref().unwrap().state;
    let listed = state.api_keys();
    let k = listed.iter().find(|k| k["id"] == key_id.as_str()).unwrap();
    assert!(k["last_used"].as_u64().is_some(), "{k}");
    // A key's use noted again and again while keys are made: none is lost (a
    // report: a key made as another's use was written vanished from the list, 1 run
    // in 3).
    let used_id = key_id.clone();
    let st = site.api.as_ref().unwrap().state.clone();
    let noting = std::thread::spawn(move || {
        for _ in 0..300 {
            st.key_used(&used_id, "a machine");
        }
    });
    let mut made_ids = Vec::new();
    for i in 0..20 {
        let m = site
            .run_from(
                "admin",
                &hostapp,
                &SiteCommand::ApiKey {
                    name: format!("Browser {i}"),
                    aud: app.clone(),
                    scope: "read".into(),
                    days: Some(365),
                },
            )
            .expect("a key");
        made_ids.push(m["id"].as_str().unwrap().to_owned());
    }
    noting.join().unwrap();
    let listed = site.api_keys();
    for id in &made_ids {
        assert!(
            listed.iter().any(|k| &k.id == id),
            "key {id} lost from the list"
        );
    }
    for id in made_ids {
        site.run_from("admin", &hostapp, &SiteCommand::ApiKeyRevoke { id })
            .expect("each revoked");
    }
    // Renamed: the list shows the new name, trimmed, and the key still works; a blank or
    // too long name and a key not listed are refused, the name left as it was.
    let rename = |id: &str, name: &str| {
        site.run_from(
            "admin",
            &hostapp,
            &SiteCommand::ApiKeyRename {
                id: id.into(),
                name: name.into(),
            },
        )
    };
    rename(&key_id, "  Booth Left  ").expect("renamed");
    let name_of = || {
        site.api_keys()
            .into_iter()
            .find(|k| k.id == key_id)
            .map(|k| k.name)
    };
    assert_eq!(name_of().as_deref(), Some("Booth Left"));
    assert!(site.verify_token(&key, "hostapp").is_ok(), "still good");
    assert!(rename(&key_id, "   ").is_err());
    assert!(rename(&key_id, &"x".repeat(61)).is_err());
    assert!(rename("000000000000", "Booth Right").is_err());
    assert_eq!(name_of().as_deref(), Some("Booth Left"));
    site.run_from(
        "admin",
        &hostapp,
        &SiteCommand::ApiKeyRevoke { id: key_id.clone() },
    )
    .expect("revoked");
    assert!(site.verify_token(&key, "hostapp").is_err(), "a revoked key");
    // A revoked key keeps its name.
    let e = rename(&key_id, "Booth Right").unwrap_err();
    assert!(e.text.contains("revoked"), "{e}");
    // (A not-before a second later than its issue: tokens are stamped in seconds.)
    std::thread::sleep(Duration::from_millis(1100));
    site.withdraw_tokens("hostapp:ann").unwrap();
    assert!(site.verify_token(&tok, "hostapp").is_err(), "withdrawn");
}

fn tokens_by_role(site: &Handle) {
    use crate::typed::{SiteCommand, TokenAud};
    use idn_open_protocol::trust::token::{self, Expect, Scope};
    let ask = |engine: &str, scope: &str| SiteCommand::Token {
        aud: TokenAud {
            engine: engine.into(),
            machine: None,
        },
        scope: scope.into(),
        ttl_s: Some(600),
    };
    for (name, role) in [("viv", "viewer"), ("ollie", "operator")] {
        site.run(
            "admin",
            &SiteCommand::User {
                action: "set".into(),
                name: name.into(),
                role: Some(role.into()),
                password: Some("a-long-password".into()),
            },
        )
        .unwrap();
    }
    let a = site.authority();
    let (public, id) = (a.ca_public(), a.site_id());
    let check = |tok: &str, engine: &str| {
        token::verify(
            tok,
            &Expect {
                ca_public: &public,
                site: &id,
                engine,
                machine: "any-machine",
                now: idn_common::epoch::secs(),
            },
            &idn_open_protocol::trust::SiteOptions::default(),
        )
    };
    let got = site
        .run("viv", &ask("desk", "read"))
        .expect("a viewer reads");
    let c = check(got["token"].as_str().unwrap(), "desk").unwrap();
    assert_eq!(
        (c.sub.as_str(), c.scope, c.machine.as_str()),
        ("viv", Scope::Read, "*")
    );
    assert!(got["exp"].as_u64().unwrap() <= got["iat"].as_u64().unwrap() + 600);
    let e = site.run("viv", &ask("desk", "control")).unwrap_err();
    assert!(e.text.contains("viewer may not"), "{e}");
    assert!(site.run("ollie", &ask("switcher", "control")).is_ok());
    assert!(site.run("ollie", &ask("desk", "bus:aux:5")).is_ok());
    assert!(site.run("ollie", &ask("node", "read")).is_ok());
    assert!(
        site.run("ollie", &ask("node", "control")).is_err(),
        "the Node is the administrators'"
    );
    assert!(site.run("admin", &ask("node", "control")).is_ok());
    // Over 12 hours, an unknown engine or machine: refused.
    let long = SiteCommand::Token {
        aud: TokenAud {
            engine: "desk".into(),
            machine: None,
        },
        scope: "read".into(),
        ttl_s: Some(12 * 3600 + 1),
    };
    assert!(site.run("admin", &long).is_err());
    assert!(site.run("admin", &ask("mixer", "read")).is_err());
    let elsewhere = SiteCommand::Token {
        aud: TokenAud {
            engine: "desk".into(),
            machine: Some("not-a-machine".into()),
        },
        scope: "read".into(),
        ttl_s: None,
    };
    assert!(site.run("admin", &elsewhere).is_err());
    // The host's own user: no role, at most 12 hours.
    let aud = TokenAud {
        engine: "switcher".into(),
        machine: None,
    };
    let v = site
        .issue_token(
            "hostapp:alice",
            &aud,
            "control",
            Some(Duration::from_secs(60)),
        )
        .unwrap();
    assert_eq!(
        check(v["token"].as_str().unwrap(), "switcher").unwrap().sub,
        "hostapp:alice"
    );
    assert!(
        site.issue_token(
            "hostapp:alice",
            &aud,
            "control",
            Some(Duration::from_secs(43201))
        )
        .is_err()
    );
    // A user changed: their tokens withdrawn on every machine (a site option).
    let viv_nb = token::not_before(&a.options(), "fp", "viv");
    assert!(viv_nb.is_some(), "set when viv was made");
    site.run(
        "admin",
        &SiteCommand::User {
            action: "set".into(),
            name: "ollie".into(),
            role: Some("viewer".into()),
            password: None,
        },
    )
    .unwrap();
    let nb = token::not_before(&a.options(), "fp", "ollie").expect("ollie's not-before");
    assert!(nb + 5 >= idn_common::epoch::secs());
    // Viv's stays the one set when the account was made (tokens of an earlier "viv").
    assert_eq!(token::not_before(&a.options(), "fp", "viv"), viv_nb);
    // The audit: who asked, never the token.
    let p = site.api.as_ref().unwrap();
    let log = p.state.users.audit_log(50);
    let line = log
        .iter()
        .find(|l| l["action"] == "token" && l["user"] == "viv" && l["ok"] == false)
        .expect("the refused ask is in the audit");
    assert_eq!(line["detail"]["scope"], "control");
    assert!(
        log.iter()
            .any(|l| l["action"] == "token (host)" && l["user"] == "hostapp:alice")
    );
    assert!(!serde_json::to_string(&log).unwrap().contains("idn1."));
}

/// The shared API front (front.rs): the status as `state`, with a version that moves
/// and the long poll; its schema; an older sequence number skipped; a viewer's change
/// refused and audited as the command's.
fn shared_front(site: &Handle) {
    let st = site.api.as_ref().unwrap().state.clone();
    let ask = |st: &Arc<crate::State>,
               method: &str,
               path: &str,
               query: &str,
               user: &str,
               body: &str,
               extra: &[(&str, &str)]| {
        let sid = st.sessions.create_for(user);
        let mut headers: std::collections::HashMap<String, String> = [
            ("cookie".to_owned(), format!("idn_site={sid}")),
            ("x-idn-node".to_owned(), "1".to_owned()),
        ]
        .into();
        headers.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        let resp = st.serve(idn_web::Request {
            method: method.into(),
            path: path.into(),
            query: query.into(),
            headers,
            body: body.as_bytes().to_vec(),
            peer: std::net::IpAddr::from([127, 0, 0, 1]),
            tls: true,
        });
        let v: serde_json::Value = serde_json::from_slice(&resp.body).unwrap_or_default();
        (resp.status, v)
    };
    let (status, state) = ask(&st, "GET", "/api/v1/state", "", "admin", "", &[]);
    assert!(status.starts_with("200"), "{status}");
    assert_eq!(state["me"]["role"], "admin");
    assert!(state["site"]["ca"].is_string());
    let v = state["version"].as_u64().expect("a version");
    let (_, schema) = ask(&st, "GET", "/api/v1/state_schema", "", "admin", "", &[]);
    for k in ["version", "me", "site", "machines", "mqtt"] {
        assert!(schema["properties"][k].is_object(), "{k} in the schema");
    }
    // Not logged in: neither (401, the one "not logged in" status).
    let (status, no) = ask(&st, "GET", "/api/v1/state", "", "", "", &[]);
    assert!(status.starts_with("401"), "{status}");
    assert_eq!(no["error"], "not logged in");
    // The long poll: answered when the status changes (the site closed).
    let st2 = st.clone();
    let t = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        ask(&st2, "POST", "/api/v1/close", "", "admin", "{}", &[])
    });
    let at = std::time::Instant::now();
    let (_, later) = ask(
        &st,
        "GET",
        "/api/v1/state",
        &format!("after={v}"),
        "admin",
        "",
        &[],
    );
    assert!(later["version"].as_u64().unwrap() > v);
    assert!(at.elapsed() < Duration::from_secs(10));
    assert_eq!(t.join().unwrap().1["ok"], true);
    // Per-control sequence numbers: an older one isn't applied.
    fn seq(n: &str) -> [(&str, &str); 3] {
        [
            ("x-idn-client", "panel"),
            ("x-idn-control", "pairing"),
            ("x-idn-seq", n),
        ]
    }
    let body = r#"{"seconds": 60}"#;
    let (_, a) = ask(&st, "POST", "/api/v1/pairing", "", "admin", body, &seq("5"));
    assert_eq!(a["ok"], true);
    assert!(a["skipped"].is_null());
    let (_, b) = ask(&st, "POST", "/api/v1/pairing", "", "admin", body, &seq("4"));
    assert_eq!(b["skipped"], true);
    // A viewer: refused, in the audit under the command's name.
    let (status, no) = ask(&st, "POST", "/api/v1/close", "", "viv", "{}", &[]);
    assert!(status.starts_with("403"), "{status}");
    assert_eq!(no["error"], "a viewer may not do this");
    assert!(
        st.users
            .audit_log(20)
            .iter()
            .any(|l| { l["action"] == "close" && l["user"] == "viv" && l["ok"] == false })
    );
}

/// `GET /api/v1/voice` (§SM.12) on the LAN API: a signed-in user or a valid token for
/// Voice; not a token for the API or another engine, nor a withdrawn one. Voice runs with
/// `IDN_VOICE_HTTPS=off` here: on, no `https`, its addresses a list.
fn voice_where(site: &Handle) {
    use crate::typed::{SiteCommand, TokenAud};
    let st = site.api.as_ref().unwrap().state.clone();
    let get = |user: Option<&str>, bearer: Option<&str>| {
        let mut headers = std::collections::HashMap::new();
        if let Some(u) = user {
            let sid = st.sessions.create_for(u);
            headers.insert("cookie".to_owned(), format!("idn_site={sid}"));
        }
        if let Some(b) = bearer {
            headers.insert("authorization".to_owned(), format!("Bearer {b}"));
        }
        headers.insert("host".to_owned(), "10.0.0.5:29202".to_owned());
        let resp = st.serve(idn_web::Request {
            method: "GET".into(),
            path: "/api/v1/voice".into(),
            query: "".into(),
            headers,
            body: Vec::new(),
            peer: std::net::IpAddr::from([127, 0, 0, 1]),
            tls: true,
        });
        let v: serde_json::Value = serde_json::from_slice(&resp.body).unwrap_or_default();
        (resp.status, v)
    };
    let token = |engine: &str| {
        let ask = SiteCommand::Token {
            aud: TokenAud {
                engine: engine.into(),
                machine: None,
            },
            scope: "read".into(),
            ttl_s: Some(600),
        };
        site.run("viv", &ask).unwrap()["token"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let (status, v) = get(Some("viv"), None);
    assert!(status.starts_with("200"), "{status}");
    assert_eq!(v["enabled"], true, "{v}");
    assert!(v.get("https").is_none() && v["urls"].is_array(), "{v}");
    let (status, _) = get(None, None);
    assert!(status.starts_with("401"), "{status}");
    let voice = token(crate::tokens::VOICE_APP);
    let (status, v) = get(None, Some(&voice));
    assert!(status.starts_with("200"), "{status}");
    assert_eq!(v["enabled"], true, "{v}");
    for other in [token(crate::tokens::SITE_API), token("desk")] {
        let (status, _) = get(None, Some(&other));
        assert!(status.starts_with("401"), "another audience: {status}");
    }
    // A token for a named machine isn't issued for Voice.
    let named = SiteCommand::Token {
        aud: TokenAud {
            engine: crate::tokens::VOICE_APP.into(),
            machine: Some("ab12".into()),
        },
        scope: "read".into(),
        ttl_s: None,
    };
    assert!(site.run("viv", &named).is_err());
    site.withdraw_tokens("viv").unwrap();
    let (status, _) = get(None, Some(&voice));
    assert!(status.starts_with("401"), "withdrawn: {status}");
}

/// One HTTP/1.1 request to the link component's HTTP port: its status and JSON body.
fn link_http(
    at: std::net::SocketAddr,
    method: &str,
    path: &str,
    bearer: Option<&str>,
    body: &str,
) -> (u16, serde_json::Value) {
    use std::io::{Read, Write};
    let mut s = std::net::TcpStream::connect(at).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let auth = bearer.map_or(String::new(), |b| format!("Authorization: Bearer {b}\r\n"));
    write!(
        s,
        "{method} {path} HTTP/1.1\r\nHost: {at}\r\n{auth}Content-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut out = Vec::new();
    let _ = s.read_to_end(&mut out);
    let text = String::from_utf8_lossy(&out);
    let status = text
        .split(' ')
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    let body = text.split_once("\r\n\r\n").map_or("", |(_, b)| b);
    (status, serde_json::from_str(body).unwrap_or_default())
}

/// The metrics are said to be off only once the token's file is gone; while it can't be
/// removed, that is the answer.
#[test]
fn metrics_not_turned_off_are_said_so() {
    use crate::typed::SiteCommand;
    let (dir, site) = with_link("idn-sm-metrics-off");
    let metrics = |action: &str| {
        let action = action.to_owned();
        site.run("admin", &SiteCommand::MetricsToken { action })
    };
    metrics("new").unwrap();
    let path = dir.join("metrics-token");
    assert!(path.is_file());
    metrics("off").unwrap();
    assert!(!path.exists());
    metrics("off").expect("off already");
    // (A folder in its place: no file to remove, whoever runs the test.)
    std::fs::create_dir(&path).unwrap();
    let e = metrics("off").unwrap_err();
    assert!(e.text.contains("can't be removed"), "{e}");
}

/// A piece of an update's package is given for its token in the `Authorization` header only:
/// one in the address opens nothing.
#[test]
fn a_releases_piece_takes_its_token_in_a_header() {
    let (_dir, site) = with_link("idn-sm-piece-token");
    let state = site.state_of_tests();
    let token = state.updates.new_token("example-player", "1.0.0");
    let ask = |query: String, bearer: Option<&str>| {
        let r = crate::web::Request {
            method: "GET".into(),
            path: "/release/example-player/1.0.0/linux-x86_64".into(),
            query,
            headers: bearer
                .map(|t| ("authorization".to_owned(), format!("Bearer {t}")))
                .into_iter()
                .collect(),
            body: Vec::new(),
            peer: std::net::IpAddr::from([192, 0, 2, 7]),
            tls: true,
        };
        let a = state.serve(r);
        assert!(!String::from_utf8_lossy(&a.body).contains(&token));
        a.status.to_string()
    };
    let at = "offset=0&len=10";
    // (The right token: then whether the release is here.)
    assert!(ask(at.into(), Some(&token)).starts_with("404"));
    assert!(ask(format!("{at}&token={token}"), None).starts_with("403"));
    assert!(ask(at.into(), Some("another")).starts_with("403"));
    assert!(ask(at.into(), None).starts_with("403"));
}

/// A named key's last use is listed at once, and written with the next change of the keys or
/// at the stop, not at each use.
#[test]
fn a_keys_last_use_is_written_now_and_then() {
    use crate::typed::{SiteCommand, TokenAud};
    let (dir, site) = with_link("idn-sm-key-uses");
    let made = site
        .run(
            "admin",
            &SiteCommand::ApiKey {
                name: "Stream buttons".into(),
                aud: TokenAud {
                    engine: "app:hostapp".into(),
                    machine: None,
                },
                scope: "read".into(),
                days: None,
            },
        )
        .expect("a key");
    let id = made["id"].as_str().unwrap().to_owned();
    let on_disk = || {
        let b = std::fs::read(dir.join("api_keys.json")).unwrap();
        let list: serde_json::Value = serde_json::from_slice(&b).unwrap();
        list[0]["last_machine"].as_str().map(str::to_owned)
    };
    let state = site.state_of_tests();
    let listed = || state.api_keys()[0]["last_machine"].clone();
    state.key_used(&id, "Booth");
    assert_eq!(listed(), "Booth");
    assert_eq!(on_disk(), None, "not written at the use");
    state.save_key_uses(false);
    assert_eq!(on_disk(), None, "nor soon after");
    site.run(
        "admin",
        &SiteCommand::ApiKeyRename {
            id: id.clone(),
            name: "Buttons".into(),
        },
    )
    .expect("renamed");
    assert_eq!(on_disk().as_deref(), Some("Booth"), "with the next change");
    state.key_used(&id, "Stage");
    assert_eq!(listed(), "Stage");
    assert_eq!(on_disk().as_deref(), Some("Booth"));
    drop(state);
    site.stop();
    assert_eq!(on_disk().as_deref(), Some("Stage"), "at the stop");
}

/// The link component's `GET /api/voice` (any caller of its API, or a valid token for
/// Voice) and `POST /api/token` (a site user's access token for the API: engine tokens
/// as their role, at most the token's, allows; not the API key, a named key or a host's
/// own user), audited.
#[test]
fn where_voice_is_and_engine_tokens_on_the_link_side() {
    use crate::typed::TokenAud;
    use crate::users::Role;
    let (_dir, site) = with_link("idn-sm-link-voice");
    let link = site.link().unwrap();
    let at = site.link_http().expect("its HTTP port");
    let key = "test-key-0123456789abcdef0123456789";
    link.set_user("sam", "password-one", Some(Role::Operator))
        .unwrap();
    let issue = |user: &str, engine: &str, scope: &str| {
        let aud = TokenAud {
            engine: engine.into(),
            machine: None,
        };
        site.issue_token(user, &aud, scope, Some(Duration::from_secs(600)))
            .unwrap()["token"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let voice = |bearer: Option<&str>| link_http(at, "GET", "/api/voice", bearer, "");
    // Where Voice is (off here): any caller of the API, or a token for Voice.
    assert_eq!(voice(None).0, 401);
    let (status, v) = voice(Some(key));
    assert_eq!((status, v), (200, serde_json::json!({"enabled": false})));
    // (App data's routes are an application's endpoint's: here the handle has the calls.)
    let (status, v) = link_http(at, "GET", "/api/voice/sessions", Some(key), "");
    assert_eq!((status, &v["code"]), (409, &"unsupported".into()));
    let api_read = issue("sam", crate::tokens::SITE_API, "read");
    assert_eq!(voice(Some(&api_read)).0, 200);
    let sam_voice = issue("sam", crate::tokens::VOICE_APP, "read");
    assert_eq!(voice(Some(&sam_voice)).0, 200);
    assert_eq!(
        voice(Some(&issue(
            "phone:alice",
            crate::tokens::VOICE_APP,
            "read"
        )))
        .0,
        200,
        "a name the host issued it for"
    );
    assert_eq!(voice(Some(&issue("sam", "desk", "read"))).0, 401);
    // Engine tokens.
    let token =
        |bearer: Option<&str>, body: &str| link_http(at, "POST", "/api/token", bearer, body);
    let ask_voice = r#"{"aud": {"engine": "app:voice"}, "scope": "read"}"#;
    assert_eq!(token(None, ask_voice).0, 401);
    assert_eq!(
        token(Some(key), ask_voice).0,
        403,
        "the API key is no person"
    );
    let host_user = issue("hostapp:x", crate::tokens::SITE_API, "control");
    assert_eq!(token(Some(&host_user), ask_voice).0, 403, "no site user");
    // A name the host issued a control token for is an operator, never an administrator
    // (the one rule, as in Voice).
    assert_eq!(
        link_http(at, "GET", "/api/remote-access", Some(&host_user), "").0,
        403
    );
    assert_eq!(
        link_http(at, "GET", "/api/reach", Some(&host_user), "").0,
        200
    );
    assert_eq!(
        token(Some(&sam_voice), ask_voice).0,
        401,
        "not a token for the API"
    );
    let (status, got) = token(Some(&api_read), ask_voice);
    assert_eq!(status, 200, "{got}");
    assert_eq!(got["aud"]["engine"], crate::tokens::VOICE_APP);
    let made = got["token"].as_str().unwrap();
    assert!(crate::voice::voice_token_ok(
        site.authority(),
        link.site_users(),
        made
    ));
    // Her role at most her token's: a read token gets a viewer's.
    let ask_desk = r#"{"aud": {"engine": "desk"}, "scope": "control"}"#;
    assert_eq!(token(Some(&api_read), ask_desk).0, 403);
    let api_control = issue("sam", crate::tokens::SITE_API, "control");
    assert_eq!(token(Some(&api_control), ask_desk).0, 200);
    let ask_node = r#"{"aud": {"engine": "node"}, "scope": "control"}"#;
    assert_eq!(
        token(Some(&api_control), ask_node).0,
        403,
        "the administrators'"
    );
    let (status, got) = token(Some(&api_control), "not json");
    assert_eq!(status, 400);
    assert!(got.to_string().contains("bad JSON"), "{got}");
    // An operator keeps their role in Voice with a control token for it.
    let ask_voice_control = r#"{"aud": {"engine": "app:voice"}, "scope": "control"}"#;
    assert_eq!(token(Some(&api_control), ask_voice_control).0, 200);
    // No token for this API from a token (it would renew itself for ever).
    for scope in ["read", "control"] {
        let ask = format!(r#"{{"aud": {{"engine": "app:site-manager"}}, "scope": "{scope}"}}"#);
        let (status, got) = token(Some(api_control.as_str()), ask.as_str());
        assert_eq!(status, 403, "{got}");
    }
    // A new token ends no later than the one presented.
    let aud = TokenAud {
        engine: crate::tokens::SITE_API.into(),
        machine: None,
    };
    let short = site
        .issue_token("sam", &aud, "read", Some(Duration::from_secs(120)))
        .unwrap();
    let (status, got) = token(Some(short["token"].as_str().unwrap()), ask_voice);
    assert_eq!(status, 200, "{got}");
    assert!(
        got["exp"].as_u64().unwrap() <= short["exp"].as_u64().unwrap(),
        "{got} outlives {short}"
    );
    let log = site.api.as_ref().unwrap().state.users.audit_log(50);
    assert!(
        log.iter()
            .any(|l| l["action"] == "token" && l["user"] == "sam" && l["ok"] == true),
        "{log:?}"
    );
    assert!(
        log.iter()
            .any(|l| l["action"] == "token" && l["user"] == "sam" && l["ok"] == false)
    );
    assert!(!serde_json::to_string(&log).unwrap().contains("idn1."));
    // Withdrawn: no longer.
    site.withdraw_tokens("sam").unwrap();
    assert_eq!(voice(Some(&sam_voice)).0, 401);
    site.stop();
}

/// A TLS connection to the API on `port` (its self-signed certificate taken).
fn tls(port: u16) -> rustls::StreamOwned<rustls::ClientConnection, std::net::TcpStream> {
    let cfg = Arc::new(idn_web::httpc::client_config(true).unwrap());
    let conn = rustls::ClientConnection::new(cfg, "localhost".try_into().unwrap()).unwrap();
    let s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    rustls::StreamOwned::new(conn, s)
}

/// A push channel's client socket.
type Ws =
    tungstenite::WebSocket<rustls::StreamOwned<rustls::ClientConnection, std::net::TcpStream>>;

/// The push channel: refused without a session; logged in, the status at once, a
/// command answered through the role checks, the audit when asked for. Another,
/// returned open.
fn events_channel(port: u16) -> Ws {
    use std::io::{Read, Write};
    use tungstenite::client::IntoClientRequest;
    let url = format!("wss://localhost:{port}/api/v1/events");
    assert!(
        tungstenite::client(url.as_str(), tls(port)).is_err(),
        "no session: refused"
    );
    // Logged in (the site password).
    let body = r#"{"password":"a-long-site-password"}"#;
    let mut s = tls(port);
    write!(
        s,
        "POST /api/v1/login HTTP/1.1\r\nHost: localhost:{port}\r\nX-IDN-Node: 1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut answer = String::new();
    let _ = s.read_to_string(&mut answer);
    let cookie = answer
        .lines()
        .find_map(|l| l.strip_prefix("Set-Cookie: "))
        .and_then(|c| c.split(';').next())
        .expect("a session cookie")
        .to_owned();
    let mut req = url.into_client_request().unwrap();
    req.headers_mut().insert("Cookie", cookie.parse().unwrap());
    let (mut ws, _) = tungstenite::client(req, tls(port)).expect("it upgrades");
    let read = |ws: &mut tungstenite::WebSocket<_>, want: &str| -> serde_json::Value {
        let end = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            assert!(std::time::Instant::now() < end, "no {want} message");
            if let Ok(tungstenite::Message::Text(t)) = ws.read() {
                let v: serde_json::Value = serde_json::from_str(t.as_str()).unwrap();
                if v["type"] == want {
                    return v;
                }
            }
        }
    };
    // The status as a state (the shared front's push channel), with its version.
    let st = read(&mut ws, "state");
    assert!(st["state"]["machines"].is_array());
    assert!(st["version"].as_u64().is_some_and(|v| v > 0), "{st}");
    // What this user may change, as the status says it.
    let caps = &st["state"]["me"]["capabilities"];
    assert!(
        caps.as_array()
            .is_some_and(|c| c.iter().any(|p| p == "route_cell")),
        "{caps}"
    );
    ws.send(tungstenite::Message::text(
        r#"{"id": 1, "cmd": "pairing", "body": {"seconds": "60"}}"#,
    ))
    .unwrap();
    let r = read(&mut ws, "reply");
    assert_eq!(
        (r["id"].as_u64(), r["ok"].as_bool()),
        (Some(1), Some(true)),
        "{r}"
    );
    ws.send(tungstenite::Message::text(
        r#"{"subscribe": ["audit", "matrix"]}"#,
    ))
    .unwrap();
    let m = read(&mut ws, "matrix");
    assert!(
        m["matrix"]["receivers"].is_array() && m["matrix"]["read_only"] == false,
        "{m}"
    );
    // The audit's lines as they are written, from the subscription on.
    ws.send(tungstenite::Message::text(
        r#"{"id": 2, "cmd": "pairing", "body": {"seconds": "60"}}"#,
    ))
    .unwrap();
    let a = read(&mut ws, "audit");
    assert!(a.to_string().contains(r#""action":"pairing""#), "{a}");
    let _ = ws.close(None);
    let mut req = format!("wss://localhost:{port}/api/v1/events")
        .into_client_request()
        .unwrap();
    req.headers_mut().insert("Cookie", cookie.parse().unwrap());
    tungstenite::client(req, tls(port)).expect("it upgrades").0
}

/// With the link component, the site has one audit (§SM.3.3): the store's `audit` table.
/// The API's changes and the link's own records land there, `/api/v1/audit`'s list
/// (`Users::audit_log`) and the link's (`audit_log`, `/api/audit`) read the same records,
/// and no `audit.jsonl` is written.
#[test]
fn one_audit_with_the_link_component() {
    let dir = idn_common::testing::TempDir::new("idn-sm-one-audit");
    let site = start(
        Config {
            discovery_port: idn_common::testing::test_port(),
            api_port: Some(0),
            announce: false,
            link: Some(LinkComponent {
                http: "127.0.0.1:0".parse().unwrap(),
                api_key: "test-key-0123456789abcdef0123456789".into(),
                server: crate::link::server::Config::default(),
            }),
            ..Config::new(dir.to_path_buf())
        },
        |_| {},
    )
    .expect("it starts");
    let link = site.link().expect("the link component runs");
    site.run(
        "admin",
        &crate::typed::SiteCommand::Pairing { seconds: Some(60) },
    )
    .unwrap();
    link.audit(
        "dispatch",
        "batch-1",
        "chat",
        serde_json::json!({"text": "hello", "token": "t"}),
    );
    let media = site.api.as_ref().unwrap().state.users.audit_log(50);
    let linked = link.audit_log(0, 50).unwrap();
    assert_eq!(media.len(), linked.len(), "{media:?}");
    assert_eq!(media[0]["action"], "chat");
    assert_eq!(media[0]["machine"], "batch-1");
    assert_eq!(media[0]["detail"]["token"], "…", "redacted as the API's");
    assert!(media[0]["time_ms"].as_i64().is_some() && media[0]["at"].as_u64().is_some());
    assert!(
        media.iter().any(|e| e["action"] == "pairing"
            || e["action"]
                .as_str()
                .is_some_and(|a| a.ends_with("/pairing"))),
        "{media:?}"
    );
    for (m, (seq, l)) in media.iter().zip(&linked) {
        assert_eq!(m["seq"].as_u64(), Some(*seq));
        assert_eq!(m["action"], l["action"]);
    }
    assert!(!dir.join(crate::users::AUDIT_FILE).exists());
    site.stop();
}

/// A link that can't start (its UDP port taken) takes nothing with it: the site's MQTT runs
/// with the API, and the audit, the update manager's lines too, goes into the store's table.
#[test]
fn a_link_that_fails_to_start_leaves_mqtt_and_the_audit() {
    let taken = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let dir = idn_common::testing::TempDir::new("idn-sm-link-failed");
    let site = start(
        Config {
            discovery_port: idn_common::testing::test_port(),
            api_port: Some(0),
            announce: false,
            link: Some(LinkComponent {
                http: "127.0.0.1:0".parse().unwrap(),
                api_key: "test-key-0123456789abcdef0123456789".into(),
                server: crate::link::server::Config {
                    door: crate::link::server::Door::Own(taken.local_addr().unwrap()),
                    ..Default::default()
                },
            }),
            ..Config::new(dir.to_path_buf())
        },
        |_| {},
    )
    .expect("the site starts without its link");
    assert!(site.link_error().is_some() && site.link().is_none());
    use crate::typed::SiteCommand;
    let mqtt = SiteCommand::Mqtt {
        on: Some(false),
        listen: None,
    };
    site.run("admin", &mqtt).expect("the broker is there");
    let state = site.state_of_tests();
    state.updates.set_release_keys(&[], "admin").unwrap();
    let audit = state.users.audit_log(50);
    for action in ["mqtt", "release.keys"] {
        let line = audit.iter().find(|e| {
            e["action"]
                .as_str()
                .is_some_and(|a| a.rsplit('/').next() == Some(action))
        });
        let line = line.unwrap_or_else(|| panic!("{action} is audited: {audit:?}"));
        assert!(line["seq"].as_u64().is_some(), "in the table: {line}");
    }
    assert!(!dir.join(crate::users::AUDIT_FILE).exists());
    drop(state);
    site.stop();
}

/// A Site Manager with the link component and the LAN API, for the tests below.
fn with_link(name: &str) -> (idn_common::testing::TempDir, Handle) {
    let dir = idn_common::testing::TempDir::new(name);
    let site = start(
        Config {
            discovery_port: idn_common::testing::test_port(),
            api_port: Some(0),
            announce: false,
            link: Some(LinkComponent {
                http: "127.0.0.1:0".parse().unwrap(),
                api_key: "test-key-0123456789abcdef0123456789".into(),
                server: crate::link::server::Config::default(),
            }),
            ..Config::new(dir.to_path_buf())
        },
        |_| {},
    )
    .expect("it starts");
    (dir, site)
}

/// A Site Manager's settings on the folder `dir`, with its link component's store named by
/// `at`.
fn on_folder(dir: &std::path::Path, at: Option<idn_store::Backend>) -> Config {
    Config {
        discovery_port: idn_common::testing::test_port(),
        announce: false,
        link: Some(LinkComponent {
            http: "127.0.0.1:0".parse().unwrap(),
            api_key: "test-key-0123456789abcdef0123456789".into(),
            server: crate::link::server::Config {
                store: crate::link::server::StoreAt {
                    at,
                    ..Default::default()
                },
                ..Default::default()
            },
        }),
        ..Config::new(dir.to_path_buf())
    }
}

/// The store the program names is the site's: one a full Site Manager can't keep its state
/// in is refused by its name, not passed over.
#[test]
fn the_store_the_program_names_is_used() {
    let d = idn_common::testing::TempDir::new("idn-sm-store-named");
    let (dir, other) = (d.join("site"), d.join("other.redb"));
    let at = Some(idn_store::Backend::Redb(other.clone()));
    let e = start(on_folder(&dir, at), |_| {}).err().expect("refused");
    assert!(e.to_string().contains("store.at"), "{e}");
    assert!(!dir.exists() && !other.exists(), "nothing made");
    let own = Some(idn_store::Backend::Redb(dir.join("site.redb")));
    let site = start(on_folder(&dir, own), |_| {}).unwrap();
    site.stop();
    assert!(dir.join("site.redb").is_file());
}

/// A start that must find its site makes none in an empty folder; a new site is said to be
/// one, and one that lost its store isn't started as a site nobody was ever revoked from.
#[test]
fn a_site_that_is_not_there_is_not_made_anew() {
    let d = idn_common::testing::TempDir::new("idn-sm-existing");
    let dir = d.join("site");
    let e = start_existing(on_folder(&dir, None), |_| {})
        .err()
        .expect("refused");
    assert_eq!(
        idn_common::code::code_of(&e),
        idn_common::code::Code::NoSite
    );
    assert!(!dir.exists(), "nothing made");
    let site = start(on_folder(&dir, None), |_| {}).unwrap();
    assert!(site.new_site());
    site.stop();
    let site = start_existing(on_folder(&dir, None), |_| {}).unwrap();
    assert!(!site.new_site());
    site.stop();
    // Its stop doesn't make the file anew when it is gone.
    let site = start(on_folder(&dir, None), |_| {}).unwrap();
    let (file, aside) = (dir.join("site.redb"), d.join("aside.redb"));
    #[cfg(unix)]
    std::fs::rename(&file, &aside).unwrap();
    site.stop();
    #[cfg(unix)]
    {
        assert!(!file.exists());
        let e = start(on_folder(&dir, None), |_| {}).err().expect("refused");
        assert!(e.to_string().contains("store is missing"), "{e}");
        assert!(!file.exists());
        let until = std::time::Instant::now() + Duration::from_secs(60);
        super::handle::wait_closed(&aside, until, None);
        std::fs::rename(&aside, &file).unwrap();
        start(on_folder(&dir, None), |_| {}).unwrap().stop();
    }
    #[cfg(not(unix))]
    let _ = (file, aside);
}

/// What waited for the store before a restore isn't written into the restored site, and the
/// folder of a restore cut off partway isn't started.
#[test]
fn a_restore_leaves_nothing_of_before() {
    let d = idn_common::testing::TempDir::new("idn-sm-restore-late");
    let dir = d.join("site");
    start(on_folder(&dir, None), |_| {}).unwrap().stop();
    let late = dir.join(crate::journal::LATE_FILE);
    std::fs::write(&late, b"[]").unwrap();
    let mut restored = on_folder(&dir, None);
    restored.restored = true;
    start(restored, |_| {}).unwrap().stop();
    assert!(!late.exists());
    assert_eq!(crate::restores::pending_renewal(&dir).unwrap(), None);
    crate::restore_begins(&dir, "").unwrap();
    let e = start(on_folder(&dir, None), |_| {}).err().expect("refused");
    assert!(e.to_string().contains("run the restore again"), "{e}");
}

/// One event log (E8): an event the LAN side tells (site monitoring, the authority) and
/// one the link tells are in the same journal, read the same by the link's `/api/events`,
/// the host's typed events and the LAN API's recent list, under the same numbers.
#[test]
fn one_event_log_with_the_link_component() {
    let (_dir, site) = with_link("idn-sm-one-journal");
    let link = site.link().expect("the link component runs");
    let lan = site.api.as_ref().unwrap().state.watch.events.clone();
    let from = lan.last();
    lan.emit(
        "probe_lan",
        "warning",
        "told on the LAN side",
        serde_json::json!({"machine": "Stage PC", "id": 9}),
    );
    link.journal(serde_json::json!({"event": "probe_link", "fingerprint": "ab12"}));
    // (Only the probes: the site may tell events of its own meanwhile.)
    let probe =
        |e: &serde_json::Value| e["event"].as_str().is_some_and(|n| n.starts_with("probe_"));
    // The link's reader.
    let linked: Vec<_> = link
        .journal_after(from, 100)
        .unwrap()
        .into_iter()
        .filter(|e| probe(e))
        .collect();
    let names: Vec<_> = linked.iter().map(|e| e["event"].clone()).collect();
    assert_eq!(names, ["probe_lan", "probe_link"], "{linked:?}");
    assert_eq!(linked[0]["ref"], 9, "an event's own id is its ref");
    assert_eq!(
        linked[1]["type"], "event",
        "the link's events are typed too"
    );
    // The host's typed reader: the same events, the same numbers.
    let hosted = site.events(from);
    assert!(!hosted.missed);
    let typed: Vec<_> = hosted
        .events
        .iter()
        .filter(|e| matches!(&e.event, SiteEvent::Other { name, .. } if name.starts_with("probe_")))
        .collect();
    let seqs: Vec<u64> = typed.iter().map(|e| e.seq).collect();
    let ns: Vec<u64> = linked.iter().filter_map(|e| e["n"].as_u64()).collect();
    assert_eq!(seqs, ns);
    assert_eq!(typed[0].level, "warning");
    // The LAN API's recent list (`GET /api/v1/events/recent`), newest first.
    let recent: Vec<_> = lan.newest(50).into_iter().filter(|e| probe(e)).collect();
    assert_eq!(recent[0]["id"], linked[1]["id"]);
    assert_eq!(recent[1]["id"], linked[0]["id"]);
    site.stop();
}

/// A user changed on the link's API (`/api/users`): no role keeps theirs (a password
/// reset doesn't demote), a new user is a viewer, and their `/api/v1` sessions end on a
/// change and on removal, as a change on the LAN API ends them.
#[test]
fn a_user_changed_on_the_link_side() {
    use crate::users::Role;
    let (_dir, site) = with_link("idn-sm-link-users");
    let link = site.link().unwrap();
    let state = &site.api.as_ref().unwrap().state;
    link.set_user("sam", "password-one", Some(Role::Operator))
        .unwrap();
    let s = state.sessions.create_for("sam");
    link.set_user("sam", "password-two", None).unwrap();
    assert_eq!(
        link.verify_user("sam", "password-two"),
        Some(Role::Operator),
        "a reset keeps the role"
    );
    assert!(!state.sessions.valid(Some(&s)), "the LAN session ended");
    let s = state.sessions.create_for("sam");
    assert!(link.remove_user("sam").unwrap());
    assert!(!state.sessions.valid(Some(&s)), "ended on removal too");
    link.set_user("viv", "password-three", None).unwrap();
    assert_eq!(
        link.verify_user("viv", "password-three"),
        Some(Role::Viewer)
    );
    site.stop();
}

/// A site user made under a name a host issued tokens for earlier: those tokens are
/// withdrawn (they would sign in as the new user, with the new user's role); the new
/// user's own first token, issued at once, holds.
#[test]
fn a_new_user_withdraws_earlier_tokens_under_the_name() {
    use crate::typed::TokenAud;
    use crate::users::Role;
    let (_dir, site) = with_link("idn-sm-link-new-user");
    let link = site.link().unwrap();
    let aud = TokenAud {
        engine: crate::tokens::VOICE_APP.into(),
        machine: None,
    };
    let issue = || {
        site.issue_token("pat", &aud, "control", Some(Duration::from_secs(600)))
            .unwrap()
    };
    let old = issue();
    let ok = |t: &serde_json::Value| {
        crate::voice::voice_token_ok(
            site.authority(),
            link.site_users(),
            t["token"].as_str().unwrap(),
        )
    };
    assert!(ok(&old), "a host's name");
    // (Its second over: a token of an earlier second.)
    while idn_common::epoch::secs() <= old["iat"].as_u64().unwrap() {
        std::thread::sleep(Duration::from_millis(50));
    }
    link.set_user("pat", "password-pat-1", Some(Role::Admin))
        .unwrap();
    assert!(!ok(&old), "withdrawn when the user was made");
    assert!(ok(&issue()), "a token made after holds");
    site.stop();
}

/// The name of its log lines: its own setting with the link component or without, else the
/// link component's.
#[test]
fn its_log_name_needs_no_link_component() {
    let named = |own: Option<&str>, link: Option<&str>| {
        Config {
            discovery_port: 0,
            announce: false,
            log_name: own.map(str::to_owned),
            link: link.map(|n| LinkComponent {
                http: ([127, 0, 0, 1], 0).into(),
                api_key: String::new(),
                server: crate::link::server::Config {
                    log_name: Some(n.to_owned()),
                    ..Default::default()
                },
            }),
            ..Config::new(std::path::PathBuf::new())
        }
        .log_name()
    };
    assert_eq!(named(None, None), None);
    assert_eq!(named(Some("acme"), None).as_deref(), Some("acme"));
    assert_eq!(named(None, Some("link")).as_deref(), Some("link"));
    assert_eq!(named(Some("acme"), Some("link")).as_deref(), Some("acme"));
}

/// Without the LAN API (a host embedding the Site Manager): a host's tokens are issued
/// and withdrawn all the same; a name of Voice's own principals, a key's or the API
/// key's is refused at issue.
#[test]
fn host_tokens_without_the_lan_api() {
    use crate::typed::TokenAud;
    let dir = idn_common::testing::TempDir::new("idn-sm-host-no-api");
    let none = idn_common::testing::TempDir::new("idn-sm-host-no-api-users");
    let site = start(
        Config {
            discovery_port: idn_common::testing::test_port(),
            announce: false,
            ..Config::new(dir.to_path_buf())
        },
        |_| {},
    )
    .expect("it starts");
    assert!(site.api.is_none());
    let aud = TokenAud {
        engine: crate::tokens::VOICE_APP.into(),
        machine: None,
    };
    let tok = site
        .issue_token("phone:alice", &aud, "read", Some(Duration::from_secs(600)))
        .unwrap()["token"]
        .as_str()
        .unwrap()
        .to_owned();
    let users = crate::users::Users::new(&none, None);
    assert!(crate::voice::voice_token_ok(site.authority(), &users, &tok));
    site.withdraw_tokens("phone:alice").unwrap();
    // A token issued at once after the withdrawal holds (the withdrawn one still doesn't).
    let again = site
        .issue_token("phone:alice", &aud, "read", Some(Duration::from_secs(600)))
        .unwrap()["token"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(crate::voice::voice_token_ok(
        site.authority(),
        &users,
        &again
    ));
    assert!(!crate::voice::voice_token_ok(
        site.authority(),
        &users,
        &tok
    ));
    for bad in [
        "handset:7",
        "driver:D1",
        "Ann (guest)",
        "key:ab12",
        "key:link",
        "",
    ] {
        assert!(
            site.issue_token(bad, &aud, "read", None).is_err(),
            "{bad:?}"
        );
    }
    assert!(site.voice_info().is_none(), "Voice off");
    assert_eq!(
        site.set_voice_features(Some(true), None, None, "ann")
            .unwrap_err()
            .code,
        crate::Code::NotRunning
    );
    let off = [
        site.send_data(&["person:ann".into()], "t", "p").err(),
        site.answer_data(1, "ok", None).err(),
        site.voice_sessions().err(),
    ];
    for e in off {
        assert_eq!(e.unwrap().code, crate::Code::NotRunning);
    }
    site.stop();
}

/// A machine enrolled on the LAN, renamed there before its join and linked before its
/// restart (N22, Beta37): its hello still has the old name; the record takes the join's.
#[test]
fn a_lan_joined_machine_links_under_the_name_it_joined_with() {
    let (_dir, site) = with_link("idn-sm-link-joined-name");
    let link = site.link().unwrap();
    let key = idn_open_protocol::trust::pki::KeyFile::generate().unwrap();
    let (_, dev) = site
        .authority()
        .enrol_approved(&key.spki(), "node5", "app")
        .unwrap();
    let hello = serde_json::json!({ "name": "NODE5", "version": "test" });
    let m = link
        .record_at_link(&dev.fingerprint, &hello)
        .expect("its record");
    assert_eq!(m.name, "node5");
    site.stop();
}

/// A machine enrolled under a label (a token's name) and linked under its own name is
/// listed by its own name in the typed device list too, as in every other machine list.
#[test]
fn the_device_list_names_a_machine_as_its_link_record_does() {
    let (_dir, site) = with_link("idn-sm-link-health-name");
    let link = site.link().unwrap();
    let key = idn_open_protocol::trust::pki::KeyFile::generate().unwrap();
    let (_, dev) = site
        .authority()
        .enrol_approved(&key.spki(), "LABEL", "app")
        .unwrap();
    let hello = serde_json::json!({ "name": "LABEL", "version": "test" });
    link.record_at_link(&dev.fingerprint, &hello)
        .expect("its record");
    let named = || {
        site.device_health()
            .into_iter()
            .find(|d| d.fingerprint == dev.fingerprint)
            .expect("listed")
            .name
    };
    // (Read once only: the link's side of the list is built at most once a second.)
    link.follow_name(&dev.fingerprint, "OWN-NAME");
    assert_eq!(named(), "OWN-NAME");
    site.stop();
}

/// A machine on the link alone renamed (on its panel, by its host, over the link): its
/// Node's `node/name` value renames its record, so the device list says the new name
/// before its next hello.
#[test]
fn a_link_only_machines_name_value_renames_it() {
    let (_dir, site) = with_link("idn-sm-link-name-value");
    let link = site.link().unwrap();
    let key = idn_open_protocol::trust::pki::KeyFile::generate().unwrap();
    let (_, dev) = site
        .authority()
        .enrol_approved(&key.spki(), "OLD", "app")
        .unwrap();
    let hello = serde_json::json!({ "name": "OLD", "version": "test" });
    link.record_at_link(&dev.fingerprint, &hello)
        .expect("its record");
    let value = |name: &str, v: serde_json::Value| idn_link::Value {
        name: name.into(),
        value: v,
        time_ms: 1,
        quality: "good".into(),
    };
    link.note_name(
        &dev.fingerprint,
        &[
            value("node/services", serde_json::json!([])),
            value("node/name", "Vestry Desk".into()),
        ],
    );
    // (Read once only: the link's side of the list is built at most once a second.)
    let named = site
        .device_health()
        .into_iter()
        .find(|d| d.fingerprint == dev.fingerprint)
        .expect("listed")
        .name;
    assert_eq!(named, "Vestry Desk");
    site.stop();
}

/// A machine that left the site (its certificates withdrawn, no longer in the CA's list)
/// and is then revoked is denied at the site CA: it can't simply join again (§SM.4.5).
#[test]
fn a_machine_that_left_and_is_revoked_cant_join_again() {
    let (_dir, site) = with_link("idn-sm-link-left-revoked");
    let link = site.link().unwrap();
    let key = idn_open_protocol::trust::pki::KeyFile::generate().unwrap();
    let (_, dev) = site
        .authority()
        .enrol_approved(&key.spki(), "booth", "app")
        .unwrap();
    site.authority().leave(&dev.fingerprint).unwrap();
    assert!(
        site.authority()
            .devices()
            .iter()
            .all(|d| d.fingerprint != dev.fingerprint)
    );
    assert!(link.revoke_machine(&dev.fingerprint, "test").unwrap());
    assert!(site.authority().is_denied(&dev.fingerprint));
    assert!(
        site.authority()
            .enrol_approved(&key.spki(), "booth", "app")
            .is_err(),
        "joined again after a revoke"
    );
    site.stop();
}

/// One revoke whichever side: the link's API and the LAN's both list the fingerprint and
/// mark the record; the machine let in again comes off the list. A machine that leaves is
/// marked and taken back when it joins again. Joins at once never share a topic.
#[test]
fn revoking_leaving_and_joining_again() {
    let (_dir, site) = with_link("idn-sm-link-revoke");
    let link = site.link().unwrap();
    let fp = "ab".repeat(32);
    let record = |fp: &str| {
        link.machines()
            .unwrap()
            .into_iter()
            .find(|m| m.fingerprint == fp)
            .expect("its record")
    };
    let listed = |fp: &str| {
        link.revocations()
            .unwrap()
            .iter()
            .any(|r| r["fingerprint"] == fp)
    };
    // A join on the LAN makes no record (N14, Beta36): a machine only on the LAN has no
    // `link` in the list. Its first link makes one (here: as a machine the site CA here
    // doesn't list, recovered).
    link.machine_joined(&fp, "Booth", "approval");
    assert!(
        link.machines().unwrap().iter().all(|m| m.fingerprint != fp),
        "no record for a LAN join"
    );
    let hello = |name: &str| serde_json::json!({ "name": name, "version": "test" });
    assert!(link.record_at_link(&fp, &hello("Booth")).is_some());
    assert!(!record(&fp).revoked);
    // The link's API.
    assert!(link.revoke_machine(&fp, "test").unwrap());
    assert!(record(&fp).revoked && listed(&fp));
    // Denied at the site CA too, though it holds no certificate of it.
    assert!(site.authority().is_denied(&fp));
    // Let in again by the site CA: off the list, the record taken back.
    link.machine_joined(&fp, "Booth", "approval");
    assert!(!record(&fp).revoked && !listed(&fp));
    // The LAN's revoke (the site CA's `Revoked`): the same.
    link.machine_revoked(&fp);
    assert!(record(&fp).revoked && listed(&fp));
    link.machine_joined(&fp, "Booth", "code");
    assert!(!record(&fp).revoked && !listed(&fp));
    // Leaving, and back.
    link.machine_left(&fp);
    assert!(record(&fp).left);
    link.machine_joined(&fp, "Booth 2", "code");
    let m = record(&fp);
    assert!(!m.left && m.name == "Booth 2", "{m:?}");
    // Eight machines of one name linking for the first time at once: eight topics.
    let fps: Vec<String> = (0..8).map(|i| format!("{i:02x}").repeat(32)).collect();
    std::thread::scope(|s| {
        for f in &fps {
            let h = hello("Lobby");
            s.spawn(move || link.record_at_link(f, &h));
        }
    });
    let mut topics: Vec<String> = fps.iter().map(|f| record(f).topic).collect();
    topics.sort();
    topics.dedup();
    assert_eq!(topics.len(), fps.len(), "{topics:?}");
    site.stop();
}

/// One request to the LAN API (`/api/v1/…`, a query after `?`) in this process, as
/// `user` with a session: its status number and JSON body.
fn lan_api(
    site: &Handle,
    method: &str,
    path: &str,
    user: &str,
    body: &str,
) -> (u16, serde_json::Value) {
    let st = &site.api.as_ref().expect("the LAN API").state;
    let (path, query) = path.split_once('?').unwrap_or((path, ""));
    let sid = st.sessions.create_for(user);
    let headers: std::collections::HashMap<String, String> = [
        ("cookie".to_owned(), format!("idn_site={sid}")),
        ("x-idn-node".to_owned(), "1".to_owned()),
    ]
    .into();
    let resp = st.serve(idn_web::Request {
        method: method.into(),
        path: path.into(),
        query: query.into(),
        headers,
        body: body.as_bytes().to_vec(),
        peer: std::net::IpAddr::from([127, 0, 0, 1]),
        tls: true,
    });
    let status = resp
        .status
        .split(' ')
        .next()
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    (
        status,
        serde_json::from_slice(&resp.body).unwrap_or_default(),
    )
}

/// One operation per thing both APIs do (E5, idn-site-manager.md §SM.11.1): the LAN API
/// (`/api/v1/…`) and the link's (`/api/…`) answer the same, with the same status for the
/// same refusal: users, the audit, machines, revoke, rollback, a release removed, engine
/// tokens.
#[test]
fn one_operation_on_both_apis() {
    use crate::typed::TokenAud;
    let (_dir, site) = with_link("idn-sm-one-api");
    let at = site.link_http().expect("its HTTP port");
    let key = "test-key-0123456789abcdef0123456789";
    let link = |method: &str, path: &str, body: &str| link_http(at, method, path, Some(key), body);
    let lan = |method: &str, path: &str, body: &str| lan_api(&site, method, path, "admin", body);
    // Users: one made each way, then listed the same.
    let viv =
        r#"{"action": "set", "name": "viv", "password": "a-long-password", "role": "viewer"}"#;
    assert_eq!(lan("POST", "/api/v1/user", viv).0, 200);
    let ollie = r#"{"name": "ollie", "password": "a-long-password", "role": "operator"}"#;
    assert_eq!(link("POST", "/api/users", ollie).0, 204);
    let (s1, by_lan) = lan("GET", "/api/v1/users", "");
    let (s2, by_link) = link("GET", "/api/users", "");
    assert_eq!((s1, s2), (200, 200));
    assert_eq!(by_lan, by_link);
    assert_eq!(by_lan.as_array().map(Vec::len), Some(2), "{by_lan}");
    // A wrong role, a user who isn't there: the same refusal.
    let (s1, e1) = lan(
        "POST",
        "/api/v1/user",
        r#"{"action": "set", "name": "x", "role": "boss"}"#,
    );
    let (s2, e2) = link("POST", "/api/users", r#"{"name": "x", "role": "boss"}"#);
    assert_eq!((s1, s2), (400, 400), "{e1} {e2}");
    assert_eq!(e1["error"], e2["error"]);
    let (s1, e1) = lan(
        "POST",
        "/api/v1/user",
        r#"{"action": "remove", "name": "nobody"}"#,
    );
    let (s2, e2) = link("DELETE", "/api/users/nobody", "");
    assert_eq!((s1, s2), (404, 404), "{e1} {e2}");
    assert_eq!(e1["error"], e2["error"]);
    // A refusal has its code beside its text, the same on both, and to the host.
    assert_eq!(
        (&e1["code"], &e2["code"]),
        (&"not_found".into(), &"not_found".into())
    );
    let e = site
        .run("viv", &crate::typed::SiteCommand::Close {})
        .unwrap_err();
    assert_eq!(e.code, crate::Code::NotAllowed, "{e}");
    let (s, e) = link_http(at, "GET", "/api/users", None, "");
    assert_eq!((s, &e["code"]), (401, &"not_signed_in".into()), "{e}");
    let (s, e) = link("POST", "/api/updates/stop", "");
    assert_eq!((s, &e["code"]), (409, &"conflict".into()), "{e}");
    // A field neither knows is refused by its name, not left unread: `to` left out is every
    // machine on the link's API.
    for (to, field) in [("", "scope"), (r#""to": "all","#, "scope"), ("", "machine")] {
        let offer =
            format!(r#"{{"product": "p", "version": "1.0.0", {to} "{field}": "machine:ab"}}"#);
        let lan = lan("POST", "/api/v1/update", &offer);
        for (s, e) in [lan, link("POST", "/api/updates", &offer)] {
            assert!((400..500).contains(&s), "{s} {e}");
            assert_eq!(e["code"], "bad_request", "{e}");
            let why = e["error"].as_str().unwrap_or("");
            assert!(why.contains(&format!("`{field}`")), "{e}");
        }
    }
    let (s, e) = link(
        "POST",
        "/api/users",
        r#"{"username": "x", "name": "y", "password": "a-long-password"}"#,
    );
    assert!((400..500).contains(&s), "{s} {e}");
    assert_eq!(e["code"], "bad_request", "{e}");
    assert!(
        e["error"]
            .as_str()
            .is_some_and(|w| w.contains("`username`")),
        "{e}"
    );
    // The audit: the same lines, numbered; read after a number the same on both.
    let (_, a1) = lan("GET", "/api/v1/audit?n=5", "");
    let (_, a2) = link("GET", "/api/audit?n=5", "");
    assert_eq!(a1, a2);
    let lines = a1.as_array().expect("a list");
    assert!(lines.len() >= 3, "{a1}");
    let third = lines[2]["seq"].as_u64().expect("numbered");
    let (_, b1) = lan("GET", &format!("/api/v1/audit?after={third}"), "");
    let (_, b2) = link("GET", &format!("/api/audit?after={third}"), "");
    assert_eq!(b1, b2);
    assert_eq!(b1.as_array().map(Vec::len), Some(2), "{b1}");
    // The machines: one list.
    let (s1, m1) = lan("GET", "/api/v1/machines", "");
    let (s2, m2) = link("GET", "/api/machines", "");
    assert_eq!((s1, s2), (200, 200));
    assert_eq!(m1, m2);
    // A machine never enrolled: revoke and rollback refused the same.
    let fp = "0f".repeat(32);
    let (s1, e1) = lan(
        "POST",
        "/api/v1/revoke",
        &format!(r#"{{"fingerprint": "{fp}"}}"#),
    );
    let (s2, e2) = link("POST", &format!("/api/machines/{fp}/revoke"), "");
    assert_eq!((s1, s2), (404, 404), "{e1} {e2}");
    assert_eq!(e1["error"], e2["error"]);
    let (s1, e1) = lan(
        "POST",
        "/api/v1/rollback",
        &format!(r#"{{"fingerprint": "{fp}"}}"#),
    );
    let (s2, e2) = link("POST", &format!("/api/machines/{fp}/rollback"), "");
    assert_eq!((s1, s2), (404, 404), "{e1} {e2}");
    assert_eq!(e1["error"], e2["error"]);
    // A release that isn't kept.
    let (s1, e1) = lan(
        "POST",
        "/api/v1/release/delete",
        r#"{"product": "idn", "version": "9.9.9"}"#,
    );
    let (s2, e2) = link("DELETE", "/api/releases/idn/9.9.9", "");
    assert_eq!(s1, s2, "{e1} {e2}");
    assert_eq!(e1["error"], e2["error"]);
    // Engine tokens: a viewer's session and her access token are refused the same, and
    // given the same.
    let aud = TokenAud {
        engine: crate::tokens::SITE_API.into(),
        machine: None,
    };
    let viv_api = site
        .issue_token("viv", &aud, "read", Some(Duration::from_secs(600)))
        .unwrap()["token"]
        .as_str()
        .unwrap()
        .to_owned();
    let token = |ask: &str| {
        (
            lan_api(&site, "POST", "/api/v1/token", "viv", ask),
            link_http(at, "POST", "/api/token", Some(&viv_api), ask),
        )
    };
    let ((s1, e1), (s2, e2)) = token(r#"{"aud": {"engine": "desk"}, "scope": "control"}"#);
    assert_eq!((s1, s2), (403, 403), "{e1} {e2}");
    assert_eq!(e1["error"], e2["error"]);
    let ((s1, e1), (s2, e2)) = token(r#"{"aud": {"engine": "nothing"}, "scope": "read"}"#);
    assert_eq!((s1, s2), (400, 400), "{e1} {e2}");
    assert_eq!(e1["error"], e2["error"]);
    let ((s1, t1), (s2, t2)) = token(r#"{"aud": {"engine": "desk"}, "scope": "read"}"#);
    assert_eq!((s1, s2), (200, 200), "{t1} {t2}");
    assert_eq!((&t1["aud"], &t1["scope"]), (&t2["aud"], &t2["scope"]));
    site.stop();
}

/// What waits for a person's answer is one list, the same on both APIs and to the host.
#[test]
fn one_list_of_what_waits() {
    let (_dir, site) = with_link("idn-sm-waiting");
    let at = site.link_http().expect("its HTTP port");
    let key = "test-key-0123456789abcdef0123456789";
    assert_eq!(site.waiting().unwrap(), Vec::<serde_json::Value>::new());
    let none = serde_json::json!([]);
    let lan = lan_api(&site, "GET", "/api/v1/waiting", "admin", "");
    assert_eq!(lan, (200, none.clone()));
    assert_eq!(
        link_http(at, "GET", "/api/waiting", Some(key), ""),
        (200, none)
    );
    let (s, e) = link_http(at, "GET", "/api/waiting", None, "");
    assert_eq!((s, &e["code"]), (401, &"not_signed_in".into()), "{e}");
    site.stop();
}

/// A site whose keys a Node made first (a site made on a Node, §N.43) is still new to the
/// Site Manager: it takes machines by code or approval; a mode set since is kept at the
/// next start.
#[test]
fn a_site_a_node_made_takes_join_codes() {
    use idn_authority::AuthorityConfig;
    use idn_open_protocol::trust::JoinMode;
    let dir = idn_common::testing::TempDir::new("idn-sm-node-made");
    drop(
        Authority::open(AuthorityConfig {
            state_dir: dir.to_path_buf(),
            passphrase: None,
        })
        .unwrap(),
    );
    assert!(dir.join("ca.key").exists());
    let store = idn_store::Store::open_redb(&dir.join("site.redb")).unwrap();
    let settings = crate::site_settings::SiteSettings::open(&store).unwrap();
    let a = open_authority(&dir, None, false, None, &settings, &|_| {}, None).unwrap();
    assert_eq!(a.join_mode(), JoinMode::CodeOrApproval);
    a.set_join_mode(JoinMode::Approval).unwrap();
    drop(a);
    let a = open_authority(&dir, None, false, None, &settings, &|_| {}, None).unwrap();
    assert_eq!(a.join_mode(), JoinMode::Approval);
}

/// An item sent down that its machine refuses (or never takes) doesn't hold up the
/// machine's queue for ever: it leaves the queue as a dead letter
/// (`down`), the next goes on, and sent again from there it goes down again. One waiting
/// is listed and dropped through the API.
#[test]
fn a_refused_item_sent_down_leaves_its_queue() {
    use idn_link::wire::{Item, OP_MESSAGE};
    let (_dir, site) = with_link("idn-sm-link-down-dead");
    let link = site.link().unwrap();
    let at = site.link_http().expect("its HTTP port");
    let key = "test-key-0123456789abcdef0123456789";
    let mk = idn_open_protocol::trust::pki::KeyFile::generate().unwrap();
    let (_, dev) = site
        .authority()
        .enrol_approved(&mk.spki(), "press", "app")
        .unwrap();
    let fp = dev.fingerprint.clone();
    link.record_at_link(
        &fp,
        &serde_json::json!({ "name": "press", "version": "test" }),
    )
    .expect("its record");
    let first = Item::new(OP_MESSAGE, "plant.recipe", b"one".to_vec());
    let second = Item::new(OP_MESSAGE, "plant.recipe", b"two".to_vec());
    link.send_down(&fp, &first).unwrap();
    link.send_down(&fp, &second).unwrap();
    // The machine refused the first: out of the queue, a dead letter; the second next.
    let (k, it) = link.next_down(&fp).unwrap().expect("waiting");
    assert_eq!(it.id, first.id);
    let n = link
        .down_to_dead(&fp, &k, &it, "error", "not taken: bad")
        .unwrap()
        .expect("a dead letter");
    assert_eq!(link.waiting_down(&fp), 1);
    assert_eq!(link.next_down(&fp).unwrap().unwrap().1.id, second.id);
    let d = link.dead_letter(n).unwrap().expect("kept");
    assert_eq!(d["down"], true, "{d}");
    assert_eq!(d["code"], "error", "{d}");
    // Gone from the queue already: no second dead letter.
    assert_eq!(
        link.down_to_dead(&fp, &k, &it, "error", "again").unwrap(),
        None
    );
    // Sent again: down to the machine again, behind the second.
    assert!(link.retry_dead(n, "test").unwrap());
    assert_eq!(link.waiting_down(&fp), 2);
    // Listed and dropped on the API.
    let (st, list) = link_http(at, "GET", &format!("/api/machines/{fp}/to"), Some(key), "");
    assert_eq!(st, 200, "{list}");
    assert_eq!(list.as_array().map(Vec::len), Some(2), "{list}");
    assert_eq!(list[0]["id"], second.id_hex(), "{list}");
    let drop = format!("/api/machines/{fp}/to/{}", second.id_hex());
    assert_eq!(link_http(at, "DELETE", &drop, Some(key), "").0, 204);
    assert_eq!(link_http(at, "DELETE", &drop, Some(key), "").0, 404);
    assert_eq!(link.waiting_down(&fp), 1);
    site.stop();
}

/// A command for a machine the site doesn't know is `not_found` (404) on both APIs; one for
/// a machine it knows that isn't connected `machine_offline`, one with a link record alone
/// too.
#[test]
fn a_command_tells_an_unknown_machine_from_one_offline() {
    let (_dir, site) = with_link("idn-sm-link-unknown-machine");
    let key = idn_open_protocol::trust::pki::KeyFile::generate().unwrap();
    let (_, dev) = site
        .authority()
        .enrol_approved(&key.spki(), "Booth", "app")
        .unwrap();
    let recovered = "cd".repeat(32);
    site.link()
        .unwrap()
        .record_at_link(
            &recovered,
            &serde_json::json!({"name": "Stage", "version": "test"}),
        )
        .expect("its record");
    let unknown = "ab".repeat(32);
    let state = &site.api.as_ref().unwrap().state;
    let lan = |cmd: &str, fp: &str| {
        // (`node` takes only its own fields.)
        let body = match cmd {
            "node" => serde_json::json!({"fingerprint": fp, "name": "X"}),
            _ => serde_json::json!({"fingerprint": fp, "service": "display", "on": true}),
        };
        let r = state.command(cmd, &body, "admin", Some(crate::users::Role::Admin));
        let said: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
        (r.status, said["code"].as_str().unwrap_or("").to_owned())
    };
    for cmd in ["identify", "restart", "logs", "node"] {
        let missing = ("404 Not Found", "not_found".to_owned());
        assert_eq!(lan(cmd, &unknown), missing, "{cmd}");
        let off = ("400 Bad Request", "machine_offline".to_owned());
        assert_eq!(lan(cmd, &dev.fingerprint), off, "{cmd}");
        assert_eq!(lan(cmd, &recovered), off, "{cmd}");
    }
    assert_eq!(
        lan("relay", &unknown),
        ("404 Not Found", "not_found".to_owned())
    );
    assert_eq!(lan("relay", &dev.fingerprint).0, "200 OK");

    let at = site.link_http().expect("its HTTP port");
    let link = |what: &str, fp: &str, body: &str| {
        let path = format!("/api/machines/{fp}/{what}");
        let key = Some("test-key-0123456789abcdef0123456789");
        let (status, said) = link_http(at, "POST", &path, key, body);
        (status, said["code"].as_str().unwrap_or("").to_owned())
    };
    for (what, body) in [
        ("identify", "{}"),
        ("restart", r#"{"service": "display"}"#),
        ("logs", "{}"),
        ("command", r#"{"type": "probe.ask"}"#),
    ] {
        assert_eq!(
            link(what, &unknown, body),
            (404, "not_found".to_owned()),
            "{what}"
        );
        for fp in [dev.fingerprint.as_str(), recovered.as_str()] {
            assert_eq!(
                link(what, fp, body),
                (503, "machine_offline".to_owned()),
                "{what}"
            );
        }
    }
    site.stop();
}

/// A request with no key or token is answered 401 before its body is looked at, whatever
/// the body (a bad body was answered 400, 415 or 422 first).
#[test]
fn no_key_is_401_before_the_body() {
    let (_dir, site) = with_link("idn-sm-link-401-first");
    let at = site.link_http().expect("its HTTP port");
    for (method, path) in [
        ("POST", "/api/machines/ab/command"),
        ("POST", "/api/machines/ab/to"),
        ("POST", "/api/tokens"),
        ("PUT", "/api/site"),
        ("POST", "/api/machines/ab/restart"),
        ("PUT", "/api/modules/machine:ab/x"),
        ("POST", "/api/dead-letters"),
    ] {
        let (status, _) = link_http(at, method, path, None, "not json");
        assert_eq!(status, 401, "{method} {path}");
    }
    site.stop();
}

/// The site password given at the start withdraws the administrator's tokens when it
/// changed, and only then: the same one at each start withdraws nothing.
#[test]
fn a_changed_start_password_withdraws_the_admins_tokens() {
    use idn_open_protocol::trust::{OptionScope, token};
    let dir = idn_common::testing::TempDir::new("idn-sm-host-start-password");
    let a = Authority::open(AuthorityConfig {
        state_dir: dir.join("authority"),
        passphrase: Some("start-password".into()),
    })
    .unwrap();
    let cfg = |password: &str| Config {
        discovery_port: 0,
        announce: false,
        password: Some(password.into()),
        ..Config::new(dir.to_path_buf())
    };
    let admin_nb = || token::not_before(&a.options(), "", crate::users::ADMIN);
    let clear = || {
        a.unset_option(
            &OptionScope::Site,
            &token::not_before_key(crate::users::ADMIN),
        )
        .unwrap();
    };
    let say = |_: String| {};
    let store = idn_store::Store::open_redb(&dir.join("site.redb")).unwrap();
    start_settings(&cfg("first-password"), &a, &store, &say);
    assert!(admin_nb().is_some(), "the first password set");
    clear();
    start_settings(&cfg("first-password"), &a, &store, &say);
    assert_eq!(
        admin_nb(),
        None,
        "the same password again: nothing withdrawn"
    );
    start_settings(&cfg("second-password"), &a, &store, &say);
    assert!(
        admin_nb().is_some(),
        "a new password: the old tokens withdrawn"
    );
    let hash = crate::site_password_hash(&dir).expect("set");
    assert!(idn_web::verify_password(&hash, "second-password"));
    // One stored that can't be read (a link to itself) is replaced, the tokens withdrawn.
    #[cfg(unix)]
    {
        clear();
        let file = dir.join(idn_web::SITE_PASSWORD_FILE);
        std::fs::remove_file(&file).unwrap();
        std::os::unix::fs::symlink(idn_web::SITE_PASSWORD_FILE, &file).unwrap();
        start_settings(&cfg("second-password"), &a, &store, &say);
        let hash = crate::site_password_hash(&dir).expect("set again");
        assert!(idn_web::verify_password(&hash, "second-password"));
        assert!(admin_nb().is_some(), "the tokens withdrawn");
    }
}

/// The site password reset while the Site Manager is stopped (the `admin-password`
/// command's own call, `crate::set_password`) withdraws the administrator's tokens at the
/// next start: one issued before is refused, one issued after holds; the start after
/// withdraws nothing more; the first start, nothing remembered yet, nothing; a change the
/// one way, not again at the next start.
#[test]
fn a_password_reset_while_stopped_withdraws_the_admins_tokens_at_the_start() {
    use crate::typed::TokenAud;
    use idn_open_protocol::trust::token;
    let dir = idn_common::testing::TempDir::new("idn-sm-host-reset-password");
    std::fs::create_dir_all(dir.path()).unwrap();
    let cfg = || Config {
        discovery_port: idn_common::testing::test_port(),
        announce: false,
        ..Config::new(dir.to_path_buf())
    };
    let aud = TokenAud {
        engine: crate::tokens::VOICE_APP.into(),
        machine: None,
    };
    let admin = crate::users::ADMIN;
    let users = crate::users::Users::new(&dir, None);
    let issue = |site: &Handle| {
        site.issue_token(admin, &aud, "control", Some(Duration::from_secs(600)))
            .unwrap()["token"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let ok = |site: &Handle, tok: &str| crate::voice::voice_token_ok(site.authority(), &users, tok);
    let nb = |site: &Handle| token::not_before(&site.authority().options(), "", admin);
    // A password set before the first start: nothing remembered yet, nothing withdrawn.
    crate::set_password(&dir, "first-password").unwrap();
    let site = start(cfg(), |_| {}).expect("it starts");
    assert_eq!(nb(&site), None, "the first start: nothing withdrawn");
    let before = issue(&site);
    assert!(ok(&site, &before));
    site.stop();
    // Reset as the command does, while stopped; then started.
    crate::set_password(&dir, "second-password").unwrap();
    let site = start(cfg(), |_| {}).expect("it starts again");
    let withdrawn = nb(&site).expect("withdrawn at the start");
    assert!(
        !ok(&site, &before),
        "a token from before the reset is refused"
    );
    // (Tokens of the withdrawal's own second are stopped too.)
    while idn_common::epoch::secs() < withdrawn {
        std::thread::sleep(Duration::from_millis(50));
    }
    let after = issue(&site);
    assert!(ok(&site, &after), "one issued after holds");
    site.stop();
    // Started again, nothing changed: nothing more withdrawn.
    let site = start(cfg(), |_| {}).expect("and again");
    assert_eq!(nb(&site), Some(withdrawn), "not withdrawn again");
    assert!(ok(&site, &after));
    // Changed the one way: withdrawn there, not a second time at the next start.
    site.set_password("third-password").unwrap();
    let changed = nb(&site).expect("withdrawn by the change");
    site.stop();
    while idn_common::epoch::secs() <= changed {
        std::thread::sleep(Duration::from_millis(50));
    }
    let site = start(cfg(), |_| {}).expect("and once more");
    assert_eq!(nb(&site), Some(changed), "not withdrawn a second time");
    site.stop();
}

/// A site put back from a backup older than options its machines hold: a machine takes the
/// restored site's options all the same, so what the restore switches off (every person's
/// login tokens) is refused at the machine too.
#[test]
fn a_restored_sites_options_reach_a_machine_that_holds_newer_ones() {
    use idn_open_protocol::trust::{DeviceRole, Enrollment, EnrollmentConfig, OptionScope, token};
    let dir = idn_common::testing::TempDir::new("idn-sm-host-restored-options");
    let copy = idn_common::testing::TempDir::new("idn-sm-host-restored-options-copy");
    let port = idn_common::testing::test_port();
    let run = |restored: bool| {
        start(
            Config {
                discovery_port: port,
                announce: false,
                open_new_site: Some(Duration::from_secs(60)),
                restored,
                ..Config::new(dir.to_path_buf())
            },
            |_| {},
        )
        .expect("it starts")
    };
    let until = |what: &str, done: &dyn Fn() -> bool| {
        let end = std::time::Instant::now() + Duration::from_secs(60);
        while !done() {
            assert!(std::time::Instant::now() < end, "{what}");
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    let site = run(false);
    let ddir = idn_common::testing::TempDir::new("idn-sm-host-restored-options-dev");
    let dev = Enrollment::start(EnrollmentConfig {
        discovery_server: format!("127.0.0.1:{port}"),
        state_dir: ddir.to_path_buf(),
        name: "PC".into(),
        role: DeviceRole::App,
        passphrase: None,
    })
    .unwrap();
    until("the machine asks to join", &|| {
        !site.authority().pending().is_empty()
    });
    let id = site.authority().pending()[0].id;
    site.authority().approve(id, None).unwrap();
    until("the machine joined", &|| dev.creds().is_some());
    site.stop();
    // The backup, then ten changes more, which the machine holds.
    idn_store::snapshot::copy_dir(dir.path(), copy.path(), &|_: &str| false, None).unwrap();
    let site = run(false);
    for n in 0..10 {
        site.authority()
            .set_option(&OptionScope::Site, "quality", &(50 + n).to_string())
            .unwrap();
    }
    let newest = site.authority().options().version;
    until("the machine holds the newest options", &|| {
        dev.options().version == newest
    });
    assert_eq!(token::not_before(&dev.options(), "", "ann"), None);
    site.stop();
    // Put back.
    std::fs::remove_dir_all(dir.path()).unwrap();
    std::fs::create_dir_all(dir.path()).unwrap();
    idn_store::snapshot::copy_dir(copy.path(), dir.path(), &|_: &str| false, None).unwrap();
    let site = run(true);
    until("the machine takes the restored site's options", &|| {
        token::not_before(&dev.options(), "", "ann").is_some()
    });
    assert!(dev.options().version > newest);
    site.stop();
}

/// A machine let in by the site's passphrase alone is told as such, not as approved by a
/// person; the start says that the passphrase does this; once such a machine is removed, the
/// passphrase lets nobody in, and the events and the status say so.
#[test]
fn a_join_by_passphrase_is_told_as_one_and_a_removal_ends_them() {
    use idn_open_protocol::trust::{DeviceRole, Enrollment, EnrollmentConfig};
    let dir = idn_common::testing::TempDir::new("idn-sm-host-passphrase");
    let port = idn_common::testing::test_port();
    let lines = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let seen = lines.clone();
    let config = Config {
        passphrase: Some("a hall passphrase".into()),
        discovery_port: port,
        ..Config::new(dir.path())
    };
    let site = start(config, move |l| seen.lock_ok().push(l)).expect("it starts");
    assert!(
        lines
            .lock_ok()
            .iter()
            .any(|l| l.contains("joins by itself") && !l.contains("a hall passphrase"))
    );
    let ddir = idn_common::testing::TempDir::new("idn-sm-host-passphrase-dev");
    let dev = Enrollment::start(EnrollmentConfig {
        discovery_server: format!("127.0.0.1:{port}"),
        state_dir: ddir.to_path_buf(),
        name: "Booth".into(),
        role: DeviceRole::App,
        passphrase: Some("a hall passphrase".into()),
    })
    .unwrap();
    let told = |pick: &dyn Fn(&SiteEvent) -> bool| {
        let end = std::time::Instant::now() + Duration::from_secs(20);
        loop {
            let all = site.events(0).events;
            if all.iter().any(|e| pick(&e.event)) {
                return;
            }
            assert!(std::time::Instant::now() < end, "{all:?}");
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    let fp = dev.fingerprint();
    told(
        &|e| matches!(e, SiteEvent::DeviceJoined { fingerprint, method, .. } if *fingerprint == fp && method == "passphrase"),
    );
    site.authority().revoke(&fp).unwrap();
    told(
        &|e| matches!(e, SiteEvent::Other { name, fields } if name == "passphrase_join_off" && fields["fingerprint"] == fp.as_str()),
    );
    assert_eq!(site.authority().passphrase_joins().as_str(), "stopped");
    site.stop();
}

/// The site's options kept in memory, refused while told to (a full disk).
#[derive(Default)]
struct RefusingOptions {
    refuse: AtomicBool,
    kept: std::sync::Mutex<Option<idn_open_protocol::trust::SiteOptions>>,
}

impl idn_open_protocol::trust::OptionsStore for RefusingOptions {
    fn load(&self) -> io::Result<Option<idn_open_protocol::trust::SiteOptions>> {
        Ok(self.kept.lock_ok().clone())
    }

    fn save(&self, doc: &idn_open_protocol::trust::SiteOptions) -> io::Result<()> {
        if self.refuse.load(Ordering::Relaxed) {
            return Err(io::Error::other("the disk is full"));
        }
        *self.kept.lock_ok() = Some(doc.clone());
        Ok(())
    }
}

/// One look at a password file that can't be read changes nothing: nobody signed out, no
/// token withdrawn, then or when it reads again.
#[cfg(unix)]
#[test]
fn an_unreadable_password_file_signs_nobody_out() {
    use idn_open_protocol::trust::token;
    let dir = idn_common::testing::TempDir::new("idn-sm-host-password-unreadable");
    std::fs::create_dir_all(dir.path()).unwrap();
    crate::set_password(&dir, "first-password").unwrap();
    let site = start(
        Config {
            discovery_port: idn_common::testing::test_port(),
            api_port: Some(idn_common::testing::test_port()),
            announce: false,
            ..Config::new(dir.to_path_buf())
        },
        |_| {},
    )
    .expect("it starts");
    let nb = || token::not_before(&site.authority().options(), "", crate::users::ADMIN);
    let state = &site.api.as_ref().expect("its API serves").state;
    let session = state.sessions.create_for(crate::users::ADMIN);
    // Each put in place in one step (the panel's own look never finds no file): a link
    // to itself, which can't be read; then the file again.
    let file = dir.join(crate::PASSWORD_FILE);
    let (copy, link) = (dir.join("password-copy"), dir.join("password-link"));
    std::fs::copy(&file, &copy).unwrap();
    std::os::unix::fs::symlink(&file, &link).unwrap();
    std::fs::rename(&link, &file).unwrap();
    state.sessions_follow_password();
    state.follow_command_line();
    assert!(state.sessions.valid(Some(&session)));
    assert_eq!(nb(), None);
    std::fs::rename(&copy, &file).unwrap();
    state.sessions_follow_password();
    state.follow_command_line();
    assert!(state.sessions.valid(Some(&session)));
    assert_eq!(nb(), None);
}

/// A password reset while the panel runs whose withdrawal of the administrator's tokens
/// can't be written: tried again at the next looks until it is (a request's look, which
/// has seen the new password, doesn't end it), with nobody who signed in with the new
/// password signed out meanwhile.
#[test]
fn a_failed_withdrawal_after_a_password_reset_is_tried_again() {
    use idn_open_protocol::trust::token;
    let dir = idn_common::testing::TempDir::new("idn-sm-host-reset-retry");
    std::fs::create_dir_all(dir.path()).unwrap();
    crate::set_password(&dir, "first-password").unwrap();
    let site = start(
        Config {
            discovery_port: idn_common::testing::test_port(),
            api_port: Some(idn_common::testing::test_port()),
            announce: false,
            ..Config::new(dir.to_path_buf())
        },
        |_| {},
    )
    .expect("it starts");
    let options = Arc::new(RefusingOptions::default());
    site.authority().keep_options_in(options.clone()).unwrap();
    let nb = || token::not_before(&site.authority().options(), "", crate::users::ADMIN);
    let state = &site.api.as_ref().expect("its API serves").state;
    let old = state.sessions.create_for(crate::users::ADMIN);
    options.refuse.store(true, Ordering::Relaxed);
    crate::set_password(&dir, "second-password").unwrap();
    state.sessions_follow_password();
    assert!(!state.sessions.valid(Some(&old)), "signed out at once");
    assert_eq!(nb(), None, "the withdrawal refused");
    // Looked at again while it still fails: whoever signed in since stays so.
    let new = state.sessions.create_for(crate::users::ADMIN);
    state.sessions_follow_password();
    state.follow_command_line();
    assert_eq!(nb(), None);
    assert!(state.sessions.valid(Some(&new)));
    // Written again: withdrawn at the next look, once.
    options.refuse.store(false, Ordering::Relaxed);
    state.follow_command_line();
    let withdrawn = nb();
    assert!(withdrawn.is_some(), "withdrawn once it could be written");
    state.follow_command_line();
    assert_eq!(nb(), withdrawn, "not again");
    assert!(state.sessions.valid(Some(&new)));
    site.stop();
}

/// Stopped with machines connected, then started again on the same folder at once: the
/// store is closed when `stop` returns (a host turning the site off and on).
#[test]
fn stopped_with_machines_connected_it_starts_again_at_once() {
    restart_with_machines(false, false, 0);
}
/// The same with the link component, stopped from inside a host's async
/// runtime.
#[test]
fn stopped_in_a_hosts_runtime_with_machines_connected_it_starts_again_at_once() {
    restart_with_machines(false, true, 1);
}

/// As a host runs it: the link component with QUIC, a stream service, its own
/// membership, stopped on a runtime's blocking thread.
#[test]
fn stopped_as_a_host_stops_it_with_machines_connected_it_starts_again_at_once() {
    restart_with_machines(false, true, 3);
}

/// Four machines joined and online, a few changes, stopped (`mode` 0: from a plain
/// thread; 1: inside a multi-thread runtime; 2: a current-thread one; 3: as 1 on a
/// blocking thread, with QUIC, a stream service and the host's own membership) and
/// started again on the same folder.
fn restart_with_machines(voice: bool, link: bool, mode: u8) {
    use crate::typed::SiteCommand;
    use idn_open_protocol::trust::{DeviceRole, Enrollment, EnrollmentConfig};
    let dir = idn_common::testing::TempDir::new("idn-sm-host-restart");
    // The link's HTTP on one fixed port: the second start must get the same one back.
    let http_port = idn_common::testing::test_port();
    let cfg = || Config {
        discovery_port: idn_common::testing::test_port(),
        api_port: Some(idn_common::testing::test_port()),
        announce: false,
        open_new_site: Some(Duration::from_secs(60)),
        password: Some("a-long-site-password".into()),
        voice,
        link: link.then(|| LinkComponent {
            http: format!("127.0.0.1:{http_port}").parse().unwrap(),
            api_key: "test-key-0123456789abcdef0123456789".into(),
            server: crate::link::server::Config {
                door: if mode == 3 {
                    crate::link::server::Door::Own("127.0.0.1:0".parse().unwrap())
                } else {
                    crate::link::server::Door::None
                },
                ..Default::default()
            },
        }),
        ..Config::new(dir.to_path_buf())
    };
    let site = start(cfg(), |_| {}).expect("it starts");
    let own_dir = idn_common::testing::TempDir::new("idn-sm-host-restart-own");
    let own = (mode == 3).then(|| {
        site.link()
            .unwrap()
            .serve_streams("host.test", idn_link::stream::Class::Normal, |_| {})
            .unwrap();
        site.join_own_site(&own_dir, "Server", DeviceRole::App)
            .expect("its own membership")
    });
    let mut devs = Vec::new();
    let mut at = site.events(0).next;
    for n in 0..4 {
        let ddir = idn_common::testing::TempDir::new("idn-sm-host-restart-dev");
        let dev = Enrollment::start(EnrollmentConfig {
            discovery_server: format!("127.0.0.1:{}", site.discovery_port()),
            state_dir: ddir.to_path_buf(),
            name: format!("PC {n}"),
            role: if n == 3 {
                DeviceRole::Output
            } else {
                DeviceRole::App
            },
            passphrase: None,
        })
        .unwrap();
        let mut wait_for = |what: &str, pick: &dyn Fn(&SiteEvent) -> Option<String>| {
            let end = std::time::Instant::now() + Duration::from_secs(15);
            while std::time::Instant::now() < end {
                let got = site.events_wait(at, Duration::from_millis(500));
                at = got.next;
                if let Some(x) = got.events.iter().find_map(|e| pick(&e.event)) {
                    return x;
                }
            }
            panic!("no {what} event");
        };
        let id = wait_for("join_requested", &|e| match e {
            SiteEvent::JoinRequested { id, .. } => Some(id.to_string()),
            _ => None,
        });
        site.run(
            "admin",
            &SiteCommand::Approve {
                id: id.parse().unwrap(),
                // One named as it is approved (it has no Node to name: the naming's
                // tries must not keep the site open past the stop).
                name: (n == 3).then(|| "Renamed".to_owned()),
            },
        )
        .expect("approved");
        wait_for("online", &|e| {
            matches!(e, SiteEvent::DeviceOnline { .. }).then(String::new)
        });
        devs.push((ddir, dev));
    }
    // A few changes as a host makes them: join codes, a pairing relay marked and not.
    let fp = site.authority().devices()[0].fingerprint.clone();
    for on in [true, false, true] {
        site.run("admin", &SiteCommand::JoinCode { cancel: None })
            .expect("a join code");
        site.run(
            "admin",
            &SiteCommand::Relay {
                fingerprint: fp.clone(),
                on,
            },
        )
        .expect("marked");
    }
    std::thread::sleep(Duration::from_secs(2));
    let t = std::time::Instant::now();
    let again = match mode {
        0 => {
            site.stop();
            start(cfg(), |_| {})
        }
        m => {
            let rt = if m != 2 {
                tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()
            } else {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
            }
            .unwrap();
            if m == 3 {
                // Its calls on the runtime's blocking threads, as a host's handlers make
                // them, the last a moment before the stop.
                let site = Arc::new(site);
                let (s2, fp2) = (site.clone(), fp.clone());
                rt.block_on(async {
                    tokio::task::spawn_blocking(move || {
                        for on in [false, true] {
                            s2.run(
                                "admin",
                                &SiteCommand::Relay {
                                    fingerprint: fp2.clone(),
                                    on,
                                },
                            )
                            .expect("marked");
                        }
                        s2.device_health();
                        s2.voice_info();
                    })
                    .await
                    .unwrap()
                });
                std::thread::sleep(Duration::from_secs(1));
                let site = Arc::try_unwrap(site).ok().expect("the only handle");
                let t = std::time::Instant::now();
                rt.block_on(async {
                    tokio::task::spawn_blocking(move || site.stop())
                        .await
                        .unwrap()
                });
                assert!(
                    t.elapsed() < Duration::from_secs(3),
                    "the stop waited for its database: {:?}",
                    t.elapsed()
                );
            } else {
                rt.block_on(async { site.stop() });
            }
            let r = start(cfg(), |_| {});
            drop(own);
            r
        }
    };
    let stopped = t.elapsed();
    assert!(
        stopped < Duration::from_secs(5),
        "the stop waited for its database: {stopped:?}"
    );
    assert!(
        again.is_ok(),
        "started again at once (the stop took {stopped:?}): {:?}",
        again.err()
    );
    let again = again.unwrap();
    // With its link component, on the same port: a start that goes on without the link
    // says so only here.
    if link {
        assert_eq!(again.link_error(), None, "the link started again");
        assert_eq!(again.link_http().map(|a| a.port()), Some(http_port));
        assert!(again.link().is_some());
    }
    again.stop();
}

/// A backup made through the handle of one running site, staged through the handle of
/// another (a new one, only this machine's own members: the machine it runs on, as
/// `Config::host` names it, and a service its host joined): at its next start that one
/// runs the first's site. Another machine joined stops a restore.
#[test]
fn a_backup_staged_by_the_host_is_the_site_at_the_next_start() {
    let this_machine = idn_open_protocol::trust::pki::KeyFile::generate().unwrap();
    let host = (
        idn_common::hex::hex(&this_machine.spki()),
        "Server".to_owned(),
    );
    let cfg = |dir: &std::path::Path, host: Option<(String, String)>| Config {
        discovery_port: idn_common::testing::test_port(),
        announce: false,
        host,
        ..Config::new(dir.to_path_buf())
    };
    let (da, db) = (
        idn_common::testing::TempDir::new("idn-sm-host-stage-a"),
        idn_common::testing::TempDir::new("idn-sm-host-stage-b"),
    );
    let a = start(cfg(&da, None), |_| {}).expect("A starts");
    let site_a = a.authority().ca_fingerprint();
    let backup = a
        .backup("a-backup-passphrase")
        .expect("a backup of A, running");
    a.stop();
    let b = start(cfg(&db, Some(host.clone())), |_| {}).expect("B starts");
    assert_ne!(b.authority().ca_fingerprint(), site_a, "a site of its own");
    // This machine's own members: its Node and a service its host joined. The host's
    // machine is in the site from its first start, its certificate left for its Node.
    let fp = this_machine.fingerprint();
    assert!(b.authority().devices().iter().any(|d| d.fingerprint == fp));
    let issued = std::fs::read(db.join(idn_open_protocol::backup::HOST_CERT))
        .expect("this machine's certificate for its Node");
    assert_eq!(
        idn_open_protocol::trust::pki::Anchor::new(b.authority().ca_der())
            .unwrap()
            .verify(&issued)
            .unwrap()
            .fingerprint,
        fp
    );
    // Taken by its Node; not made again at the next start (the site has it).
    std::fs::remove_file(db.join(idn_open_protocol::backup::HOST_CERT)).unwrap();
    b.stop();
    let b = start(cfg(&db, Some(host.clone())), |_| {}).expect("B starts again");
    assert!(!db.join(idn_open_protocol::backup::HOST_CERT).exists());
    let odir = idn_common::testing::TempDir::new("idn-sm-host-stage-own");
    let own = b
        .join_own_site(&odir, "Library", idn_open_protocol::trust::DeviceRole::App)
        .expect("its own service joined");
    let own_fp = own.fingerprint();
    drop(own);
    assert!(
        b.stage_restore(&backup, "another-passphrase", false, false)
            .is_err(),
        "the wrong passphrase"
    );
    let m = b
        .stage_restore(&backup, "a-backup-passphrase", false, false)
        .expect("staged");
    assert_eq!(m.kind, "site-manager");
    b.stop();
    let lines = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let seen = lines.clone();
    let b = start(cfg(&db, Some(host)), move |l| seen.lock_ok().push(l)).expect("B starts again");
    assert_eq!(
        b.authority().ca_fingerprint(),
        site_a,
        "B runs A's site: {:?}",
        lines.lock_ok()
    );
    assert!(
        db.join(idn_open_protocol::backup::HOST_CERT).is_file(),
        "this machine's certificate from the restored keys"
    );
    // Its service joins the restored site anew, with the same identity.
    let own = b
        .join_own_site(&odir, "Library", idn_open_protocol::trust::DeviceRole::App)
        .expect("joined the restored site");
    assert_eq!(own.fingerprint(), own_fp);
    assert!(
        b.stage_restore(&backup, "a-backup-passphrase", false, false)
            .is_ok()
    );
    // Another machine joined: refused.
    let other = idn_open_protocol::trust::pki::KeyFile::generate().unwrap();
    b.authority()
        .enrol_approved(&other.spki(), "Other", "app")
        .unwrap();
    let e = b
        .stage_restore(&backup, "a-backup-passphrase", false, false)
        .expect_err("another machine has joined");
    assert!(e.to_string().contains("machines have joined"), "{e}");
    b.stop();
}

/// A machine of the site as the cloud backup sees it on the link: what it was sent, and
/// an answer listing its library's copy once it was sent a plan.
#[derive(Default)]
struct CloudMachine {
    /// It holds a library with files.
    library: bool,
    sent: std::sync::Mutex<Vec<serde_json::Value>>,
}

impl CloudMachine {
    fn sent(&self) -> Vec<serde_json::Value> {
        self.sent.lock_ok().clone()
    }
}

impl crate::machine_ops::LinkSide for CloudMachine {
    fn online(&self, _fp: &str) -> bool {
        true
    }

    fn request(
        &self,
        _fp: &str,
        kind: &str,
        payload: Vec<u8>,
        _timeout: Duration,
    ) -> io::Result<(u8, Vec<u8>)> {
        if kind == idn_storage::LINK_STORAGE {
            return Ok((idn_link::wire::ST_OK, b"{}".to_vec()));
        }
        assert_eq!(kind, idn_cloud::LINK_CLOUD);
        let body: serde_json::Value = serde_json::from_slice(&payload).unwrap();
        let mut sent = self.sent.lock_ok();
        sent.push(body);
        let copy = sent.iter().find(|b| b["plan"].is_object()).map(|b| {
            let p = &b["plan"];
            let folder = format!(
                "{}/library/{}",
                p["folder"].as_str().unwrap(),
                p["machine"].as_str().unwrap()
            );
            serde_json::json!({"location": p["location"], "machine": p["machine"], "jobs": [
                {"name": "library", "folder": folder, "running": false, "last_ok": 5,
                    "last_error": "", "location_failed": false, "failed_at": 0, "retry_at": 0}]})
        });
        let answer = serde_json::json!({"backup": copy,
            "has": {"library": self.library, "recordings": false},
            "restore": {"running": null, "last": null}});
        Ok((idn_link::wire::ST_OK, answer.to_string().into_bytes()))
    }
}

/// The site kept in `dir`, started.
fn cloud_site(dir: &std::path::Path) -> Handle {
    start(
        Config {
            discovery_port: idn_common::testing::test_port(),
            api_port: Some(idn_common::testing::test_port()),
            announce: false,
            ..Config::new(dir.join("site"))
        },
        |_| {},
    )
    .expect("it starts")
}

/// A site whose cloud backup is on, with one machine, `machine`: the site's folders, the
/// site and the machine's fingerprint. Copies go to `remote`, or to a folder of the
/// machine's own disk (then it alone copies, not the Site Manager).
fn with_cloud_backup(
    name: &str,
    machine: Arc<CloudMachine>,
    remote: Option<serde_json::Value>,
) -> (idn_common::testing::TempDir, Handle, String) {
    let dir = idn_common::testing::TempDir::new(name);
    let copies = dir.join("copies");
    std::fs::create_dir_all(&copies).unwrap();
    let site = cloud_site(&dir);
    let key = idn_open_protocol::trust::pki::KeyFile::generate().unwrap();
    site.authority()
        .enrol_approved(&key.spki(), "Stage PC", "app")
        .unwrap();
    let fp = site
        .authority()
        .devices()
        .into_iter()
        .find(|d| d.name == "Stage PC")
        .expect("the machine joined")
        .fingerprint;
    let state = &site.api.as_ref().expect("its API serves").state;
    *state.link_side.lock_ok() = Some(machine);
    let location = match remote {
        Some(r) => serde_json::json!({"id": "loc-copies", "name": "Copies", "remote": r}),
        None => serde_json::json!({"id": "loc-copies", "name": "Copies", "machine": fp,
            "remote": {"kind": "folder", "path": copies}}),
    };
    state
        .storage_command("storage.location_add", &location)
        .unwrap();
    // (The hours far from now: nothing is copied by itself.)
    let hour = u64::from(idn_open_protocol::localtime::now().hour);
    state
        .cloud_backup(&serde_json::json!({"on": true, "folder": "Church",
            "location": "loc-copies", "from_hour": (hour + 12) % 24,
            "to_hour": (hour + 13) % 24}))
        .unwrap();
    (dir, site, fp)
}

/// The site's cloud backup looked at again and again until `done`.
fn cloud_until(site: &Handle, what: &str, done: &dyn Fn() -> bool) {
    let state = &site.api.as_ref().expect("its API serves").state;
    let end = std::time::Instant::now() + Duration::from_secs(60);
    while !done() {
        assert!(std::time::Instant::now() < end, "{what}");
        state.cloud_poll();
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The folders of the programs of the machine the Site Manager runs on, handed over by its
/// Node: copied, listed and restored here, from another machine's copy too. One around the
/// site's keys never is.
#[test]
fn the_folders_of_this_machines_programs_are_copied_here() {
    use idn_open_protocol::node::folders::{OwnFolder, hand_over};
    let dir = idn_common::testing::TempDir::new("idn-sm-cloud-own-programs");
    let (copies, show) = (dir.join("copies"), dir.join("show"));
    let put = |p: std::path::PathBuf, body: &str| {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    };
    let day = "2030-01-01/show.json";
    let own = OwnFolder::settings("show", &show);
    put(own.path.join(day), "here");
    let old = "Church/settings-show/Old PC (aaaaaa)/current/2029-12-31/show.json";
    put(copies.join(old), "lost");
    let site = cloud_site(&dir);
    let state = site.api.as_ref().expect("its API serves").state.clone();
    let around = OwnFolder::recordings("odd", dir.path());
    assert!(hand_over(&dir.join("site"), &[own.clone(), around]).unwrap());
    state
        .storage_command(
            "storage.location_add",
            &serde_json::json!({"id": "loc-copies", "name": "Copies",
                "remote": {"kind": "folder", "path": copies}}),
        )
        .unwrap();
    // (The hours far from now: nothing is copied by itself.)
    let hour = u64::from(idn_open_protocol::localtime::now().hour);
    state
        .cloud_backup(&serde_json::json!({"on": true, "folder": "Church",
            "location": "loc-copies", "settings": true, "from_hour": (hour + 12) % 24,
            "to_hour": (hour + 13) % 24}))
        .unwrap();
    state.cloud_backup_now().unwrap();
    let machine = state.cloud_state()["machine"].as_str().unwrap().to_owned();
    let folder = format!("Church/settings-show/{machine}");
    let job = |name: &str| {
        let jobs = state.cloud_state()["here"]["jobs"].clone();
        let of = |j: &&serde_json::Value| j["name"] == name;
        jobs.as_array()
            .and_then(|l| l.iter().find(of).cloned())
            .unwrap_or_default()
    };
    cloud_until(&site, "its copy finished", &|| {
        job("settings-show")["last_ok"].as_u64() > Some(0)
    });
    assert_eq!(job("settings-show")["folder"], folder.as_str());
    let copy = copies.join(&folder).join("current").join(day);
    assert_eq!(std::fs::read_to_string(copy).unwrap(), "here");
    let note = job("recordings-odd")["note"].clone();
    assert!(note.as_str().is_some_and(|n| n.contains("own folder")));
    cloud_until(&site, "it is watched", &|| {
        let c = state.cloud_state()["copies"].clone();
        c.as_array()
            .is_some_and(|l| l.iter().any(|c| c["folder"] == folder.as_str()))
    });
    // The lost machine's copy, into the folder the program has here: with no machine named,
    // or this one by its folder.
    let restore = |more: serde_json::Value| {
        let mut v = serde_json::json!({"do": "start", "job": "settings-show",
            "mode": "merge", "from": "Old PC (aaaaaa)", "keep_free": 0});
        for (k, x) in more.as_object().unwrap() {
            v[k] = x.clone();
        }
        state.cloud_backup_restore(&v)
    };
    restore(serde_json::json!({})).unwrap();
    let last = || state.cloud_state()["restore"]["site"].clone();
    cloud_until(&site, "the restore's end", &|| {
        last()["running"].is_null() && last()["last"].is_object()
    });
    assert_eq!(last()["last"]["error"], "", "{}", last());
    let came = own.path.join("2029-12-31/show.json");
    assert_eq!(std::fs::read_to_string(came).unwrap(), "lost");
    assert!(own.path.join(day).exists());
    restore(serde_json::json!({"machine": machine})).unwrap();
    // One no program here has told of, and one that isn't copied.
    for job in ["settings-other", "recordings-odd"] {
        let e = restore(serde_json::json!({"machine": machine, "job": job})).unwrap_err();
        assert_eq!(e.code, idn_common::code::Code::NotFound, "{e}");
    }
    site.stop();
}

/// A site put back without the key its locations' sign-ins are sealed with (a site backup
/// leaves it out): no machine is told to drop its plan, the copies' records stay, and the
/// location is said not to work, once, until its sign-in is given again.
#[test]
fn a_site_restored_without_its_key_leaves_the_machines_their_plans() {
    let machine = Arc::new(CloudMachine {
        library: true,
        ..Default::default()
    });
    let store = serde_json::json!({"kind": "s3", "endpoint": "http://127.0.0.1:9",
        "bucket": "copies", "access_key": "AKIAEXAMPLEKEY7890",
        "secret_key": "s3-secret-example-0123456789"});
    let (dir, site, _) = with_cloud_backup("idn-sm-cloud-no-key", machine.clone(), Some(store));
    let known = |site: &Handle| {
        let state = &site.api.as_ref().expect("its API serves").state;
        state.cloud_state()["copies"].clone()
    };
    cloud_until(&site, "the machine's copy is known", &|| {
        known(&site).as_array().is_some_and(|c| c.len() == 1)
    });
    site.stop();
    std::fs::remove_file(dir.join("site").join(idn_cloud::sealed::KEY_FILE)).unwrap();
    let before = machine.sent().len();
    let site = cloud_site(&dir);
    let state = &site.api.as_ref().expect("its API serves").state;
    *state.link_side.lock_ok() = Some(machine.clone());
    let said = || {
        let (events, _, _) = state.watch.events.since(0);
        events
            .iter()
            .filter(|(_, e)| e["event"] == idn_storage::health::FAILED)
            .count()
    };
    cloud_until(&site, "the machine asked again, and it is said", &|| {
        machine.sent()[before..].iter().any(|b| b["status"] == true) && said() > 0
    });
    let sent = machine.sent();
    assert!(
        sent.iter()
            .all(|b| b.get("plan").is_none_or(|p| !p.is_null())),
        "told to drop its plan: {sent:?}"
    );
    let c = known(&site);
    assert_eq!(
        (c[0]["last_ok"].as_u64(), c[0]["failing"].as_bool()),
        (Some(5), Some(false))
    );
    let st = state.cloud_state();
    assert_eq!(st["on"], true);
    assert_ne!(st["location_error"], "");
    state.cloud_backup_now().unwrap_err();
    let locations = state.storage_state()["locations"].clone();
    assert_eq!(
        locations[0]["machines"]["site-manager"]["code"],
        "sign_in_unreadable"
    );
    // The sign-in given again: the machine is sent the plan as before, and it was said once.
    let before = machine.sent().len();
    state
        .storage_command(
            "storage.location_change",
            &serde_json::json!({"id": "loc-copies", "remote": {
                "access_key": "AKIAEXAMPLEKEY7890",
                "secret_key": "s3-secret-example-0123456789"}}),
        )
        .unwrap();
    assert_eq!(state.cloud_state()["location_error"], "");
    cloud_until(&site, "the plan sent again", &|| {
        machine.sent()[before..]
            .iter()
            .any(|b| b["plan"].is_object())
    });
    assert_eq!(said(), 1);
    site.stop();
}

/// The backup's location chosen anew, a machine's copy known from before: what the machine
/// said before the plan reached it is not "its files are gone". Its library emptied is.
#[test]
fn a_machine_not_sent_its_plan_yet_has_not_lost_its_files() {
    let holds = |library: bool| {
        Arc::new(CloudMachine {
            library,
            ..Default::default()
        })
    };
    let (dir, site, fp) = with_cloud_backup("idn-sm-cloud-first-plan", holds(true), None);
    let state_of = |site: &Handle| site.api.as_ref().expect("its API serves").state.clone();
    cloud_until(&site, "the machine's copy is known", &|| {
        let c = state_of(&site).cloud_state()["copies"].clone();
        c.as_array().is_some_and(|c| c.len() == 1)
    });
    site.stop();
    // The settings without their location: the machine is only asked how it does.
    let file = dir.join("site").join("cloud-backup.json");
    let mut kept: serde_json::Value = idn_common::fsutil::load_json(&file).unwrap().unwrap();
    kept["location"] = serde_json::json!("");
    idn_common::fsutil::write_private(&file, kept.to_string().as_bytes()).unwrap();
    let site = cloud_site(&dir);
    let state = state_of(&site);
    *state.link_side.lock_ok() = Some(holds(true));
    cloud_until(&site, "the machine said what it holds", &|| {
        state.cloud_state()["machines"][&fp]["answer"]["has"]["library"] == true
    });
    let lost = || {
        let (events, _, _) = state.watch.events.since(0);
        events
            .iter()
            .filter(|(_, e)| e["event"] == "cloud_backup_failed" && e["no_files"] == true)
            .count()
    };
    state
        .cloud_backup(&serde_json::json!({"location": "loc-copies"}))
        .unwrap();
    cloud_until(&site, "the machine makes its copy", &|| {
        state.cloud_state()["machines"][&fp]["answer"]["backup"].is_object()
    });
    state.cloud_poll();
    assert_eq!(lost(), 0);
    let c = state.cloud_state()["copies"].clone();
    assert_eq!(c.as_array().map(Vec::len), Some(1), "{c}");
    assert_eq!(c[0]["no_files"], false, "{c}");
    // Its library emptied: said, once.
    *state.link_side.lock_ok() = Some(holds(false));
    state
        .cloud_backup(&serde_json::json!({"overdue_days": 3}))
        .unwrap();
    cloud_until(&site, "its files are gone", &|| lost() > 0);
    state.cloud_poll();
    assert_eq!(lost(), 1);
    site.stop();
}

/// A cloud copy that is on with no storage location, and scheduled backups on without their
/// passphrase: each said at the start, once however often it starts, and ended.
#[test]
fn a_backup_that_cannot_be_made_is_said_at_the_start() {
    let dir = idn_common::testing::TempDir::new("idn-sm-backups-unset");
    cloud_site(&dir).stop();
    let kept = |file: &str, v: serde_json::Value| {
        idn_common::fsutil::write_private(&dir.join("site").join(file), v.to_string().as_bytes())
            .unwrap();
    };
    kept(
        "cloud-backup.json",
        serde_json::json!({"on": true, "remote": {"kind": "folder", "path": "/mnt/x"}}),
    );
    // (Made just now: the next isn't due for long.)
    let now = idn_common::epoch::secs();
    kept(
        crate::backups::SCHEDULE_FILE,
        serde_json::json!({"on": true, "every_hours": 24, "folder": "/mnt/x",
            "last_ok": now, "last_at": now}),
    );
    let said = |site: &Handle, name: &str| -> Vec<serde_json::Value> {
        let state = &site.api.as_ref().expect("its API serves").state;
        let (events, _, _) = state.watch.events.since(0);
        events
            .into_iter()
            .map(|(_, e)| e)
            .filter(|e| e["event"] == name)
            .collect()
    };
    let (cloud, backup) = ("cloud_backup_failed", "site_backup_failed");
    for _ in 0..2 {
        let site = cloud_site(&dir);
        let state = &site.api.as_ref().expect("its API serves").state;
        state.cloud_poll();
        state.cloud_poll();
        for name in [cloud, backup] {
            // (The site's own look may be the one that says it.)
            idn_common::testing::wait_for(name, Duration::from_secs(10), || {
                !said(&site, name).is_empty()
            });
            let l = said(&site, name);
            assert_eq!(l.len(), 1, "{l:?}");
            assert_eq!(l[0]["level"], "error");
        }
        assert_eq!(state.backups_state()["folder"], "");
        site.stop();
    }
    let site = cloud_site(&dir);
    let state = &site.api.as_ref().expect("its API serves").state;
    let copies = dir.join("copies");
    std::fs::create_dir_all(&copies).unwrap();
    state
        .storage_command(
            "storage.location_add",
            &serde_json::json!({"id": "loc-copies", "name": "Copies",
                "remote": {"kind": "folder", "path": copies}}),
        )
        .unwrap();
    // (The hours far from now: nothing is copied by itself.)
    let hour = u64::from(idn_open_protocol::localtime::now().hour);
    state
        .cloud_backup(&serde_json::json!({"location": "loc-copies",
            "from_hour": (hour + 12) % 24, "to_hour": (hour + 13) % 24}))
        .unwrap();
    state.cloud_poll();
    idn_common::testing::wait_for("its end", Duration::from_secs(10), || {
        said(&site, cloud).len() == 2
    });
    let l = said(&site, cloud);
    assert_eq!(l[1]["level"], "ok");
    assert_eq!(l[1]["over"], true);
    // The site's job says what is missing.
    let c = state.cloud_state();
    let jobs = c["here"]["jobs"].as_array().unwrap();
    let job = jobs.iter().find(|j| j["name"] == "site").unwrap();
    let note = job["note"].as_str().unwrap();
    assert!(note.contains("no passphrase is set"), "{note}");
    state
        .backup_schedule(&serde_json::json!({"passphrase": "a-backup-passphrase"}))
        .unwrap();
    state.backup_now().unwrap();
    let l = said(&site, backup);
    assert_eq!(l.len(), 2, "{l:?}");
    assert_eq!(l[1]["over"], true);
    site.stop();
}

/// The backups' and the restores' status read by the host on a new site: as the API's
/// status has them, nothing run yet. Without the API both are refused.
#[test]
fn a_new_sites_backups_and_restores_are_read_by_the_host() {
    let dir = idn_common::testing::TempDir::new("idn-sm-backups-status");
    let site = cloud_site(&dir);
    let s = site.backups_status().expect("with the API");
    let b = &s["backups"];
    assert_eq!(b["on"], false);
    assert_eq!(b["passphrase_set"], false);
    assert!(b["last_at"].is_null() && b["sent_at"].is_null(), "{b}");
    assert_eq!(b["files"], serde_json::json!([]));
    assert_eq!(s["cloud"]["on"], false);
    let r = site.restore_status().expect("with the API");
    let none = serde_json::json!({"site": {"running": null, "last": null}, "machines": {}});
    assert_eq!(r, none);
    let state = &site.api.as_ref().expect("its API serves").state;
    let http = state.status_for(crate::users::ADMIN, Some(crate::users::Role::Admin));
    assert_eq!(http["backups"], *b);
    assert_eq!(http["cloud"]["restore"], r);
    let keys = |v: &serde_json::Value| -> Vec<String> {
        v.as_object().expect("an object").keys().cloned().collect()
    };
    assert_eq!(keys(&http["cloud"]), keys(&s["cloud"]));
    site.stop();

    let dir = idn_common::testing::TempDir::new("idn-sm-backups-status-no-api");
    let site = start(
        Config {
            discovery_port: idn_common::testing::test_port(),
            announce: false,
            ..Config::new(dir.to_path_buf())
        },
        |_| {},
    )
    .expect("it starts");
    for r in [site.backups_status(), site.restore_status()] {
        assert_eq!(r.unwrap_err().code, crate::Code::NotRunning);
    }
    site.stop();
}

/// A backup schedule with a field it doesn't have, or a value of another kind, is refused and
/// nothing of it is set: it was answered as done.
#[test]
fn a_backup_schedule_with_an_unknown_field_is_refused() {
    let dir = idn_common::testing::TempDir::new("idn-sm-schedule-unknown");
    let site = cloud_site(&dir);
    let state = &site.api.as_ref().expect("its API serves").state;
    let before = state.backups_state();
    for (asked, named) in [
        (serde_json::json!({"every_hours": 12, "evry": 1}), "evry"),
        (serde_json::json!({"keep": 5, "on": "perhaps"}), "on"),
        (serde_json::json!({"keep": 5, "location": 7}), "location"),
        (serde_json::json!({"every_hours": "12"}), "every_hours"),
        (serde_json::json!({"keep": 0}), "keep"),
    ] {
        let e = state.backup_schedule(&asked).unwrap_err();
        assert_eq!(e.code, idn_common::code::Code::BadRequest, "{asked}");
        assert!(e.text.contains(named), "{asked}: {}", e.text);
        assert_eq!(state.backups_state(), before, "{asked}");
    }
    site.stop();
}

/// `BackupSchedule` with nothing set only reads: it answers the schedule, and writes no
/// file, no audit line and no log line, and sends nothing before its time.
#[test]
fn a_backup_schedule_with_nothing_set_changes_nothing() {
    let dir = idn_common::testing::TempDir::new("idn-sm-schedule-read");
    let site = cloud_site(&dir);
    let state = &site.api.as_ref().expect("its API serves").state;
    let file = dir.join("site").join(crate::backups::SCHEDULE_FILE);
    let ask = || {
        let nothing = crate::typed::SiteCommand::BackupSchedule {
            on: None,
            every_hours: None,
            keep: None,
            location: None,
            folder: None,
            passphrase: None,
        };
        site.run("admin", &nothing).expect("the schedule")
    };
    let noted = || {
        let audit = state.users.audit_log(100);
        let audited = audit.iter().filter(|e| e["action"] == "backup_schedule");
        let log = state.log.lock_ok();
        let logged = log.iter().filter(|l| l.contains("backups: "));
        (audited.count(), logged.count())
    };
    // A new site: the defaults, and no file made of them.
    let before = noted();
    let a = ask();
    assert_eq!(a["ok"], true);
    assert_eq!(a["backups"], state.backups_state());
    assert_eq!(a["backups"]["every_hours"], 24);
    assert!(!file.exists(), "nothing is written");
    assert_eq!(noted(), before);
    // One set, with a backup owed to the location, tried a moment ago.
    let out = dir.join("out");
    std::fs::create_dir(&out).unwrap();
    state
        .storage_command(
            "storage.location_add",
            &serde_json::json!({"id": "loc-1", "name": "Copies",
                "remote": {"kind": "folder", "path": out}}),
        )
        .unwrap();
    state
        .backup_schedule(&serde_json::json!({"every_hours": 12, "location": "loc-1",
            "passphrase": "a-backup-passphrase"}))
        .unwrap();
    idn_common::testing::wait_for("the first round", Duration::from_secs(30), || {
        state.backups_state()["unsent"] == false
    });
    let mut s: serde_json::Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    s["unsent"] = true.into();
    s["send_tries"] = 5.into();
    s["send_tried_at"] = idn_common::epoch::secs().into();
    idn_common::fsutil::write_private(&file, s.to_string().as_bytes()).unwrap();
    let kept = std::fs::read(&file).unwrap();
    let before = noted();
    let a = ask();
    assert_eq!(a["backups"], state.backups_state());
    assert_eq!(a["backups"]["every_hours"], 12);
    assert_eq!(a["backups"]["passphrase_set"], true);
    assert!(!a.to_string().contains("a-backup-passphrase"));
    // (The sending thread looks every 2 s for a send asked for: a try would be written down.)
    std::thread::sleep(Duration::from_millis(2500));
    assert_eq!(std::fs::read(&file).unwrap(), kept, "the schedule's file");
    assert_eq!(noted(), before);
    site.stop();
}

/// A machine that holds nothing is sent no plan, and is handed the sign-in with a restore
/// alone; the answer to who asked says nothing of it.
#[test]
fn a_machine_with_nothing_is_handed_the_sign_in_with_its_restore() {
    let machine = Arc::new(CloudMachine::default());
    let (dir, site, fp) = with_cloud_backup("idn-sm-cloud-restore-new", machine.clone(), None);
    let state = &site.api.as_ref().expect("its API serves").state;
    cloud_until(&site, "the machine told there is no plan for it", &|| {
        machine
            .sent()
            .iter()
            .any(|b| b.get("plan").is_some_and(serde_json::Value::is_null))
    });
    let answer = state
        .cloud_backup_restore(&serde_json::json!({
            "do": "start", "job": "library", "machine": fp, "mode": "merge"}))
        .unwrap();
    let copies = dir.join("copies").to_string_lossy().into_owned();
    assert!(!answer.to_string().contains(&copies), "{answer}");
    let sent = machine.sent();
    let restores: Vec<_> = sent.iter().filter(|b| b["restore"].is_object()).collect();
    assert_eq!(restores.len(), 1);
    // (The machine may not have the location yet.)
    let theirs = idn_storage::Storage::at(&dir.join("theirs"));
    let plan = idn_cloud::Plan::from_json(&restores[0]["restore"]["plan"], &theirs).unwrap();
    assert_eq!(plan.folder, "Church");
    assert!(plan.machine.starts_with("Stage PC ("), "{}", plan.machine);
    assert_eq!(plan.location.remote.to_json()["path"], copies);
    assert!(
        sent.iter().all(|b| !b["plan"].is_object()),
        "a plan to keep: {sent:?}"
    );
    site.stop();
}

/// A lost machine's copy is restored onto another, and its folder given to that one: the
/// plan it is sent copies there from then on. A machine that is connected keeps its own.
#[test]
fn a_machine_takes_the_place_of_a_lost_one() {
    let machine = Arc::new(CloudMachine {
        library: true,
        ..Default::default()
    });
    let (_dir, site, fp) = with_cloud_backup("idn-sm-cloud-adopt", machine.clone(), None);
    let state = &site.api.as_ref().expect("its API serves").state;
    let lost = "Old PC (aa11bb)";
    let last_plan = || {
        let sent = machine.sent();
        let last = sent.iter().rev().find(|b| b["plan"].is_object());
        last.map(|b| b["plan"]["machine"].as_str().unwrap().to_owned())
    };
    cloud_until(&site, "the machine's own folder", &|| {
        last_plan().is_some_and(|f| f.starts_with("Stage PC ("))
    });
    // Its copy, asked for with the machine it is of; a folder is named on a machine only.
    let look = |more: serde_json::Value| {
        let mut v = serde_json::json!({"job": "library", "machine": fp, "from": lost});
        for (k, x) in more.as_object().unwrap() {
            v[k] = x.clone();
        }
        state.restore_preview(&v)
    };
    look(serde_json::json!({})).unwrap();
    let asked = machine
        .sent()
        .into_iter()
        .find(|b| b["restore"].is_object())
        .unwrap();
    assert_eq!(asked["restore"]["do"], "look");
    assert_eq!(asked["restore"]["from"], lost);
    let e = look(serde_json::json!({"to": "/srv/x"})).unwrap_err();
    assert!(e.text.starts_with("to:"), "{e}");
    let adopt = |old: &str, machine: &str| {
        state.restore_adopt_machine(&serde_json::json!({"old_folder": old, "machine": machine}))
    };
    let other = idn_open_protocol::trust::pki::KeyFile::generate().unwrap();
    site.authority()
        .enrol_approved(&other.spki(), "Lobby", "app")
        .unwrap();
    let e = adopt(lost, "nobody").unwrap_err();
    assert!(e.text.starts_with("machine:"), "{e}");
    let its = format!("Lobby ({})", other.fingerprint()[..6].to_lowercase());
    let e = adopt(&its, &fp).unwrap_err();
    assert!(e.text.contains("is connected"), "{e}");
    let r = adopt(lost, &fp).unwrap();
    assert_eq!(
        (r["machine"].as_str(), &r["folder"]),
        (Some(&*fp), &lost.into())
    );
    assert!(r["was"].as_str().unwrap().starts_with("Stage PC ("), "{r}");
    cloud_until(&site, "the lost machine's folder", &|| {
        last_plan().as_deref() == Some(lost)
    });
    site.stop();
}

/// A new Site Manager takes the place of a lost one from what a destination holds alone:
/// listed, its newest backup staged with the passphrase, the lost one's site at the next
/// start, its folder in the destination still its own, nothing to type in again with the
/// recovery file.
#[test]
fn a_new_site_manager_takes_the_place_of_a_lost_one() {
    let d = idn_common::testing::TempDir::new("idn-sm-take-place");
    let cfg = |dir: &str| Config {
        discovery_port: idn_common::testing::test_port(),
        api_port: Some(idn_common::testing::test_port()),
        announce: false,
        ..Config::new(d.join(dir))
    };
    let copies = d.join("copies");
    std::fs::create_dir_all(&copies).unwrap();
    let remote = serde_json::json!({"kind": "folder", "path": copies});
    let a = start(cfg("a"), |_| {}).expect("A starts");
    let site_a = a.authority().ca_fingerprint();
    let recovery = {
        let state = &a.api.as_ref().unwrap().state;
        for (id, name, remote) in [
            ("loc-copies", "Copies", remote.clone()),
            (
                "loc-store",
                "Store",
                serde_json::json!({"kind": "s3", "endpoint": "https://s3.example.invalid",
                    "bucket": "media", "access_key": "AKIAEXAMPLEKEY7890",
                    "secret_key": "s3-secret-example-0123456789"}),
            ),
        ] {
            state
                .storage_command(
                    "storage.location_add",
                    &serde_json::json!({"id": id, "name": name, "remote": remote}),
                )
                .unwrap();
        }
        state
            .cloud_backup(&serde_json::json!({"on": true, "location": "loc-copies"}))
            .unwrap();
        let r = state
            .storage_command(
                "storage.recovery_export",
                &serde_json::json!({"passphrase": "a-backup-passphrase"}),
            )
            .unwrap();
        r["data"].as_str().unwrap().to_owned()
    };
    let settings = d.join("a").join("cloud-backup.json");
    let folder = {
        let v: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&settings).unwrap()).unwrap();
        v["machines"][&site_a].as_str().unwrap().to_owned()
    };
    let backup = a.backup("a-backup-passphrase").unwrap();
    a.stop();
    let there = copies.join("IDN/site").join(&folder).join("current");
    std::fs::create_dir_all(&there).unwrap();
    let name = "site-backup-o-1-20300102-030405.idnsite";
    std::fs::write(there.join(name), &backup).unwrap();
    // The new one: nothing set up.
    let b = start(cfg("b"), |_| {}).expect("B starts");
    let state = &b.api.as_ref().unwrap().state;
    state
        .restore_sources(&serde_json::json!({"remote": remote}))
        .unwrap();
    idn_common::testing::wait_for("the list", Duration::from_secs(60), || {
        state.restore_sources_state()["sources"]["running"].is_null()
    });
    let l = state.restore_sources_state()["sources"]["last"].clone();
    let listed = l["copies"].as_array().unwrap();
    assert!(
        listed
            .iter()
            .any(|c| c["kind"] == "site" && c["machine"] == *folder),
        "{l}"
    );
    let take = |pass: &str, backups: &str| {
        let r = state.restore_take_place(&serde_json::json!({"recovery": recovery,
            "name": "Copies", "from": folder, "passphrase": pass, "backup_passphrase": backups}))?;
        assert_eq!(r["ok"], true);
        let now = || state.restore_sources_state()["take_place"].clone();
        idn_common::testing::wait_for("its end", Duration::from_secs(60), || {
            now()["running"].is_null()
        });
        Ok::<_, String>(now()["last"].clone())
    };
    let e = take("another-passphrase", "").unwrap_err();
    assert!(!e.contains("another-passphrase"), "{e}");
    // What goes wrong once it runs is in its state; nothing of it is left here.
    let r = take("a-backup-passphrase", "another-passphrase").unwrap();
    let e = r["error"].as_str().unwrap();
    assert!(!e.is_empty() && !e.contains("another-passphrase"), "{r}");
    assert!(r["restart"].is_null());
    assert!(state.storage.here.locations().is_empty());
    // The lost site's backup is not among this one's until it is staged.
    let here = state.backups_folder().join(name);
    assert!(!here.exists());
    let r = take("a-backup-passphrase", "").unwrap();
    assert!(here.is_file() && !state.backups_folder().join("taking-over").exists());
    assert_eq!((&r["restart"], &r["file"]), (&true.into(), &name.into()));
    assert_eq!(
        (&r["error"], &r["folder_known"]),
        (&"".into(), &true.into())
    );
    // One entered between that and the restart is kept.
    state
        .storage_command(
            "storage.location_add",
            &serde_json::json!({"id": "loc-late", "name": "Late", "remote": remote}),
        )
        .unwrap();
    b.stop();
    let b = start(cfg("b"), |_| {}).expect("B starts again");
    assert_eq!(b.authority().ca_fingerprint(), site_a);
    let state = &b.api.as_ref().unwrap().state;
    // Nothing is typed in again: the locations came with the recovery file, sealed with this
    // machine's key now, and the cloud backup goes on where it did, in the same folder.
    let c = state.cloud_state();
    assert_eq!(
        (&c["on"], &c["location"]),
        (&true.into(), &"loc-copies".into())
    );
    assert_eq!(c["location_error"], "");
    assert_eq!(c["machine"], folder);
    let all = state.storage.here.locations();
    let secrets = all.get("loc-store").unwrap().remote.to_json();
    assert_eq!(secrets["secret_key"], "s3-secret-example-0123456789");
    assert_eq!(all.get("loc-late").unwrap().name, "Late");
    // The scheduled backups go on with the passphrase given.
    assert_eq!(state.backups_state()["passphrase_set"], true);
    b.stop();
}

/// A site's backup restored onto another machine: the locations entered there before and
/// after it was staged are the ones the site has then, not the backup's, whose sign-ins only
/// the lost machine could open.
#[test]
fn a_restored_site_keeps_the_locations_entered_on_the_new_machine() {
    let d = idn_common::testing::TempDir::new("idn-sm-restore-locations");
    let cfg = |dir: &str| Config {
        discovery_port: idn_common::testing::test_port(),
        api_port: Some(idn_common::testing::test_port()),
        announce: false,
        ..Config::new(d.join(dir))
    };
    let add = |h: &Handle, id: &str, key: &str| {
        let state = &h.api.as_ref().unwrap().state;
        let v = serde_json::json!({"id": id, "name": id, "remote": {"kind": "s3",
            "endpoint": "https://s3.example.invalid", "bucket": "media",
            "access_key": "AKIAEXAMPLEKEY7890", "secret_key": key}});
        state.storage_command("storage.location_add", &v).unwrap();
    };
    let a = start(cfg("a"), |_| {}).expect("A starts");
    for id in ["loc-1", "loc-2", "loc-3"] {
        add(&a, id, "the-lost-machines-key");
    }
    let site_a = a.authority().ca_fingerprint();
    let backup = a.backup("a-backup-passphrase").unwrap();
    a.stop();
    let b = start(cfg("b"), |_| {}).expect("B starts");
    add(&b, "loc-1", "entered-before-it");
    b.stage_restore(&backup, "a-backup-passphrase", false, false)
        .unwrap();
    add(&b, "loc-2", "entered-after-it");
    b.stop();
    let b = start(cfg("b"), |_| {}).expect("B starts again");
    assert_eq!(b.authority().ca_fingerprint(), site_a);
    let state = &b.api.as_ref().unwrap().state;
    let all = state.storage.here.locations();
    let key = |id: &str| all.get(id).unwrap().remote.to_json()["secret_key"].clone();
    assert_eq!(key("loc-1"), "entered-before-it");
    assert_eq!(key("loc-2"), "entered-after-it");
    assert!(all.listed("loc-3").is_some_and(|l| l.location.is_err()));
    b.stop();
}

/// Backups are made on time while one is sent for ever; what goes to a place left behind is
/// let go of; none is begun while transfers are paused, and it goes there after.
#[test]
fn a_send_that_never_ends_holds_up_no_backup() {
    let d = idn_common::testing::TempDir::new("idn-sm-slow-send");
    let out = d.join("out");
    std::fs::create_dir(&out).unwrap();
    let site = start(
        Config {
            discovery_port: idn_common::testing::test_port(),
            api_port: Some(idn_common::testing::test_port()),
            announce: false,
            ..Config::new(d.join("sm"))
        },
        |_| {},
    )
    .expect("it starts");
    let state = &site.api.as_ref().unwrap().state;
    let storage = |cmd: &str, v: serde_json::Value| state.storage_command(cmd, &v).unwrap();
    // (So slow that the first piece is waited for longer than the test lives.)
    storage(
        "storage.location_add",
        serde_json::json!({"id": "loc-1", "name": "Slow", "limit": "100B",
            "remote": {"kind": "folder", "path": out}}),
    );
    state
        .backup_schedule(
            &serde_json::json!({"on": true, "every_hours": 1, "location": "loc-1",
            "folder": "one", "passphrase": "a-backup-passphrase"}),
        )
        .unwrap();
    let names = |folder: &std::path::Path| -> Vec<String> {
        std::fs::read_dir(folder)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect()
    };
    let whole = |folder: &str| {
        let l = names(&out.join(folder));
        l.iter().filter(|n| n.ends_with(".idnsite")).count()
    };
    let until = |what: &str, done: &dyn Fn() -> bool| {
        idn_common::testing::wait_for(what, Duration::from_secs(60), done);
    };
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (step, look) = (Duration::from_millis(20), Duration::from_millis(50));
    crate::backups::begin_every(state, stop.clone(), step, look).unwrap();
    let on_its_way = || {
        names(&out.join("one"))
            .iter()
            .any(|n| n.ends_with(".partial"))
    };
    // (The first is made by the schedule itself.)
    until("the send begun", &on_its_way);
    until("the first noted", &|| {
        state.backups_state()["last_file"] != ""
    });
    // Another is due, as if the hour had passed.
    let file = d.join("sm").join(crate::backups::SCHEDULE_FILE);
    let mut s: serde_json::Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    s["last_ok"] = 0.into();
    s["last_at"] = 0.into();
    idn_common::fsutil::write_private(&file, s.to_string().as_bytes()).unwrap();
    let made = state.backups_folder();
    let here = || {
        let l = names(&made);
        l.iter().filter(|n| n.ends_with(".idnsite")).count()
    };
    until("the next made", &|| here() == 2);
    assert!(on_its_way() && whole("one") == 0);
    assert_eq!(state.backups_state()["unsent"], true);
    // Another folder: the one that hangs isn't waited for.
    storage(
        "storage.location_change",
        serde_json::json!({"id": "loc-1", "limit": ""}),
    );
    state
        .backup_schedule(&serde_json::json!({"location": "loc-1", "folder": "two"}))
        .unwrap();
    until("all sent", &|| state.backups_state()["unsent"] == false);
    assert_eq!((whole("one"), whole("two")), (0, 2));
    assert!(!on_its_way(), "half a file left");
    assert!(state.backups_state()["sent_at"].is_u64());
    // Paused: made, not sent, and no failure; sent once it is over.
    storage("storage.live", serde_json::json!({"mode": "pause"}));
    state.backup_now().unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!((here(), whole("two")), (3, 2));
    assert_eq!(state.backups_state()["unsent"], true);
    storage("storage.live", serde_json::json!({"mode": "resume"}));
    until("sent after it", &|| whole("two") == 3);
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    site.stop();
}

/// All that lies in a Site Manager's folder is in the one table that says what of it is
/// backed up, sent or kept to the machine.
#[test]
fn every_file_of_a_state_folder_is_in_the_table() {
    fn walk(dir: &std::path::Path, rel: &str, unknown: &mut Vec<String>) {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let rel = if rel.is_empty() {
                name
            } else {
                format!("{rel}/{name}")
            };
            if e.path().is_dir() {
                walk(&e.path(), &rel, unknown);
            } else if idn_open_protocol::state_table::marks_of(&rel).is_none() {
                unknown.push(rel);
            }
        }
    }
    let (dir, site) = with_link("idn-sm-state-table");
    let state = &site.api.as_ref().unwrap().state;
    let copies = idn_common::testing::TempDir::new("idn-sm-state-table-copies");
    state
        .storage_command(
            "storage.location_add",
            &serde_json::json!({"id": "loc-1", "name": "Copies",
                "remote": {"kind": "folder", "path": copies.path()}}),
        )
        .unwrap();
    state
        .cloud_backup(&serde_json::json!({"on": true, "location": "loc-1"}))
        .unwrap();
    let mut unknown = Vec::new();
    walk(&dir, "", &mut unknown);
    site.stop();
    walk(&dir, "", &mut unknown);
    assert_eq!(unknown, Vec::<String>::new());
    // Those made only later, or on another machine.
    for name in [
        crate::users::AUDIT_FILE,
        crate::journal::LATE_FILE,
        crate::backups::THIS_MACHINE,
        crate::backups::OWN_SERVICES,
        crate::backups::PASSPHRASE_FILE,
        idn_cloud::sealed::KEY_FILE,
        idn_cloud::runner::COPY_WORK,
        idn_storage::locations::FILE,
        idn_storage::WORK_DIR,
        crate::storage::MACHINES_FILE,
        crate::storage::ORDERS_FILE,
        idn_cloud::runner::RESTORE_FILE,
        idn_cloud::runner::CHECK_FILE,
    ] {
        assert!(
            idn_open_protocol::state_table::marks_of(name).is_some(),
            "{name}"
        );
    }
}

/// A part of the stop that is held up is waited for only so long, and goes on by itself;
/// one that ends is not waited for longer than it takes, a panic in it included.
#[test]
fn a_part_held_up_does_not_hold_the_stop() {
    use super::handle::done_by;
    use std::time::Instant;
    let (go, held) = std::sync::mpsc::channel::<()>();
    let from = Instant::now();
    let part = Box::new(move || {
        let _ = held.recv();
    });
    assert!(!done_by(from, part));
    assert!(from.elapsed() < Duration::from_secs(10));
    drop(go);
    let until = Instant::now() + Duration::from_secs(60);
    assert!(done_by(until, Box::new(|| {})));
    assert!(done_by(until, Box::new(|| panic!("a part that panics"))));
    assert!(Instant::now() < until);
}

/// A Site Manager alone, on ports of its own.
fn alone(dir: &std::path::Path) -> Config {
    Config {
        discovery_port: idn_common::testing::test_port(),
        announce: false,
        ..Config::new(dir)
    }
}

/// A `say` that panics ends neither the start nor the events thread.
#[test]
fn a_hosts_say_that_panics_ends_nothing() {
    let dir = idn_common::testing::TempDir::new("idn-sm-host-say");
    let say = |_: String| panic!("standard error is gone");
    startup::guarded(say)("a line".into());
    let site = start(alone(&dir), say).expect("it starts");
    std::thread::sleep(Duration::from_millis(1200));
    assert!(!site.events.as_ref().unwrap().is_finished());
    site.stop();
}

/// A thread that waits for events ends as the Site Manager stops, and doesn't keep its
/// database open.
#[test]
fn an_events_reader_ends_with_the_stop() {
    let dir = idn_common::testing::TempDir::new("idn-sm-host-reader");
    let site = start(alone(&dir), |_| {}).expect("it starts");
    let reader = site.events_reader();
    let from = site.events(u64::MAX).next;
    assert!(reader.wait(from, Duration::from_millis(50)).is_some());
    let waits = std::thread::spawn({
        let reader = reader.clone();
        move || {
            let mut next = from;
            while let Some(got) = reader.wait(next, Duration::from_secs(60)) {
                next = got.next;
            }
        }
    });
    std::thread::sleep(Duration::from_millis(100));
    let t = std::time::Instant::now();
    site.stop();
    waits.join().unwrap();
    assert!(t.elapsed() < Duration::from_secs(20), "{:?}", t.elapsed());
    assert!(reader.wait(from, Duration::ZERO).is_none());
    // The folder is free again at once.
    start(alone(&dir), |_| {}).expect("it starts again").stop();
}

/// What `host::start` can't do is refused by name: an endpoint of its own in the link
/// component fails the start (and leaves the folder free), a blank key the link alone.
#[test]
fn an_endpoint_and_a_blank_key_are_refused() {
    let dir = idn_common::testing::TempDir::new("idn-sm-host-refused");
    let http = "127.0.0.1:0".parse().unwrap();
    let mut link = LinkComponent::new(http, "test-key-0123456789abcdef0123456789");
    link.server.endpoint = Some(Default::default());
    let cfg = |link| Config {
        link: Some(link),
        ..alone(&dir)
    };
    let e = start(cfg(link), |_| {}).err().expect("refused");
    assert!(e.to_string().contains("endpoint"), "{e}");
    let site = start(cfg(LinkComponent::new(http, "  ")), |_| {}).expect("the site runs");
    assert!(site.link().is_none());
    let why = site.link_error().expect("the link doesn't");
    assert!(why.contains("key"), "{why}");
    site.stop();
}
