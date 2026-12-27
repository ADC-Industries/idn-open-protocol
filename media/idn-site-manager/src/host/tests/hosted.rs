//! A site hosted in this process from its start to its stop: the typed commands, the cloud
//! backup, Voice, the shared front and the push channel.

use super::hosted_events::events_health_and_callers;
use super::tokens::tokens_by_role;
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
