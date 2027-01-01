//! The site's own backup and its restore.

use super::*;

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

/// A backup downloaded, one restored and a release's pieces sent over the LAN API are an
/// administrator's alone: refused for a viewer and an operator (the backup and the restore
/// written to the audit as refused, without the passphrase) and for nobody signed in. Once
/// another machine has joined, a restore is refused for the administrator too.
#[test]
fn a_backup_and_a_restore_are_the_administrators_alone() {
    use crate::typed::SiteCommand;
    let (_dir, site) = with_link("idn-sm-lan-backup-roles");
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
    let paths = [
        "/api/v1/backup",
        "/api/v1/restore",
        "/api/v1/release/piece?offset=0",
    ];
    let pass = r#"{"passphrase": "a-backup-passphrase"}"#;
    for path in paths {
        for (user, status) in [("viv", 403), ("ollie", 403), ("nobody", 401)] {
            let (got, e) = lan_api(&site, "POST", path, user, pass);
            assert_eq!(got, status, "{path}, {user}: {e}");
            assert_eq!(e["ok"], false, "{path}, {user}: {e}");
        }
    }
    let log = site.api.as_ref().unwrap().state.users.audit_log(100);
    for user in ["viv", "ollie"] {
        for action in ["backup", "restore"] {
            assert!(
                log.iter()
                    .any(|l| l["user"] == user && l["action"] == action && l["ok"] == false),
                "{user}'s {action} in {log:?}"
            );
        }
    }
    let written = serde_json::to_string(&log).unwrap();
    assert!(!written.contains("a-backup-passphrase"));
    // The administrator's.
    let (status, file) = lan_bytes(&site, "POST", paths[0], "admin", pass);
    assert_eq!(status, 200);
    let (m, _) = idn_open_protocol::backup::open(&file, "a-backup-passphrase").unwrap();
    assert_eq!(m.kind, "site-manager");
    assert_eq!(lan_api(&site, "POST", paths[2], "admin", "a piece").0, 200);
    let restore = serde_json::json!({
        "passphrase": "a-backup-passphrase",
        "data": idn_common::text::base64(&file),
    })
    .to_string();
    let (status, r) = lan_api(&site, "POST", paths[1], "admin", &restore);
    assert_eq!((status, &r["ok"]), (200, &true.into()), "{r}");
    let key = idn_open_protocol::trust::pki::KeyFile::generate().unwrap();
    site.authority()
        .enrol_approved(&key.spki(), "booth", "app")
        .unwrap();
    let (status, r) = lan_api(&site, "POST", paths[1], "admin", &restore);
    assert_eq!(status, 409, "{r}");
    site.stop();
}

/// A backup staged while a Voice server of its own runs on the folder says to stop that one
/// before the restart, in its answer and in the log; without one nothing is said of it.
#[test]
fn a_restore_staged_beside_a_voice_server_says_to_stop_it() {
    let (dir, site) = with_link("idn-sm-restore-voice-server");
    let backup = site.backup("a-backup-passphrase").unwrap();
    let body = serde_json::json!({
        "passphrase": "a-backup-passphrase",
        "data": idn_common::text::base64(&backup),
    })
    .to_string();
    let logged = || {
        let log = site.api.as_ref().unwrap().state.log.lock_ok();
        log.iter()
            .filter(|l| l.contains("staged") && l.contains("stop it before the restart"))
            .count()
    };
    // (By the program that hosts it and by the API.)
    let stage = || {
        let m = site
            .stage_restore(&backup, "a-backup-passphrase", false, false)
            .unwrap();
        let (status, r) = lan_api(&site, "POST", "/api/v1/restore", "admin", &body);
        assert_eq!((status, &r["ok"]), (200, &true.into()), "{r}");
        assert_eq!(r["stop_first"], serde_json::json!(m.stop_first));
        m.stop_first
    };
    assert_eq!((stage(), logged()), (None, 0));
    let server = voice_server_on(&dir);
    let first = stage().expect("what to stop first");
    assert!(first.contains("idn-voice-server"), "{first}");
    assert_eq!(logged(), 2);
    drop(server);
    assert_eq!((stage(), logged()), (None, 2));
    site.stop();
}

/// A site's backup put in place on another machine brings the whole site: its users with
/// their passwords and roles, its settings, its machines with their tags, and those
/// revoked, which stay out.
#[test]
fn a_restored_site_has_its_users_machines_tags_and_revocations() {
    use crate::users::Role;
    let key = "test-key-0123456789abcdef0123456789";
    let (da, db) = (
        idn_common::testing::TempDir::new("idn-sm-restored-from"),
        idn_common::testing::TempDir::new("idn-sm-restored-to"),
    );
    let a = start(on_folder(&da, None), |_| {}).expect("A starts");
    let ask = |site: &Handle, method: &str, path: &str, body: &str| {
        let at = site.link_http().expect("its HTTP port");
        let (status, v) = link_http(at, method, path, Some(key), body);
        assert!(
            (200..300).contains(&status),
            "{method} {path}: {status} {v}"
        );
        v
    };
    let link = a.link().unwrap();
    link.set_user("sam", "password-one", Some(Role::Operator))
        .unwrap();
    link.set_user("viv", "password-two", Some(Role::Viewer))
        .unwrap();
    ask(&a, "PUT", "/api/site", r#"{"hold_days": 11}"#);
    let mut fps = Vec::new();
    for name in ["booth", "lost"] {
        let spki = idn_open_protocol::trust::pki::KeyFile::generate()
            .unwrap()
            .spki();
        let (_, dev) = a.authority().enrol_approved(&spki, name, "app").unwrap();
        let hello = serde_json::json!({ "name": name, "version": "test" });
        link.record_at_link(&dev.fingerprint, &hello).unwrap();
        fps.push(dev.fingerprint);
    }
    ask(
        &a,
        "PUT",
        &format!("/api/machines/{}/tags", fps[0]),
        r#"{"room": "hall"}"#,
    );
    ask(&a, "POST", &format!("/api/machines/{}/revoke", fps[1]), "");
    // What is compared: nothing in it says when a machine was last heard.
    let whole = |site: &Handle| {
        let machines = ask(site, "GET", "/api/machines", "");
        let tags: Vec<_> = machines
            .as_array()
            .unwrap()
            .iter()
            .map(|m| {
                (
                    m["fingerprint"].clone(),
                    m["name"].clone(),
                    m["tags"].clone(),
                )
            })
            .collect();
        (
            ask(site, "GET", "/api/users", ""),
            ask(site, "GET", "/api/site", "")["hold_days"].clone(),
            ask(site, "GET", "/api/revocations", ""),
            tags,
        )
    };
    let was = whole(&a);
    assert_eq!(was.0.as_array().map(Vec::len), Some(2), "{}", was.0);
    assert_eq!(was.1, 11);
    assert!(was.2.to_string().contains(&fps[1]), "{}", was.2);
    assert!(
        was.3
            .iter()
            .any(|(fp, name, tags)| fp == &fps[0] && name == "booth" && tags["room"] == "hall"),
        "{:?}",
        was.3
    );
    let backup = a.backup("a-backup-passphrase").unwrap();
    a.stop();
    let b = start(on_folder(&db, None), |_| {}).expect("B starts");
    b.stage_restore(&backup, "a-backup-passphrase", false, false)
        .unwrap();
    b.stop();
    let b = start(on_folder(&db, None), |_| {}).expect("B starts again");
    assert_eq!(whole(&b), was);
    let link = b.link().unwrap();
    let sam = |password: &str| link.site_users().verify("sam", password, None).unwrap();
    assert_eq!(sam("password-one"), Some(("sam".into(), Role::Operator)));
    assert_eq!(sam("password-two"), None);
    let active = |fp: &str| {
        b.authority()
            .devices()
            .iter()
            .any(|d| d.fingerprint == fp && !d.revoked)
    };
    assert!(active(&fps[0]) && !active(&fps[1]));
    b.stop();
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
