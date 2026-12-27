//! The LAN's API and the link component's: the same answers on both, one audit, one event
//! log, and who may ask for what.

use super::*;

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

/// The metrics are given for the metrics token only, sent as a bearer token: not for none, an
/// empty one, another, one in the address or a signed-in administrator. A new token ends the
/// one before, and turned off none opens them.
#[test]
fn the_metrics_open_for_the_newest_metrics_token_alone() {
    use crate::typed::SiteCommand;
    let (dir, site) = with_link("idn-sm-metrics-token");
    let state = &site.api.as_ref().expect("the LAN API").state;
    let ask = |headers: &[(&str, &str)], query: &str| {
        let a = state.serve(crate::web::Request {
            method: "GET".into(),
            path: "/metrics".into(),
            query: query.into(),
            headers: headers
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
            body: Vec::new(),
            peer: std::net::IpAddr::from([192, 0, 2, 7]),
            tls: true,
        });
        (
            a.status.to_string(),
            String::from_utf8_lossy(&a.body).into_owned(),
        )
    };
    let bearer = |t: &str| {
        let (status, body) = ask(&[("authorization", &format!("Bearer {t}"))], "");
        assert_eq!(
            status.starts_with("200"),
            body.contains("# TYPE "),
            "{status}"
        );
        status
    };
    let new = || {
        let action = SiteCommand::MetricsToken {
            action: "new".into(),
        };
        let v = site.run("admin", &action).expect("a token");
        v["token"].as_str().expect("the token").to_owned()
    };
    // (A machine of the site, so there is something to tell.)
    let key = idn_open_protocol::trust::pki::KeyFile::generate().unwrap();
    site.authority()
        .enrol_approved(&key.spki(), "booth", "app")
        .unwrap();
    // Never made: nothing opens them.
    assert!(ask(&[], "").0.starts_with("401"));
    assert!(bearer("").starts_with("401"));

    let first = new();
    assert!(bearer(&first).starts_with("200"));
    let on_disk = std::fs::read_to_string(dir.join("metrics-token")).unwrap();
    assert!(!on_disk.contains(&first), "its hash alone is kept");
    assert!(bearer(on_disk.trim()).starts_with("401"));
    let sid = state.sessions.create_for("admin");
    let cookie = format!("idn_site={sid}");
    for (headers, query) in [
        (vec![], String::new()),
        (vec![], format!("token={first}")),
        (
            vec![("cookie", cookie.as_str()), ("x-idn-node", "1")],
            String::new(),
        ),
    ] {
        let (status, _) = ask(&headers, &query);
        assert!(status.starts_with("401"), "{status}");
    }
    assert!(bearer("").starts_with("401"));
    assert!(bearer("another").starts_with("401"));

    let second = new();
    assert!(bearer(&first).starts_with("401"), "the one before is over");
    assert!(bearer(&second).starts_with("200"));
    let off = SiteCommand::MetricsToken {
        action: "off".into(),
    };
    site.run("admin", &off).expect("off");
    assert!(bearer(&second).starts_with("401"));
    assert!(bearer("").starts_with("401"));
    site.stop();
}

/// A request's payload is an operator's to read, wherever its event is: in the link's
/// `/api/events`, the LAN API's recent list and what a push channel sends. A viewer is told
/// that it came.
#[test]
fn a_requests_payload_is_hidden_from_a_viewer_everywhere() {
    use crate::typed::{SiteCommand, TokenAud};
    let (_dir, site) = with_link("idn-sm-hidden-payloads");
    let link = site.link().expect("the link component runs");
    link.journal(serde_json::json!({
        "event": "request", "request": "ab", "item_type": "recipe", "name": "Batch 1",
        "payload": {"pin": "very-secret"},
    }));
    let read_by = |list: &serde_json::Value, sees: bool| {
        let list = list.as_array().unwrap_or_else(|| panic!("a list: {list}"));
        let ev = list
            .iter()
            .find(|e| e["event"] == "request")
            .expect("the request's event");
        assert_eq!(ev["item_type"], "recipe");
        assert_eq!(ev["payload"]["pin"] == "very-secret", sees, "{ev}");
        assert_eq!(ev["payload_hidden"] == true, !sees, "{ev}");
        assert_eq!(ev.to_string().contains("very-secret"), sees, "{ev}");
    };
    let http = site.link_http().expect("its HTTP port");
    let aud = TokenAud {
        engine: crate::tokens::SITE_API.into(),
        machine: None,
    };
    for (scope, sees) in [("read", false), ("control", true)] {
        let t = site
            .issue_token("hostapp:x", &aud, scope, Some(Duration::from_secs(600)))
            .expect("a token");
        let (status, v) = link_http(http, "GET", "/api/events", t["token"].as_str(), "");
        assert_eq!(status, 200, "{v}");
        read_by(&v["events"], sees);
    }
    for (name, role, sees) in [("viv", "viewer", false), ("ollie", "operator", true)] {
        let user = SiteCommand::User {
            action: "set".into(),
            name: name.into(),
            role: Some(role.into()),
            password: Some("a-long-password".into()),
        };
        site.run("admin", &user).unwrap();
        for path in [
            "/api/v1/events/recent",
            "/api/v1/events/recent?after=0&limit=500",
        ] {
            let (status, v) = lan_api(&site, "GET", path, name, "");
            assert_eq!(status, 200, "{path}: {v}");
            read_by(&v, sees);
        }
    }
    for sees in [false, true] {
        let pushed = link.site_journal().pushed(&mut 0, sees);
        let pushed: Vec<serde_json::Value> = pushed
            .iter()
            .map(|m| serde_json::from_str(m).unwrap())
            .collect();
        read_by(&pushed.into(), sees);
    }
    site.stop();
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
