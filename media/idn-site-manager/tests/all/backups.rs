//! Scheduled site backups (idn-node.md §N.42), through the typed commands a host runs:
//! refused without a passphrase, a backup made now, opened again with the passphrase, the
//! oldest beyond `keep` removed here and in the storage location they are sent to, which can
//! be away for a while and can't be removed while in use, the schedule in the status without its
//! passphrase; in the full Site Manager (its link component), the store in the backup as a
//! consistent copy of the open database (§SM.8).

use idn_site_manager::host::{self, Config};
use idn_site_manager::typed::{Passphrase, SignIn, SiteCommand};
use serde_json::json;
use std::time::{Duration, Instant};

#[test]
fn scheduled_backups_are_made_kept_and_pruned() {
    let base = idn_common::testing::TempDir::new("idn-sm-backup-test");
    let (dir, out) = (base.join("sm"), base.join("share"));
    std::fs::create_dir(&out).unwrap();
    let h = host::start(
        Config {
            discovery_port: 0,
            api_port: Some(0),
            announce: false,
            ..Config::new(dir.clone())
        },
        |_| {},
    )
    .unwrap();
    let admin = idn_site_manager::users::ADMIN;
    let place = h
        .run(
            admin,
            &SiteCommand::StorageLocationAdd {
                name: "Share".into(),
                remote: SignIn(json!({"kind": "folder", "path": out})),
                scope: None,
                machine: None,
                limit: None,
                id: Some("loc-share".into()),
            },
        )
        .unwrap();
    assert_eq!(place["id"], "loc-share");
    let sched = |on: Option<bool>, pass: Option<&str>| SiteCommand::BackupSchedule {
        on,
        every_hours: Some(24),
        keep: Some(2),
        location: Some("loc-share".into()),
        folder: Some("site".into()),
        passphrase: pass.map(Passphrase::from),
    };
    assert!(
        h.run(admin, &sched(Some(true), None)).is_err(),
        "no passphrase yet"
    );
    assert!(h.run(admin, &sched(None, Some("short"))).is_err());
    h.run(admin, &sched(Some(true), Some("a long passphrase")))
        .unwrap();
    let mut files = Vec::new();
    for _ in 0..3 {
        let r = h.run(admin, &SiteCommand::BackupNow {}).unwrap();
        files.push(r["file"].as_str().unwrap().to_owned());
        // Names are by the second.
        std::thread::sleep(Duration::from_millis(1100));
    }
    let names = |folder: &std::path::Path| -> Vec<String> {
        let mut l: Vec<String> = std::fs::read_dir(folder)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        l.sort();
        l
    };
    let until = |what: &str, done: &dyn Fn() -> bool| {
        let end = Instant::now() + Duration::from_secs(60);
        while !done() {
            assert!(Instant::now() < end, "{what}");
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    let made_in = dir.join("backups");
    assert_eq!(names(&made_in), files[1..], "the oldest pruned");
    let there = out.join("site");
    until("sent", &|| names(&there) == files[1..]);
    // The location says who uses it, and can't be removed meanwhile.
    let location =
        || h.run(admin, &SiteCommand::StorageLocations {}).unwrap()["locations"][0].clone();
    until("it worked", &|| location()["state"] == "ok");
    assert_eq!(location()["used_by"], json!(["site backup"]));
    let remove = SiteCommand::StorageLocationRemove {
        id: "loc-share".into(),
        force: None,
    };
    let e = h.run(admin, &remove).unwrap_err();
    assert!(e.text.contains("site backup"), "{e}");
    // Away: the backup is made all the same, and the location says it.
    std::fs::rename(&out, base.join("away")).unwrap();
    let r = h.run(admin, &SiteCommand::BackupNow {}).unwrap();
    files.push(r["file"].as_str().unwrap().to_owned());
    assert_eq!(names(&made_in), files[2..]);
    until("said", &|| {
        let l = location();
        l["state"] != "ok" && l["state"] != "never_used"
    });
    // Back: what is owed goes there (at once after a change of the schedule).
    std::fs::rename(base.join("away"), &out).unwrap();
    until("sent after", &|| {
        h.run(admin, &sched(Some(true), None)).unwrap();
        names(&there) == files[2..]
    });
    // Without a location they stay here; it can be removed then.
    h.run(
        admin,
        &SiteCommand::BackupSchedule {
            on: None,
            every_hours: None,
            keep: None,
            location: Some(String::new()),
            folder: None,
            passphrase: None,
        },
    )
    .unwrap();
    h.run(admin, &remove).unwrap();
    let data = std::fs::read(made_in.join(&files[2])).unwrap();
    let (m, _) = idn_open_protocol::backup::open(&data, "a long passphrase").unwrap();
    assert_eq!(m.kind, "site-manager");
    assert!(idn_open_protocol::backup::open(&data, "wrong passphrase").is_err());
    h.stop();
}

/// The full Site Manager (with its link component) keeps `site.redb` open: a backup holds
/// a consistent copy of the store, made through a read transaction, not the file copied
/// as it is written; the audit is left out of it (§SM.3.3, §SM.8). A restore puts it back
/// in the folder, where it opens with the store's rows.
#[test]
fn a_backup_holds_a_copy_of_the_open_store() {
    const TOKENS: idn_store::Table<str, [u8]> = idn_store::Table::new("tokens");
    const AUDIT: idn_store::Table<u64, [u8]> = idn_store::Table::new("audit");
    let base = idn_common::testing::TempDir::new("idn-sm-backup-store");
    let (dir, back) = (base.join("sm"), base.join("back"));
    let h = host::start(
        Config {
            discovery_port: 0,
            api_port: Some(0),
            announce: false,
            link: Some(host::LinkComponent {
                http: "127.0.0.1:0".parse().unwrap(),
                api_key: "test-key-0123456789abcdef0123456789".into(),
                server: idn_site_manager::link::server::Config::default(),
            }),
            ..Config::new(dir.clone())
        },
        |_| {},
    )
    .unwrap();
    let link = h.link().expect("the link component runs");
    link.mint_token(
        Some("Batch 1".into()),
        Default::default(),
        Duration::from_secs(600),
    )
    .unwrap();
    let admin = idn_site_manager::users::ADMIN;
    h.run(
        admin,
        &SiteCommand::BackupSchedule {
            on: Some(true),
            every_hours: Some(24),
            keep: Some(2),
            location: None,
            folder: None,
            passphrase: Some("a long passphrase".into()),
        },
    )
    .unwrap();
    // The site's one audit is the store's: the change made through the API is there, and
    // no `audit.jsonl` is written beside it.
    let audit = link.audit_log(0, 100).unwrap();
    assert!(
        audit.iter().any(|(_, a)| a["action"]
            .as_str()
            .is_some_and(|x| x.contains("backup_schedule"))),
        "{audit:?}"
    );
    assert!(!dir.join("audit.jsonl").exists());
    let r = h.run(admin, &SiteCommand::BackupNow {}).unwrap();
    let data = std::fs::read(dir.join("backups").join(r["file"].as_str().unwrap())).unwrap();
    let (_, files) = idn_open_protocol::backup::open(&data, "a long passphrase").unwrap();
    assert_eq!(
        files.iter().filter(|(p, _)| p == "site.redb").count(),
        1,
        "the store, once"
    );
    // No copy-in-progress file left in the folder, none in the backup.
    assert!(!files.iter().any(|(p, _)| p.ends_with(".part")));
    h.stop();
    std::fs::create_dir_all(&back).unwrap();
    idn_open_protocol::backup::restore(&files, &back, false).unwrap();
    let copy = idn_store::Store::open_redb(&back.join("site.redb")).unwrap();
    copy.read(|r| {
        assert_eq!(r.len(TOKENS)?, 1, "the token minted is in the copy");
        assert_eq!(r.len(AUDIT)?, 0, "the audit isn't");
        Ok(())
    })
    .unwrap();
}

/// The program's `backup` and `restore` commands: a Site Manager that runs is not backed up,
/// the audit is left out, and a site put back starts with its unused enrolment tokens
/// voided and its API keys switched off. Files already there are written over only with
/// `--replace`.
#[test]
fn the_command_line_backs_up_and_restores_a_stopped_site() {
    use idn_site_manager::typed::TokenAud;
    const TOKENS: idn_store::Table<str, [u8]> = idn_store::Table::new("tokens");
    const AUDIT: idn_store::Table<u64, [u8]> = idn_store::Table::new("audit");
    let base = idn_common::testing::TempDir::new("idn-sm-backup-command");
    let (dir, back, file) = (
        base.join("sm"),
        base.join("back"),
        base.join("site.idnsite"),
    );
    let command = |data: &std::path::Path, args: &[&str]| {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_idn-site-manager"))
            .arg(args[0])
            .arg(&file)
            .args(&args[1..])
            .env("IDN_DATA", data)
            .env("IDN_BACKUP_PASSPHRASE", "a long passphrase")
            .env_remove("IDN_STORE")
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!said.contains("a long passphrase"), "{said}");
        (out.status.success(), said)
    };
    let h = host::start(
        Config {
            discovery_port: 0,
            api_port: Some(0),
            announce: false,
            link: Some(host::LinkComponent {
                http: "127.0.0.1:0".parse().unwrap(),
                api_key: "test-key-0123456789abcdef0123456789".into(),
                server: idn_site_manager::link::server::Config::default(),
            }),
            ..Config::new(dir.clone())
        },
        |_| {},
    )
    .unwrap();
    let link = h.link().expect("the link component runs");
    link.mint_token(None, Default::default(), Duration::from_secs(3600))
        .unwrap();
    h.run(
        idn_site_manager::users::ADMIN,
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
    .unwrap();
    assert!(!link.audit_log(0, 100).unwrap().is_empty());
    let (ok, said) = command(&dir, &["backup"]);
    assert!(
        !ok && said.contains("stop the Site Manager first"),
        "{said}"
    );
    assert!(!file.exists(), "nothing written while it runs");
    h.stop();

    let (ok, said) = command(&dir, &["backup"]);
    assert!(ok, "{said}");
    let rows = |site: &std::path::Path| {
        let store = idn_store::Store::open_redb(&site.join("site.redb")).unwrap();
        store.read(|r| Ok((r.len(TOKENS)?, r.len(AUDIT)?))).unwrap()
    };
    // As the file has it: the token, and no audit.
    let opened = base.join("opened");
    std::fs::create_dir_all(&opened).unwrap();
    let data = std::fs::read(&file).unwrap();
    let (m, files) = idn_open_protocol::backup::open(&data, "a long passphrase").unwrap();
    assert_eq!(m.kind, "site-manager");
    idn_open_protocol::backup::restore(&files, &opened, false).unwrap();
    assert_eq!(rows(&opened), (1, 0));

    std::fs::create_dir_all(&back).unwrap();
    let (ok, said) = command(&back, &["restore"]);
    assert!(ok, "{said}");
    assert!(said.contains("1 enrolment tokens"), "{said}");
    assert!(said.contains("1 API keys switched off"), "{said}");
    assert_eq!(rows(&back), (0, 0));
    let (ok, said) = command(&back, &["restore"]);
    assert!(!ok, "over the files there: {said}");
    let (ok, said) = command(&back, &["restore", "--replace", "--keep-api-keys"]);
    assert!(ok, "{said}");
    assert!(!said.contains("API keys switched off"), "{said}");
}
