use super::*;

fn dir(name: &str) -> idn_common::testing::TempDir {
    idn_common::testing::TempDir::new(&format!("idn-sm-users-{name}"))
}

/// A name that isn't a user's is refused about as slowly as a user's wrong password:
/// the time doesn't tell which names are users (it came back at once).
#[test]
fn an_unknown_name_takes_as_long_as_a_wrong_password() {
    let d = dir("timing");
    let u = Users::new(&d, None);
    u.set("sam", Some("password1"), Some(Role::Operator))
        .unwrap();
    // (The first unknown name makes the hash it is checked against.)
    assert_eq!(u.verify("nosuchuser", "password1", None).unwrap(), None);
    let fastest = |name: &str| {
        (0..3)
            .map(|_| {
                let t = std::time::Instant::now();
                assert_eq!(u.verify(name, "wrong-password", None).unwrap(), None);
                t.elapsed()
            })
            .min()
            .unwrap()
    };
    let (known, unknown) = (fastest("sam"), fastest("nosuchuser"));
    assert!(unknown * 4 >= known, "{unknown:?} against {known:?}");
}

#[test]
fn users_log_in_with_their_role_and_the_site_password_is_the_admin() {
    let d = dir("login");
    let u = Users::new(&d, None);
    let site = web::hash_password("site-pass").unwrap();
    u.set("sam", Some("password1"), Some(Role::Operator))
        .unwrap();
    u.set("viv", Some("password2"), Some(Role::Viewer)).unwrap();
    assert_eq!(
        u.verify("sam", "password1", Some(&site)).unwrap(),
        Some(("sam".into(), Role::Operator))
    );
    assert_eq!(u.verify("sam", "password2", Some(&site)).unwrap(), None);
    assert_eq!(
        u.verify("", "site-pass", Some(&site)).unwrap(),
        Some((ADMIN.into(), Role::Admin))
    );
    assert_eq!(u.verify("admin", "site-pass", None).unwrap(), None);
    assert!(u.set("tim", Some("short"), Some(Role::Viewer)).is_err());
    assert!(
        u.set("admin", Some("password3"), Some(Role::Viewer))
            .is_err()
    );
    assert!(
        u.set("new", None, Some(Role::Viewer)).is_err(),
        "a new user needs a password"
    );
    // A role change keeps the password.
    u.set("viv", None, Some(Role::Admin)).unwrap();
    assert_eq!(u.role("viv"), Some(Role::Admin));
    assert!(u.verify("viv", "password2", None).unwrap().is_some());
    // A password reset with no role keeps the role; a new user: a viewer.
    u.set("viv", Some("password4"), None).unwrap();
    assert_eq!(u.role("viv"), Some(Role::Admin));
    u.set("ned", Some("password5"), None).unwrap();
    assert_eq!(u.role("ned"), Some(Role::Viewer));
    assert!(u.remove("ned").unwrap());
    assert_eq!(
        u.list(),
        vec![("sam".into(), Role::Operator), ("viv".into(), Role::Admin)]
    );
    assert!(u.remove("sam").unwrap());
    assert_eq!(u.verify("sam", "password1", None).unwrap(), None);
    assert_eq!(u.role("sam"), None);
    assert_eq!(u.try_role("sam").unwrap(), None);
}

/// Users that can't be read fail a change instead of reading as none, and the file is
/// never moved for it.
#[test]
fn unreadable_users_fail_the_change() {
    let d = dir("unreadable");
    let u = Users::new(&d, None);
    // Can't be read at all (a folder where the file goes).
    std::fs::create_dir(d.join(USERS_FILE)).unwrap();
    assert!(u.set("sam", Some("password1"), None).is_err());
    assert!(u.remove("sam").is_err());
    assert!(u.try_list().is_err());
    assert_eq!(u.role("sam"), None);
    // Told apart from "no such user" where that matters (a token's caller).
    assert!(u.try_role("sam").is_err());
    assert_eq!(u.try_role(ADMIN).unwrap(), Some(Role::Admin));
    // A sign-in isn't checked, so it isn't a wrong one.
    assert!(u.verify("sam", "password1", None).is_err());
    assert!(u.password_hash("sam").is_err());
    assert_eq!(
        u.check_login("sam", "password1", || Ok(None)),
        Err(web::LoginRefused::Busy)
    );
    assert!(d.join(USERS_FILE).is_dir(), "left where it is");
}

/// A site password file that can't be read is neither "no password" nor "another one":
/// the administrator's sign-in is busy, nothing is set over it, nothing is followed and
/// a "keep" choice stays.
#[test]
fn an_unreadable_site_password_is_not_no_password() {
    let d = dir("site-unreadable");
    let u = Users::new(&d, None);
    let store = idn_store::Store::open_redb(&d.join("site.redb")).unwrap();
    let a = idn_authority::Authority::open(idn_authority::AuthorityConfig {
        state_dir: d.join("authority"),
        passphrase: Some("users passphrase".into()),
    })
    .unwrap();
    std::fs::create_dir(d.join(crate::PASSWORD_FILE)).unwrap();
    std::fs::write(d.join(crate::ADMIN_TOKENS_CHOICE), "keep x").unwrap();
    let site = || crate::read_site_password_hash(&d);
    assert_eq!(
        u.check_login("admin", "password-one", site),
        Err(web::LoginRefused::Busy)
    );
    assert!(set_site_password(&a, &d, &store, "password-one", None).is_err());
    assert!(!replaces_another(&d, "password-one"));
    assert!(follow_site_password(&a, &d, &store, None).is_err());
    assert!(d.join(crate::ADMIN_TOKENS_CHOICE).exists(), "not used up");
    assert!(d.join(crate::PASSWORD_FILE).is_dir());
    // No file at all is "no password".
    std::fs::remove_dir(d.join(crate::PASSWORD_FILE)).unwrap();
    assert_eq!(
        u.check_login("admin", "password-one", site),
        Err(web::LoginRefused::Wrong)
    );
}

/// Given at the start, the site password goes over a file that can't be read and withdraws
/// the administrator's tokens, once; one that is too short is refused all the same.
#[cfg(unix)]
#[test]
fn a_reset_goes_over_an_unreadable_site_password() {
    use idn_open_protocol::trust::token;
    let d = dir("site-reset");
    let store = idn_store::Store::open_redb(&d.join("site.redb")).unwrap();
    let a = idn_authority::Authority::open(idn_authority::AuthorityConfig {
        state_dir: d.join("authority"),
        passphrase: Some("reset passphrase".into()),
    })
    .unwrap();
    let nb = || token::not_before(&a.options(), "", ADMIN);
    let file = d.join(crate::PASSWORD_FILE);
    // (A link to itself: there, and read by nobody, whoever runs the test.)
    std::os::unix::fs::symlink(crate::PASSWORD_FILE, &file).unwrap();
    assert!(set_site_password(&a, &d, &store, "password-one", None).is_err());
    assert!(reset_site_password(&a, &d, &store, "short", None).is_err());
    assert!(crate::read_site_password_hash(&d).is_err(), "left as it is");
    assert_eq!(nb(), None, "nothing withdrawn");
    reset_site_password(&a, &d, &store, "password-one", None).unwrap();
    let hash = crate::site_password_hash(&d).unwrap();
    assert!(web::verify_password(&hash, "password-one"));
    assert!(nb().is_some(), "withdrawn");
    assert!(
        !follow_site_password(&a, &d, &store, None).unwrap(),
        "not a change at the next start"
    );
}

/// A new user's name: letters, digits and `. _ - @`; the site password 8 characters,
/// as a user's.
#[test]
fn names_and_the_site_password_are_checked() {
    let d = dir("names");
    let u = Users::new(&d, None);
    for bad in ["a b", "a/b", "a b/c", "x\\y", "who?"] {
        assert!(u.set(bad, Some("password1"), None).is_err(), "{bad:?}");
    }
    for good in ["sam", "Sam.Jones", "sam_j-2", "sam@church", "Zoë"] {
        u.set(good, Some("password1"), None)
            .unwrap_or_else(|e| panic!("{good:?}: {e}"));
    }
    assert!(crate::set_password(&d, "six666").is_err());
    assert!(crate::set_password(&d, "seven77").is_err());
    crate::set_password(&d, "eight888").unwrap();
}

/// A user change the users refuse withdraws no one's tokens; one they take does (bug
/// run 2026-12).
#[test]
fn a_refused_user_change_withdraws_no_tokens() {
    use idn_open_protocol::trust::token;
    let d = dir("refused-change");
    let a = idn_authority::Authority::open(idn_authority::AuthorityConfig {
        state_dir: d.join("authority"),
        passphrase: Some("refused passphrase".into()),
    })
    .unwrap();
    let u = Users::new(&d, None);
    u.set("sam", Some("password1"), Some(Role::Operator))
        .unwrap();
    let nb = |name: &str| token::not_before(&a.options(), "", name);
    assert!(set_user(&a, &d, &u, "sam", Some("short"), None).is_err());
    assert_eq!(nb("sam"), None, "a short password: sam's tokens kept");
    for bad in ["key:ci", "a b"] {
        assert!(set_user(&a, &d, &u, bad, Some("password2"), None).is_err());
        assert_eq!(nb(bad), None, "{bad:?} refused: nothing withdrawn");
    }
    assert!(set_user(&a, &d, &u, "new", None, None).is_err());
    assert_eq!(nb("new"), None, "a new user without a password");
    assert!(u.verify("sam", "password1", None).unwrap().is_some());
    assert!(set_user(&a, &d, &u, "sam", Some("password2"), None).unwrap());
    assert!(nb("sam").is_some(), "taken: sam's tokens withdrawn");
    assert!(u.verify("sam", "password2", None).unwrap().is_some());
}

/// The site password set again unchanged withdraws nothing; changed, the
/// administrator's tokens (a sidecar's IDN_SITE_PASSWORD at each start).
#[test]
fn the_same_site_password_again_withdraws_nothing() {
    use idn_open_protocol::trust::{OptionScope, token};
    let d = dir("same-site-password");
    let a = idn_authority::Authority::open(idn_authority::AuthorityConfig {
        state_dir: d.join("authority"),
        passphrase: Some("same passphrase".into()),
    })
    .unwrap();
    let store = idn_store::Store::open_redb(&d.join("site.redb")).unwrap();
    let nb = || token::not_before(&a.options(), "", ADMIN);
    set_site_password(&a, &d, &store, "password-one", None).unwrap();
    assert!(nb().is_some(), "the first one set");
    a.unset_option(&OptionScope::Site, &token::not_before_key(ADMIN))
        .unwrap();
    let before = std::fs::read(d.join(crate::PASSWORD_FILE)).unwrap();
    set_site_password(&a, &d, &store, "password-one", None).unwrap();
    assert_eq!(nb(), None, "unchanged: nothing withdrawn");
    assert_eq!(
        std::fs::read(d.join(crate::PASSWORD_FILE)).unwrap(),
        before,
        "nothing written"
    );
    set_site_password(&a, &d, &store, "password-two", None).unwrap();
    assert!(nb().is_some(), "changed: withdrawn");
}

/// The site password set another way while the Site Manager was stopped (the
/// `admin-password` command's own call, `crate::set_password`) withdraws the
/// administrator's tokens at the next start, once; nothing remembered yet (the first
/// start), nothing; a change the one way, not again at the next start. Only a digest of
/// the hash is kept.
#[test]
fn a_site_password_set_while_stopped_withdraws_the_admins_tokens_at_the_start() {
    use idn_open_protocol::trust::{OptionScope, token};
    let d = dir("password-seen");
    let a = idn_authority::Authority::open(idn_authority::AuthorityConfig {
        state_dir: d.join("authority"),
        passphrase: Some("seen passphrase".into()),
    })
    .unwrap();
    let store = idn_store::Store::open_redb(&d.join("site.redb")).unwrap();
    let nb = || token::not_before(&a.options(), "", ADMIN);
    let clear = || {
        a.unset_option(&OptionScope::Site, &token::not_before_key(ADMIN))
            .unwrap();
    };
    // The first start, nothing remembered yet: remembered, nothing withdrawn.
    crate::set_password(&d, "password-one").unwrap();
    assert!(!follow_site_password(&a, &d, &store, None).unwrap());
    assert_eq!(nb(), None, "nothing remembered yet: nothing withdrawn");
    assert!(
        !follow_site_password(&a, &d, &store, None).unwrap(),
        "unchanged"
    );
    assert_eq!(nb(), None);
    // Reset as the command does, then a start: withdrawn; the start after: not again.
    crate::set_password(&d, "password-two").unwrap();
    assert!(follow_site_password(&a, &d, &store, None).unwrap());
    assert!(nb().is_some(), "reset while stopped: withdrawn");
    clear();
    assert!(!follow_site_password(&a, &d, &store, None).unwrap());
    assert_eq!(nb(), None, "not withdrawn a second time");
    // Changed the one way: withdrawn there, and not again at the next start.
    set_site_password(&a, &d, &store, "password-three", None).unwrap();
    assert!(nb().is_some());
    clear();
    assert!(!follow_site_password(&a, &d, &store, None).unwrap());
    assert_eq!(nb(), None, "the one way's change isn't withdrawn twice");
    // Reset from the command line keeping the tokens: nothing withdrawn, at this start
    // or the next; the choice is used once.
    crate::set_password_choosing(&d, "password-four", true).unwrap();
    assert!(!follow_site_password(&a, &d, &store, None).unwrap());
    assert_eq!(nb(), None, "kept");
    assert!(!d.join(crate::ADMIN_TOKENS_CHOICE).exists(), "used once");
    assert!(!follow_site_password(&a, &d, &store, None).unwrap());
    // Reset saying to remove them: withdrawn.
    crate::set_password_choosing(&d, "password-five", false).unwrap();
    assert!(follow_site_password(&a, &d, &store, None).unwrap());
    assert!(nb().is_some(), "removed");
    clear();
    // The password file gone while stopped is a change too.
    std::fs::remove_file(d.join(crate::PASSWORD_FILE)).unwrap();
    assert!(follow_site_password(&a, &d, &store, None).unwrap());
    // What is kept: the hash's digest, never the hash.
    crate::set_password(&d, "password-four").unwrap();
    follow_site_password(&a, &d, &store, None).unwrap();
    let hash = crate::site_password_hash(&d).unwrap();
    let kept: String = crate::site_state::load(&store, &d, PASSWORD_SEEN, None)
        .unwrap()
        .unwrap();
    assert_eq!(kept, idn_open_protocol::hash::sha256_hex(hash.as_bytes()));
    assert!(!kept.contains("argon2"));
}

#[test]
fn the_audit_keeps_who_did_what_without_secrets_newest_first() {
    let d = dir("audit");
    let u = Users::new(&d, None);
    u.audit(
        "sam",
        "10.0.0.5",
        "/api/v1/route",
        &json!({"receiver": "Stage", "changes": [{"ch": 0, "tx": "FOH (Desk)", "tx_ch": 3}]}),
        None,
    );
    u.audit(
        "admin",
        "10.0.0.6",
        "/api/v1/node",
        &json!({"fingerprint": "ab", "lan_password": "door", "pin": "2468"}),
        Some("the machine refused"),
    );
    let log = u.audit_log(10);
    assert_eq!(log.len(), 2);
    assert_eq!(log[0]["user"], "admin");
    assert_eq!(log[0]["ok"], false);
    assert_eq!(log[0]["error"], "the machine refused");
    assert_eq!(log[0]["detail"]["lan_password"], "…");
    assert_eq!(log[0]["detail"]["pin"], "…");
    assert!(!log[0].to_string().contains("door"));
    assert_eq!(log[1]["detail"]["changes"][0]["tx"], "FOH (Desk)");
    assert_eq!(u.audit_log(1).len(), 1);
}

/// The most lines one read gives are each Site Manager's own, read as it starts: one started
/// later in the same program takes what is set then.
#[test]
fn the_most_audit_lines_of_a_read_are_each_ones_own() {
    let (d, e) = (dir("audit-page"), dir("audit-page-other"));
    let (mut few, many) = (Users::new(&d, None), Users::new(&e, None));
    few.audit_page = 2;
    for u in [&few, &many] {
        for i in 0..4 {
            let n = json!({"n": i});
            // (Refused ones: each is a line of its own.)
            u.audit("sam", "10.0.0.5", "/api/v1/route", &n, Some("no"));
        }
    }
    let read = |u: &Users| crate::site_api::audit(u, 0, Some(50)).len();
    assert_eq!((read(&few), read(&many)), (2, 4));
}

#[test]
fn operators_route_and_switch_routers_administrators_do_the_rest() {
    assert_eq!(needs("/api/v1/route", &json!({})), Role::Operator);
    assert_eq!(
        needs("/api/v1/receiver_latency", &json!({})),
        Role::Operator
    );
    assert_eq!(
        needs("/api/v1/routing_preset", &json!({"action": "recall"})),
        Role::Operator
    );
    assert_eq!(
        needs("/api/v1/routing_preset", &json!({"action": "delete"})),
        Role::Admin
    );
    assert_eq!(
        needs(
            "/api/v1/apply",
            &json!({"to": ["ab"], "settings": {"routers.route": "Stage=Cam 2"}})
        ),
        Role::Operator
    );
    assert_eq!(
        needs(
            "/api/v1/apply",
            &json!({"to": ["ab"], "settings": {"routers.route": "x", "video.threads": "4"}})
        ),
        Role::Admin
    );
    assert_eq!(needs("/api/v1/node", &json!({})), Role::Admin);
    assert_eq!(needs("/api/v1/user", &json!({})), Role::Admin);
    assert_eq!(needs("/api/v1/logout", &json!({})), Role::Viewer);
    assert_eq!(needs("/api/v1/token", &json!({})), Role::Viewer);
    assert_eq!(needs("/api/v1/route_cell", &json!({})), Role::Operator);
}

#[test]
fn what_each_role_may_change() {
    let (v, vl) = capabilities(Role::Viewer);
    // (A token: every role asks; what it may be is the role's, idn-site-manager.md §SM.3.5.)
    // (The storage locations: a list to look at, with no sign-in in it.)
    assert_eq!(
        (v, vl),
        (vec!["logout", "storage.locations", "token"], json!({}))
    );
    let (o, ol) = capabilities(Role::Operator);
    for p in [
        "route",
        "route_cell",
        "network-devices/pool",
        "logs",
        "storage.live",
    ] {
        assert!(o.contains(&p), "{p}");
    }
    assert!(!o.iter().any(|p| p.starts_with("storage.location_")));
    assert!(!o.contains(&"storage.recovery_export"));
    assert!(!o.iter().any(|p| p.starts_with("storage.drive_")));
    assert!(!o.contains(&"user") && !o.contains(&"apply") && !o.contains(&"copy_settings"));
    assert_eq!(
        ol,
        json!({"routing_preset": "save and recall, not delete", "apply": "routers.route only"})
    );
    let (a, al) = capabilities(Role::Admin);
    assert_eq!((a.len(), al), (POST_PATHS.len(), json!({})));
}

/// A request's added costs (a profile): `cargo test --release -p idn-site-manager
/// request_costs -- --ignored --nocapture`.
#[test]
#[ignore = "a profile"]
fn request_costs() {
    let d = dir("bench");
    let u = Users::new(&d, None);
    u.set("sam", Some("password1"), Some(Role::Operator))
        .unwrap();
    let t = std::time::Instant::now();
    for _ in 0..2000 {
        std::hint::black_box(u.role("sam"));
    }
    eprintln!(
        "role lookup (each request): {:.1} us",
        t.elapsed().as_secs_f64() * 1e6 / 2000.0
    );
    let body = json!({"fingerprint": "ab", "receiver": "Stage", "changes": [{"ch": 0, "tx": "FOH (Desk)", "tx_ch": 3}]});
    let t = std::time::Instant::now();
    for _ in 0..2000 {
        u.audit("sam", "10.0.0.5", "/api/v1/route", &body, None);
    }
    eprintln!(
        "audit write (each change): {:.1} us",
        t.elapsed().as_secs_f64() * 1e6 / 2000.0
    );
    let t = std::time::Instant::now();
    std::hint::black_box(u.audit_log(200));
    eprintln!(
        "audit read, 200 of 2000: {:.2} ms",
        t.elapsed().as_secs_f64() * 1e3
    );
    let t = std::time::Instant::now();
    assert!(u.verify("sam", "password1", None).unwrap().is_some());
    eprintln!(
        "login (Argon2id): {:.0} ms",
        t.elapsed().as_secs_f64() * 1e3
    );
}
