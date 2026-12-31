use super::*;
use std::cell::RefCell;

/// Notes which way a join went, and with what.
#[derive(Default)]
struct Noted(RefCell<Vec<(&'static str, String)>>);

impl Joins for Noted {
    fn by_token(&self, token: &str) -> io::Result<()> {
        self.0.borrow_mut().push(("token", token.to_owned()));
        Ok(())
    }

    fn by_code(&self, code: &str) -> io::Result<()> {
        self.0.borrow_mut().push(("code", code.to_owned()));
        Ok(())
    }
}

/// The panel and the programs take a token or a code for what it looks like, in either
/// field, the token's first; the same words from both doors are the same join.
#[test]
fn the_panel_and_the_programs_join_the_same_way() {
    let token = |t: &str| Join::Token(t.into());
    let code = |c: &str| Join::Code(c.into());
    for (given_token, given_code, want) in [
        (Some(" IDNJ1-AB "), None, token("IDNJ1-AB")),
        (None, Some("IDNJ1-AB"), token("IDNJ1-AB")),
        (Some("482913"), None, code("482913")),
        (Some("  "), Some(" 482 913 "), code("482 913")),
        (Some("IDNJ1-AB"), Some("482 913"), token("IDNJ1-AB")),
        (None, None, code("")),
    ] {
        let mut m = Element::new("site_join");
        let mut v = json!({});
        for (k, given) in [("token", given_token), ("code", given_code)] {
            if let Some(given) = given {
                m = m.with_attr(k, given);
                v[k] = given.into();
            }
        }
        assert_eq!(Join::of_program(&m).unwrap(), want);
        assert_eq!(Join::of_panel(v.to_string().as_bytes()).unwrap(), want);
    }
}

/// The local API's fields are what their names say, and one is needed.
#[test]
fn the_local_api_joins_by_the_field_given() {
    let named = |t: Option<&str>, c: Option<&str>| {
        Join::as_named(t.map(str::to_owned), c.map(str::to_owned))
    };
    assert_eq!(
        named(Some(" 482913 "), Some("1")).unwrap(),
        Join::Token("482913".into())
    );
    assert_eq!(
        named(Some(" "), Some("IDNJ1-AB")).unwrap(),
        Join::Code("IDNJ1-AB".into())
    );
    let e = named(None, Some(" ")).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
    assert_eq!(e.to_string(), "token (IDNJ1-…) or code: how to join");
}

#[test]
fn a_join_goes_by_its_token_or_its_code() {
    let by = Noted::default();
    Join::Token("IDNJ1-AB".into()).join(&by).unwrap();
    Join::Code("482 913".into()).join(&by).unwrap();
    assert_eq!(
        *by.0.borrow(),
        [
            ("token", "IDNJ1-AB".to_owned()),
            ("code", "482 913".to_owned())
        ]
    );
}

/// What each door reads of the request a computer is asked to link with, and the refusal
/// each gives for one it can't use.
#[test]
fn a_computer_to_link_is_named_by_address_or_host() {
    let addr = |s: &str| AskPair(s.parse().unwrap());
    assert_eq!(
        AskPair::of_panel(br#"{"addr": "10.0.0.7", "port": 29251}"#).unwrap(),
        addr("10.0.0.7:29251")
    );
    let m = Element::new("pair_request")
        .with_attr("addr", "10.0.0.7")
        .with_attr("port", "29251");
    assert_eq!(AskPair::of_program(&m).unwrap(), addr("10.0.0.7:29251"));
    // Nothing given: the panel says it found none, a program what to give.
    assert_eq!(
        AskPair::of_panel(b"{}").unwrap_err(),
        crate::pairs::not_looked_up()
    );
    assert_eq!(
        AskPair::of_program(&Element::new("pair_request")).unwrap_err(),
        Code::BadRequest.why("addr and port, or host: the computer to ask")
    );
}

/// The panel gives a receiver's routes together, a program one.
#[test]
fn routes_are_read_from_both_doors() {
    let body = br#"{"receiver": " Desk ", "changes": [{"ch": 0, "tx": "Mic", "tx_ch": 3},
        {"ch": 1, "tx": ""}]}"#;
    let SetRoutes(l) = SetRoutes::of_panel(body).unwrap();
    assert_eq!(l.len(), 2);
    assert_eq!((l[0].receiver.as_str(), l[0].ch), ("Desk", 0));
    assert_eq!(l[0].to, Some(("Mic".to_owned(), 3)));
    assert_eq!((l[1].ch, &l[1].to), (1, &None));
    for bad in [
        r#"{"receiver": "Desk", "changes": []}"#,
        r#"{"receiver": "Desk", "changes": [{"ch": 256}]}"#,
        r#"{"changes": [{"ch": 1}]}"#,
        "not JSON",
    ] {
        let e = SetRoutes::of_panel(bad.as_bytes()).err().unwrap();
        assert_eq!(e.code, Code::BadRequest, "{bad}");
    }
    let m = Element::new("route")
        .with_attr("receiver", "Desk")
        .with_attr("ch", "1");
    let SetRoutes(l) = SetRoutes::of_program(&m).unwrap();
    assert_eq!((l.len(), l[0].ch, &l[0].to), (1, 1, &None));
}

/// An answer in both doors' forms.
#[test]
fn an_answer_is_said_in_each_doors_form() {
    assert_eq!(().json().to_string(), r#"{"ok":true}"#);
    let e = ().element("7");
    assert_eq!((e.name.as_str(), e.attr("id")), ("ok", Some("7")));
    let asked = PairAsked {
        name: "STAGE".into(),
        code: "482913".into(),
    };
    assert_eq!(
        asked.json(),
        json!({"ok": true, "name": "STAGE", "code": "482913"})
    );
    let e = asked.element("8");
    assert_eq!(e.name, "ok");
    assert_eq!(
        (e.attr("id"), e.attr("name"), e.attr("code")),
        (Some("8"), Some("STAGE"), Some("482913"))
    );
    let none = PairsFound(Vec::new());
    assert_eq!(none.json(), json!({"ok": true, "machines": []}));
    assert_eq!(none.element("9").name, "machines");
}

// ---- the table

/// The operation's doors as words: the panel's and the local API's `METHOD path` (a
/// command by its name alone), the programs' requests.
fn doors(o: &Operation) -> [Vec<String>; 3] {
    let method = |m: MethodFilter| {
        [
            (MethodFilter::GET, "GET"),
            (MethodFilter::POST, "POST"),
            (MethodFilter::PUT, "PUT"),
            (MethodFilter::DELETE, "DELETE"),
        ]
        .into_iter()
        .find(|(f, _)| *f == m)
        .expect("a method the table uses")
        .1
    };
    [
        o.panel
            .iter()
            .map(|d| match d.at {
                PanelAt::Command(name) => name.to_owned(),
                PanelAt::Call(m, path) => format!("{m} {path}"),
            })
            .collect(),
        o.local
            .iter()
            .map(|d| format!("{} {}", method(d.method), d.path))
            .collect(),
        o.program.iter().map(|d| d.name.to_owned()).collect(),
    ]
}

/// An operation as pinned: (name, the panel's doors, the local API's, the programs').
type Row<'a> = (&'a str, &'a [&'a str], &'a [&'a str], &'a [&'a str]);

/// Each operation has the doors it is said to have: a door added, renamed or lost shows
/// up here.
#[test]
fn every_operation_has_its_doors() {
    // Those on more than one door, or named otherwise there.
    let shared: &[Row<'_>] = &[
        (
            "status",
            &["GET /api/v1/status", "GET /api/v1/state"],
            &["GET /status"],
            &["status"],
        ),
        (
            "settings",
            &["settings"],
            &["GET /settings", "PUT /settings/node"],
            &["set"],
        ),
        ("route", &["route"], &[], &["route"]),
        (
            "receiver_latency",
            &["receiver_latency"],
            &[],
            &["receiver_latency"],
        ),
        (
            "levels",
            &["GET /api/v1/levels"],
            &[],
            &["levels", "get_levels"],
        ),
        ("retry", &["retry"], &[], &["retry"]),
        ("update_check", &["update/check"], &[], &["update_check"]),
        ("audio_apps", &["apps/find"], &[], &["audio_apps"]),
        ("logs", &["GET /api/v1/logs"], &[], &["log", "log_file"]),
        ("site_join", &["site/join"], &["POST /join"], &["site_join"]),
        (
            "site_leave",
            &["site/leave"],
            &["POST /leave"],
            &["site_leave"],
        ),
        ("site_confirm", &["site/confirm"], &[], &["site_confirm"]),
        ("site_switch", &["site/switch"], &[], &["site_switch"]),
        ("site_forget", &["site/forget"], &[], &["site_forget"]),
        ("pair_find", &["pairs/find"], &[], &["pair_find"]),
        ("pair_request", &["pairs/request"], &[], &["pair_request"]),
        ("pair_confirm", &["pairs/confirm"], &[], &["pair_confirm"]),
        ("pair_answer", &["pairs/answer"], &[], &["pair_answer"]),
        ("pair_remove", &["pairs/remove"], &[], &["pair_remove"]),
        ("events", &["GET /api/v1/events"], &[], &["notices"]),
        ("faults", &["GET /api/v1/faults"], &[], &["faults"]),
    ];
    // Those of the panel alone.
    let panel: &[(&str, &str)] = &[
        ("service", "service"),
        ("vscreens", "vscreens"),
        ("drivers_install", "drivers/install"),
        ("aes67_find", "aes67/find"),
        ("sites_search", "sites/search"),
        ("site_create", "site/create"),
        ("session", "GET /api/v1/session"),
        ("login", "POST /api/v1/login"),
        ("logout", "POST /api/v1/logout"),
        ("audit", "GET /api/v1/audit"),
        ("schema", "GET /api/v1/schema"),
        ("state_schema", "GET /api/v1/state_schema"),
    ];
    // Those of the local API alone.
    let local: &[(&str, &[&str])] = &[
        ("messages", &["POST /messages"]),
        ("values", &["POST /values"]),
        ("requests", &["POST /requests"]),
        ("commands", &["GET /commands", "POST /commands/{id}"]),
        (
            "files",
            &[
                "POST /files",
                "GET /files",
                "GET /files/{id}",
                "DELETE /files/{id}",
            ],
        ),
        ("remote_chat", &["GET /remote/chat"]),
        ("remote_sessions", &["GET /remote/sessions"]),
        ("streams", &["GET /streams/{service}"]),
        (
            "settings_files",
            &[
                "PUT /settings/files/{name}",
                "DELETE /settings/files/{name}",
                "PUT /settings/files/{name}/enabled",
            ],
        ),
        (
            "settings_backup",
            &["GET /settings/backup", "POST /settings/restore"],
        ),
        (
            "secrets",
            &["PUT /secrets/{name}", "DELETE /secrets/{name}"],
        ),
        (
            "storage_locations",
            &[
                "GET /storage/locations",
                "POST /storage/locations",
                "PUT /storage/locations/{id}",
                "DELETE /storage/locations/{id}",
                "POST /storage/locations/{id}/test",
            ],
        ),
        (
            "storage_recovery_export",
            &["POST /storage/recovery_export"],
        ),
        ("storage_live", &["POST /storage/live"]),
        ("update_carrier", &["GET /update/carrier"]),
        ("webhooks", &["POST /webhooks/{name}"]),
        ("remote_worker", &["GET /remote/worker"]),
    ];
    // Those of the programs alone, each by its request's name.
    let program: &[&str] = &[
        "alert",
        "clock",
        "crash",
        "data_panel",
        "direct_path",
        "directory",
        "displays",
        "encoders",
        "endpoint",
        "folders",
        "identity",
        "key_answer",
        "key_request",
        "key_used",
        "key_withdraw",
        "library",
        "media",
        "media_send",
        "offline_desk",
        "options",
        "pair_use",
        "pairing_code",
        "pairs",
        "panel_lock",
        "panel_pin",
        "panel_token",
        "panel_unlock",
        "receiver_floor",
        "register",
        "remote_unattended",
        "restore",
        "route_state",
        "routes",
        "sas",
        "services_state",
        "sign",
        "site_hold",
        "site_transmitters",
        "sites",
        "sync_floors",
        "sync_needs",
        "unregister",
    ];
    let words = |l: &[&str]| l.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
    let mut want: BTreeMap<&str, [Vec<String>; 3]> = BTreeMap::new();
    for (name, p, l, r) in shared {
        want.insert(*name, [words(p), words(l), words(r)]);
    }
    for (name, p) in panel {
        want.insert(*name, [words(&[*p]), Vec::new(), Vec::new()]);
    }
    for (name, l) in local {
        want.insert(*name, [Vec::new(), words(l), Vec::new()]);
    }
    for name in program {
        want.insert(*name, [Vec::new(), Vec::new(), words(&[*name])]);
    }
    let mut got: BTreeMap<&str, [Vec<String>; 3]> = BTreeMap::new();
    for o in OPERATIONS {
        assert!(
            got.insert(o.name, doors(o)).is_none(),
            "{} is there twice",
            o.name
        );
    }
    for (name, doors) in &got {
        assert_eq!(want.get(name), Some(doors), "{name}");
    }
    for name in want.keys() {
        assert!(got.contains_key(name), "{name} isn't in the table");
    }
}

/// The panel's commands in the order of its schema, and who may give which.
#[test]
fn the_panels_commands_and_their_rules() {
    let names = commands::<{ count_commands() }>();
    assert_eq!(
        names,
        [
            "settings",
            "route",
            "receiver_latency",
            "service",
            "vscreens",
            "drivers/install",
            "update/check",
            "apps/find",
            "aes67/find",
            "sites/search",
            "retry",
            "pairs/find",
            "pairs/request",
            "pairs/confirm",
            "pairs/answer",
            "site/create",
            "site/join",
            "site/leave",
            "site/switch",
            "site/forget",
            "site/confirm",
            "pairs/remove",
        ]
    );
    let with = |a: PanelAccess| -> Vec<&str> {
        names
            .into_iter()
            .filter(|n| command_access(n) == Some(a))
            .collect()
    };
    assert_eq!(
        with(PanelAccess::Full),
        [
            "site/create",
            "site/join",
            "site/leave",
            "site/switch",
            "site/forget"
        ]
    );
    assert_eq!(with(PanelAccess::Unlocked), ["vscreens", "drivers/install"]);
    assert!(with(PanelAccess::Without).is_empty());
    assert_eq!(command_access("no/such"), None);
}

/// The panel's own calls in the table are answered somewhere in the panel, and only what
/// opens or ends a session needs none.
#[test]
fn the_panels_calls_are_answered() {
    let src = [
        include_str!("../../panel.rs"),
        include_str!("../../panel/front.rs"),
        include_str!("../../panel/api.rs"),
        // (The password gate all the programs share answers the login and the logout.)
        include_str!("../../../../../core/idn-web/src/sessions.rs"),
    ]
    .concat();
    let mut without = Vec::new();
    for d in OPERATIONS.iter().flat_map(|o| o.panel) {
        if let PanelAt::Call(_, path) = d.at {
            assert!(src.contains(&format!("\"{path}\"")), "{path}");
            if d.access == PanelAccess::Without {
                without.push(path);
            }
        }
    }
    assert_eq!(
        without,
        ["/api/v1/session", "/api/v1/login", "/api/v1/logout"]
    );
}

/// Every route of the local API takes the API's token, but the two with tokens of their
/// own.
#[test]
fn the_local_routes_with_tokens_of_their_own() {
    let own: Vec<&str> = OPERATIONS
        .iter()
        .flat_map(|o| o.local)
        .filter(|d| d.access == LocalAccess::OwnToken)
        .map(|d| d.path)
        .collect();
    assert_eq!(own, ["/webhooks/{name}", "/remote/worker"]);
}
