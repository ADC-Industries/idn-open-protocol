//! Tokens: who gets which, and what withdraws them (a user changed, a password reset).

use super::*;

pub(super) fn tokens_by_role(site: &Handle) {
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
        site.data_state(1).err(),
        site.answer_data(1, "ok", None).err(),
        site.voice_sessions().err(),
    ];
    for e in off {
        assert_eq!(e.unwrap().code, crate::Code::NotRunning);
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
