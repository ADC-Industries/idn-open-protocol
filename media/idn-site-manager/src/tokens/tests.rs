use super::*;

/// An authority and the site's store in a folder of their own, as a Site Manager's.
fn site_in(dir: &std::path::Path) -> (idn_authority::Authority, idn_store::Store) {
    let a = idn_authority::Authority::open(idn_authority::AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: None,
    })
    .unwrap();
    let store = idn_store::Store::open_redb(&dir.join("site.redb")).unwrap();
    (a, store)
}

/// Claims for `sub` issued `ago` seconds ago, living `ttl`.
fn claims_of(a: &idn_authority::Authority, sub: &str, ago: u64, ttl: u64) -> token::Claims {
    token::Claims::new(
        &a.site_id(),
        sub,
        sub,
        "desk",
        "*",
        Scope::Control,
        idn_common::epoch::secs() - ago,
        ttl,
    )
    .unwrap()
}

/// What is issued is recorded (never the token), each with what the command line
/// shows; the expired ones go at the next issue.
#[test]
fn the_record_lists_what_was_issued_and_drops_the_expired() {
    let dir = idn_common::testing::TempDir::new("sm-issued-record");
    let (a, store) = site_in(&dir);
    let old = claims_of(&a, "ann", 20_000, 3600);
    record_issue(&store, &old, None).unwrap();
    assert_eq!(issued_in(&store).unwrap().len(), 1);
    // Through the one issue: recorded with its answer's id.
    let ask =
        Ask::parse(&json!({"aud": {"engine": "desk"}, "scope": "read", "ttl_s": 600})).unwrap();
    let got = issue_on(&a, &store, "bob", &ask, None).unwrap();
    let all = issued_in(&store).unwrap();
    assert_eq!(all.len(), 1, "the expired one dropped at this issue");
    let t = &all[0];
    assert_eq!(t.jti, got["jti"].as_str().unwrap());
    assert_eq!(
        (
            t.sub.as_str(),
            t.engine.as_str(),
            t.machine.as_str(),
            t.scope.as_str()
        ),
        ("bob", "desk", "*", "read")
    );
    assert_eq!(
        (t.iat, t.exp),
        (got["iat"].as_u64().unwrap(), got["exp"].as_u64().unwrap())
    );
    // Never the token itself.
    let rows = store.read(|r| r.range(ISSUED, .., 10)).unwrap();
    let tok = got["token"].as_str().unwrap();
    assert!(
        rows.iter()
            .all(|(_, v)| !String::from_utf8_lossy(v).contains(tok))
    );
    // One that ends now (within the skew) is still live, and kept.
    let edge = claims_of(&a, "cy", 3600, 3600);
    record_issue(&store, &edge, None).unwrap();
    record_issue(&store, &claims_of(&a, "dee", 0, 60), None).unwrap();
    assert!(issued_in(&store).unwrap().iter().any(|t| t.jti == edge.jti));
}

/// One user issuing many can't push other people's tokens out of the record: past
/// their share, or with the record full, their own that end soonest go; only a user
/// with none other there pushes out the soonest ending of anyone's.
/// The share as a setting: its range.
#[test]
fn one_user_cannot_push_others_out_of_the_record() {
    let dir = idn_common::testing::TempDir::new("sm-issued-per-user");
    let (a, store) = site_in(&dir);
    let subs = |s: &str| -> Vec<u64> {
        issued_in(&store)
            .unwrap()
            .into_iter()
            .filter(|t| t.sub == s)
            .map(|t| t.exp)
            .collect()
    };
    // Ann's and Bob's, ending soon.
    let ann = claims_of(&a, "ann", 0, 100);
    let bob = claims_of(&a, "bob", 0, 110);
    record_issue_within(&store, &ann, 3, 6, None).unwrap();
    record_issue_within(&store, &bob, 3, 6, None).unwrap();
    // Mallory issues many that end later: past her share of 3, her own soonest go.
    let mut hers = Vec::new();
    for i in 0..10 {
        let m = claims_of(&a, "mallory", 0, 1000 + i);
        record_issue_within(&store, &m, 3, 6, None).unwrap();
        assert!(
            subs("mallory").contains(&m.exp),
            "the one just issued is kept"
        );
        hers.push(m.exp);
    }
    assert_eq!(subs("mallory"), hers[7..].to_vec(), "her latest three");
    assert_eq!(subs("ann").len() + subs("bob").len(), 2, "the others kept");
    // The record full of other people's (each within their share): the newcomer's own
    // go first, and only one with none other there pushes out the soonest of anyone's.
    record_issue_within(&store, &claims_of(&a, "cy", 0, 500), 3, 6, None).unwrap();
    assert_eq!(issued_in(&store).unwrap().len(), 6);
    let cy = claims_of(&a, "cy", 0, 600);
    record_issue_within(&store, &cy, 3, 6, None).unwrap();
    assert_eq!(subs("cy"), vec![cy.exp], "cy's own went first");
    assert_eq!(subs("ann").len(), 1, "ann's kept");
    record_issue_within(&store, &claims_of(&a, "dee", 0, 700), 3, 6, None).unwrap();
    assert!(
        subs("ann").is_empty(),
        "the soonest ending of anyone's, dee having no other"
    );
    assert_eq!((subs("bob").len(), subs("dee").len()), (1, 1));
    assert_eq!(issued_in(&store).unwrap().len(), 6);
    // The share's setting: its default, and its range.
    assert!(PER_USER_RANGE.contains(&PER_USER));
    assert!(PER_USER_RANGE.end() <= &MAX_ISSUED);
}

/// The listing leaves out the expired, the withdrawn (the user's "not before"), the
/// revoked (their marks) and those waiting to be revoked; one user's only when asked.
#[test]
fn the_listing_leaves_out_withdrawn_and_revoked_tokens() {
    let dir = idn_common::testing::TempDir::new("sm-issued-live");
    let (a, _store) = site_in(&dir);
    let now = idn_common::epoch::secs();
    let rec = |c: &token::Claims| IssuedToken::of(c);
    let live = claims_of(&a, "ann", 10, 3600);
    let gone = claims_of(&a, "ann", 20_000, 3600);
    let revoked = claims_of(&a, "ann", 10, 3600);
    let waiting = claims_of(&a, "ann", 10, 3600);
    let bobs = claims_of(&a, "bob", 100, 3600);
    let carls = claims_of(&a, "carl", 10, 3600);
    let mut opts = idn_open_protocol::trust::SiteOptions::default();
    opts.set(
        &OptionScope::Site,
        &token::revoked_key(&revoked.jti),
        &revoked.exp.to_string(),
        "",
    )
    .unwrap();
    // Bob's tokens withdrawn after his was issued.
    opts.set(
        &OptionScope::Site,
        &token::not_before_key("bob"),
        &(now - 50).to_string(),
        "",
    )
    .unwrap();
    let pending: std::collections::BTreeMap<String, u64> =
        [(waiting.jti.clone(), waiting.exp)].into();
    let all: Vec<IssuedToken> = [&live, &gone, &revoked, &waiting, &bobs, &carls]
        .into_iter()
        .map(rec)
        .collect();
    let ids = |v: Vec<IssuedToken>| v.into_iter().map(|t| t.jti).collect::<Vec<_>>();
    assert_eq!(
        ids(live_among(all.clone(), &opts, &pending, None, now)),
        vec![live.jti.clone(), carls.jti.clone()]
    );
    assert_eq!(
        ids(live_among(all, &opts, &pending, Some("ann"), now)),
        vec![live.jti.clone()]
    );
}

/// Ids chosen at the command line: an unknown, expired, malformed or other user's id
/// refused before anything is written; known ones marked, and at the start revoked
/// once (the site's own check refuses them then; the same user's other token goes on),
/// the file gone; a mark that can't be set keeps the file for the next start.
#[test]
fn chosen_tokens_are_revoked_once_at_the_start() {
    let dir = idn_common::testing::TempDir::new("sm-revoke-pending");
    let (a, store) = site_in(&dir);
    let users = crate::users::Users::new(&dir, None);
    let ask = Ask::parse(&json!({"aud": {"engine": SITE_API}, "scope": "read"})).unwrap();
    let one = issue_on(&a, &store, "ann", &ask, None).unwrap();
    let two = issue_on(&a, &store, "ann", &ask, None).unwrap();
    let admins = issue_on(&a, &store, crate::users::ADMIN, &ask, None).unwrap();
    let old = claims_of(&a, "ann", 20_000, 3600);
    // (Recorded by hand, after the issues: kept until the next one.)
    store
        .write(|w| {
            w.insert(
                ISSUED,
                issued_key(old.exp, &old.jti).as_str(),
                serde_json::to_vec(&IssuedToken::of(&old))
                    .unwrap()
                    .as_slice(),
            )
        })
        .unwrap();
    let jti = |v: &Value| v["jti"].as_str().unwrap().to_owned();
    let tok = |v: &Value| v["token"].as_str().unwrap().to_owned();
    assert!(verify_site_token(&a, &users, &tok(&one), SITE_API).is_ok());
    // The command line opens the store only while the Site Manager holds it closed.
    assert!(live_tokens_stopped(&dir, None).is_err(), "held open");
    drop(store);
    let listed = live_tokens_stopped(&dir, None).unwrap();
    assert_eq!(listed.len(), 3, "the expired one isn't listed");
    assert_eq!(
        live_tokens_stopped(&dir, Some(crate::users::ADMIN))
            .unwrap()
            .len(),
        1
    );
    let pending_file = dir.join(REVOKE_PENDING_FILE);
    for bad in [
        vec!["0123456789abcdef".to_owned()],
        vec![jti(&one), "not-an-id".to_owned()],
        vec![old.jti.clone()],
    ] {
        assert!(revoke_tokens_stopped(&dir, &bad, None).is_err(), "{bad:?}");
        assert!(!pending_file.exists(), "nothing written for {bad:?}");
    }
    assert!(chosen_tokens(&dir, &[jti(&one)], Some(crate::users::ADMIN)).is_err());
    // Upper case taken; marked, not yet revoked.
    let picked = revoke_tokens_stopped(&dir, &[jti(&one).to_uppercase()], None).unwrap();
    assert_eq!(picked.len(), 1);
    assert!(pending_file.exists());
    let listed = live_tokens_stopped(&dir, Some("ann")).unwrap();
    assert_eq!(listed.len(), 1, "waiting: no longer listed");
    assert!(verify_site_token(&a, &users, &tok(&one), SITE_API).is_ok());
    // The next start: revoked, once.
    assert_eq!(apply_pending_revokes(&a, &dir), Ok(1));
    assert!(!pending_file.exists());
    assert_eq!(apply_pending_revokes(&a, &dir), Ok(0), "once");
    assert!(token::revoked(&a.options(), "", &jti(&one)));
    assert!(verify_site_token(&a, &users, &tok(&one), SITE_API).is_err());
    assert!(verify_site_token(&a, &users, &tok(&two), SITE_API).is_ok());
    assert!(verify_site_token(&a, &users, &tok(&admins), SITE_API).is_ok());
    // A file whose marks can't all be set stays (the good ones set meanwhile).
    let mut odd = std::collections::BTreeMap::new();
    odd.insert(jti(&two), two["exp"].as_u64().unwrap());
    odd.insert("NOT AN ID".to_owned(), two["exp"].as_u64().unwrap());
    std::fs::write(&pending_file, serde_json::to_vec(&odd).unwrap()).unwrap();
    assert!(apply_pending_revokes(&a, &dir).is_err());
    assert!(pending_file.exists(), "kept for the next start");
    assert!(token::revoked(&a.options(), "", &jti(&two)));
    // One that can't be read stays too, and nothing is added to it.
    std::fs::write(&pending_file, b"{not json").unwrap();
    assert!(apply_pending_revokes(&a, &dir).is_err());
    assert!(revoke_pending(&dir, &picked).is_err());
    assert_eq!(std::fs::read(&pending_file).unwrap(), b"{not json");
}

/// A revoke mark is dropped with the stale "not before"s only once it stops nothing
/// (its value, the token's expiry, past by twice the clock difference).
#[test]
fn a_revoke_mark_goes_once_it_stops_nothing() {
    let dir = idn_common::testing::TempDir::new("sm-revoke-stale");
    let (a, _store) = site_in(&dir);
    let now = idn_common::epoch::secs();
    let (live, stale) = ("00000000000000aa", "00000000000000bb");
    let edge = "00000000000000cc";
    for (id, exp) in [
        (live, now + 600),
        (stale, now - 2 * token::SKEW - 1),
        (edge, now - 2 * token::SKEW + 30),
    ] {
        a.set_option(
            &OptionScope::Site,
            &token::revoked_key(id),
            &exp.to_string(),
        )
        .unwrap();
    }
    withdraw_on(&a, &dir, "someone").unwrap();
    let o = a.options().for_device("");
    assert!(o.get(&token::revoked_key(live)).is_some());
    assert!(o.get(&token::revoked_key(edge)).is_some(), "not yet");
    assert!(o.get(&token::revoked_key(stale)).is_none());
    let t = 1_800_000_000;
    assert!(!revoked_mark_stale(t - 2 * token::SKEW, t));
    assert!(revoked_mark_stale(t - 2 * token::SKEW - 1, t));
}

#[test]
fn times_read_for_people() {
    assert_eq!(utc_text(0), "1970-01-01 00:00 UTC");
    assert_eq!(utc_text(1_795_000_000), "2026-11-18 11:06 UTC");
    assert_eq!(utc_text(951_782_400), "2000-02-29 00:00 UTC");
    assert!(is_token_id("0123456789abcdef"));
    assert!(!is_token_id("0123456789ABCDEF") && !is_token_id("0123") && !is_token_id(""));
}

#[test]
fn a_key_listed_as_revoked_is_stopped_at_start() {
    let dir = idn_common::testing::TempDir::new("sm-key-mend");
    let a = idn_authority::Authority::open(idn_authority::AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: None,
    })
    .unwrap();
    let now = idn_common::epoch::secs();
    // As a backup from between a revoke's two writes holds them: the list says
    // revoked, the store has no "not before". A live key and an expired one beside.
    let list = json!([
        {"id": "k1", "created": now - 10, "revoked": true, "revoked_at": now - 5},
        {"id": "k2", "created": now - 10},
        {"id": "k3", "created": 1, "expires": 2, "revoked": true},
    ]);
    std::fs::write(dir.join(API_KEYS_FILE), list.to_string()).unwrap();
    assert!(!key_stopped(&a, "k1"));
    assert_eq!(mend_revoked_keys(&a, &dir), Ok(1));
    assert!(key_stopped(&a, "k1"));
    assert!(!key_stopped(&a, "k2"), "a key in use is left alone");
    assert!(!key_stopped(&a, "k3"), "an expired key needs no stop");
    assert_eq!(mend_revoked_keys(&a, &dir), Ok(0), "once");
}

/// A revoked key's "not before" is kept while its tokens are still taken: to its end
/// and the clock skew past it, not only to its end.
#[test]
fn a_revoked_keys_stop_outlasts_its_end_by_the_skew() {
    let dir = idn_common::testing::TempDir::new("sm-key-skew");
    std::fs::create_dir_all(dir.path()).unwrap();
    let now = idn_common::epoch::secs();
    let list = json!([
        {"id": "k1", "created": 1, "expires": now - token::SKEW / 2, "revoked": true},
        {"id": "k2", "created": 1, "expires": now - token::SKEW - 1, "revoked": true},
    ]);
    std::fs::write(dir.join(API_KEYS_FILE), list.to_string()).unwrap();
    let keep = revoked_key_options(&dir).unwrap();
    assert!(
        keep.contains(&token::not_before_key("key:k1")),
        "within the skew"
    );
    assert!(!keep.contains(&token::not_before_key("key:k2")), "past it");
}

/// After a restore that didn't keep them, every person's tokens issued until the next
/// start are refused from then on, once; API keys are not touched by it, and a restore
/// that kept them withdraws nothing.
#[test]
fn a_restores_login_tokens_are_switched_off_at_the_next_start() {
    let dir = idn_common::testing::TempDir::new("sm-logins-restore");
    let a = idn_authority::Authority::open(idn_authority::AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: None,
    })
    .unwrap();
    let nb = |user: &str| token::not_before(&a.options(), "", user);
    assert_eq!(
        switch_off_logins(&a, &dir),
        Ok(false),
        "no restore: nothing"
    );
    assert_eq!(nb("ann"), None);
    // What the person restoring chose, as the note's words.
    assert_eq!(restore_note(false, false), "");
    let both = restore_note(true, true);
    assert!(note_has(&both, KEEP_API_KEYS) && note_has(&both, KEEP_LOGIN_TOKENS));
    assert!(!note_has(&restore_note(true, false), KEEP_LOGIN_TOKENS));
    assert!(!note_has(&restore_note(false, true), KEEP_API_KEYS));
    let now = idn_common::epoch::secs();
    mark_logins_off(&dir).unwrap();
    assert_eq!(switch_off_logins(&a, &dir), Ok(true));
    assert!(nb("ann").is_some_and(|t| t > now), "every person's");
    assert!(nb(crate::users::ADMIN).is_some_and(|t| t > now));
    assert_eq!(nb("key:k1"), None, "not an API key's");
    assert_eq!(switch_off_logins(&a, &dir), Ok(false), "once");
    // A person's own, later one still counts.
    a.set_option(
        &OptionScope::Site,
        &token::not_before_key("ann"),
        &(now + 500).to_string(),
    )
    .unwrap();
    assert_eq!(nb("ann"), Some(now + 500));
}

/// After a restore the backup's working keys are listed as revoked, and the next
/// start stops each: one revoked after the backup was made doesn't work again.
#[test]
fn a_restores_api_keys_are_switched_off() {
    let dir = idn_common::testing::TempDir::new("sm-key-restore");
    let a = idn_authority::Authority::open(idn_authority::AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: None,
    })
    .unwrap();
    assert_eq!(switch_off_api_keys(&dir).unwrap(), 0, "no list: nothing");
    let now = idn_common::epoch::secs();
    let list = json!([
        {"id": "k1", "created": now - 10, "revoked": false},
        {"id": "k2", "created": now - 10, "revoked": true, "revoked_at": now - 5},
        {"id": "k3", "created": now - 10},
    ]);
    std::fs::write(dir.join(API_KEYS_FILE), list.to_string()).unwrap();
    assert_eq!(switch_off_api_keys(&dir).unwrap(), 2);
    assert_eq!(switch_off_api_keys(&dir).unwrap(), 0, "once");
    let list = api_keys_in(&dir).unwrap();
    assert!(list.iter().all(|k| k["revoked"] == true));
    assert_eq!(list[0]["revoked_by"], "restore");
    assert_eq!(
        list[1]["revoked_at"],
        now - 5,
        "one revoked before is as it was"
    );
    assert_eq!(mend_revoked_keys(&a, &dir), Ok(3));
    assert!(key_stopped(&a, "k1") && key_stopped(&a, "k3"));
}

#[test]
fn roles_get_the_scopes_they_may_have() {
    use users::Role::*;
    let bus = Scope::Bus("aux:5".into());
    for (role, engine, scope, ok) in [
        (Viewer, "desk", &Scope::Read, true),
        (Viewer, "desk", &Scope::Control, false),
        (Viewer, "desk", &bus, false),
        (Operator, "desk", &Scope::Control, true),
        (Operator, "desk", &bus, true),
        (Operator, "switcher", &Scope::Control, true),
        (Operator, "node", &Scope::Read, true),
        (Operator, "node", &Scope::Control, false),
        (Admin, "node", &Scope::Control, true),
        // A program's engine: read for an operator, control for admins only.
        (Operator, "app:hostapp", &Scope::Read, true),
        (Operator, "app:hostapp", &Scope::Control, false),
        (Admin, "app:hostapp", &Scope::Control, true),
        // Voice's sign-in: read is enough, and any role may have it.
        (Viewer, VOICE_APP, &Scope::Read, true),
        (Operator, VOICE_APP, &Scope::Read, true),
        (Viewer, VOICE_APP, &Scope::Control, false),
        // ... and control, an operator's own role in Voice (never more).
        (Operator, VOICE_APP, &Scope::Control, true),
        (Operator, VOICE_APP, &Scope::Iem(vec!["m1".into()]), false),
        (Admin, VOICE_APP, &Scope::Control, true),
    ] {
        assert_eq!(
            allowed(role, engine, scope),
            ok,
            "{role:?} {engine} {scope}"
        );
    }
    assert!(Ask::parse(&json!({"aud": {"engine": "desk"}, "scope": "read"})).is_ok());
    assert!(Ask::parse(&json!({"aud": {"engine": VOICE_APP}, "scope": "read"})).is_ok());
    assert_eq!(
        Ask::parse(&json!({"aud": {"engine": "desk"}, "scope": "read"}))
            .unwrap()
            .machine,
        "*"
    );
    assert!(Ask::parse(&json!({"aud": {"engine": "mixer"}, "scope": "read"})).is_err());
    assert!(Ask::parse(&json!({"aud": {"engine": "desk"}, "scope": "all"})).is_err());
    assert!(
        Ask::parse(&json!({"aud": {"engine": "desk"}, "scope": "read", "ttl_s": 43201})).is_err(),
        "over 12 hours"
    );
}

/// Names a host issues tokens for: a device's, a phone's, a site user's; never one of
/// Voice's own (a handset's, a guest's, a program's), a key's, the API key's, nor an
/// empty, overlong or control-character one.
#[test]
fn host_names_are_not_voices_own() {
    for ok in [
        "phone:alice",
        "app:pc1",
        "ann",
        "dan.smith@example",
        "Ann Lee",
    ] {
        assert_eq!(host_name_error(ok), None, "{ok}");
    }
    for bad in [
        "",
        " ann",
        "ann ",
        "a\nb",
        "a\u{7f}b",
        "key:ab12",
        "handset:7",
        "driver:D1",
        "Ann (guest)",
        "Stage (feed)",
        "Voice Crew (source)",
        "key:link",
    ] {
        assert!(host_name_error(bad).is_some(), "{bad:?}");
    }
    assert!(host_name_error(&"x".repeat(token::MAX_HOST_NAME)).is_none());
    assert!(host_name_error(&"x".repeat(token::MAX_HOST_NAME + 1)).is_some());
}

/// With the built-in database the marks stay the folder's: no notes are read, and the
/// command line opens no database beside the Site Manager.
#[test]
fn with_the_built_in_database_the_marks_stay_in_the_folder() {
    let dir = idn_common::testing::TempDir::new("sm-revoke-notes-redb");
    let (a, store) = site_in(&dir);
    assert_eq!(apply_revoke_notes(&a, &store), Ok(0));
    let c = claims_of(&a, "ann", 10, 3600);
    mark_pending(None, &dir, &[IssuedToken::of(&c)]).unwrap();
    assert!(dir.join(REVOKE_PENDING_FILE).exists());
    assert!(pending_of(&store, &dir).unwrap().contains_key(&c.jti));
    assert!(store.notes("").unwrap().is_empty());
    if !idn_store::Backend::env_is_postgres() {
        assert!(store_beside(&dir, "the login tokens").unwrap().is_none());
    }
}

/// With the state in Postgres (`IDN_TEST_POSTGRES` naming a database to test in; a
/// schema of its own, dropped after): the command line, beside a running Site Manager,
/// chooses among its recorded tokens and leaves its marks as notes; the Site Manager
/// revokes the tokens and puts a password reset, made in another folder, into its own
/// with the choice; each note taken once.
#[cfg(feature = "postgres")]
#[test]
fn beside_a_postgres_store_the_marks_reach_the_site_manager() {
    let Some(url) = idn_common::testing::need_value("postgres", "IDN_TEST_POSTGRES") else {
        return;
    };
    let schema = format!("idn_sm_test_{}", idn_open_protocol::random::token_hex(6));
    let cfg = idn_store::PgConfig::new(&url, &schema)
        .unwrap()
        .migrate(true);
    let owner = idn_store::Store::open_postgres(&cfg).unwrap();
    let dir = idn_common::testing::TempDir::new("sm-pg-notes");
    let a = idn_authority::Authority::open(idn_authority::AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: None,
    })
    .unwrap();
    let c = claims_of(&a, crate::users::ADMIN, 10, 3600);
    record_issue(&owner, &c, None).unwrap();
    let beside = idn_store::Store::open_beside(&idn_store::Backend::Postgres(cfg.clone())).unwrap();
    let picks = chosen_in(
        &beside,
        std::slice::from_ref(&c.jti),
        Some(crate::users::ADMIN),
    )
    .unwrap();
    mark_pending(Some(&beside), &dir, &picks).unwrap();
    assert!(
        !dir.join(REVOKE_PENDING_FILE).exists(),
        "in the database, not the folder"
    );
    assert!(pending_of(&beside, &dir).unwrap().contains_key(&c.jti));
    assert_eq!(apply_revoke_notes(&a, &owner), Ok(1));
    assert!(token::revoked(&a.options(), "", &c.jti));
    assert!(pending_of(&beside, &dir).unwrap().is_empty(), "taken");
    // A note that never names a token: dropped, and said.
    beside.set_note(&format!("{REVOKE_NOTE}nope"), "1").unwrap();
    assert!(apply_revoke_notes(&a, &owner).is_err());
    assert!(owner.notes(REVOKE_NOTE).unwrap().is_empty());
    // A password reset made in the command line's own folder, tokens withdrawn.
    let cli = idn_common::testing::TempDir::new("sm-pg-notes-cli");
    crate::password_chosen(&cli, Some(&beside), "a-new-password", false).unwrap();
    assert!(crate::take_password_note(&owner, &dir).unwrap());
    assert!(
        crate::site_password_hash(&dir)
            .is_some_and(|h| idn_web::verify_password(&h, "a-new-password"))
    );
    assert!(dir.join(crate::ADMIN_TOKENS_CHOICE).exists());
    let hash = crate::site_password_hash(&dir);
    assert!(
        !crate::admin_tokens_kept(&dir, hash.as_deref(), None),
        "the choice: remove"
    );
    assert_eq!(
        crate::site_password_hash(&dir),
        crate::site_password_hash(&cli),
        "one hash in both"
    );
    assert!(!crate::take_password_note(&owner, &dir).unwrap(), "taken");
    // Made in the Site Manager's own folder: only taken, nothing written again.
    crate::password_chosen(&dir, Some(&beside), "another-password", true).unwrap();
    std::fs::remove_file(dir.join(crate::ADMIN_TOKENS_CHOICE)).unwrap();
    assert!(!crate::take_password_note(&owner, &dir).unwrap());
    assert!(!dir.join(crate::ADMIN_TOKENS_CHOICE).exists());
    assert!(owner.notes("").unwrap().is_empty());
    drop(beside);
    let _ = owner.drop_schema();
}
