//! The hosted site's typed events, its health and the callers' addresses in the audit.

use super::*;

pub(super) fn events_health_and_callers(site: &Handle) {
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
