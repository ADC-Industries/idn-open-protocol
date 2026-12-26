use super::*;
use idn_common::testing::{TempDir, test_port};
use serde_json::json;

/// The site kept in `d`, started.
fn started(d: &TempDir) -> crate::host::Handle {
    crate::host::start(
        crate::host::Config {
            discovery_port: test_port(),
            api_port: Some(test_port()),
            announce: false,
            ..crate::host::Config::new(d.join("site"))
        },
        |_| {},
    )
    .expect("it starts")
}

/// Presets that can't be read (a folder where their file is) are neither saved over nor
/// said not to be there.
#[test]
fn presets_that_cant_be_read_are_not_saved_over() {
    let d = TempDir::new("idn-sm-presets-unread");
    let site = started(&d);
    let state = site.state_of_tests();
    let file = state.dir.join(presets::FILE);
    let away = state.dir.join("away");
    state
        .write_presets(&[json!({"name": "Sunday", "saved": 1, "receivers": []})])
        .unwrap();
    std::fs::rename(&file, &away).unwrap();
    std::fs::create_dir(&file).unwrap();
    assert_eq!(state.delete_preset("Sunday").unwrap_err().code, Code::Busy);
    assert_eq!(state.recall_preset("Sunday").unwrap_err().code, Code::Busy);
    assert!(state.presets().is_empty());
    assert!(file.is_dir(), "left where it is");
    std::fs::remove_dir(&file).unwrap();
    std::fs::rename(&away, &file).unwrap();
    assert_eq!(state.presets().len(), 1);
    state.delete_preset("Sunday").unwrap();
    site.stop();
}

/// A machine the site doesn't know is not "offline".
#[test]
fn settings_copied_from_an_unknown_machine_are_not_found() {
    let d = TempDir::new("idn-sm-copy-from");
    let site = started(&d);
    let state = site.state_of_tests();
    let key = idn_open_protocol::trust::pki::KeyFile::generate().unwrap();
    site.authority()
        .enrol_approved(&key.spki(), "Stage PC", "app")
        .unwrap();
    let from = |fp: &str| {
        let v = json!({"from": fp, "to": ["ab"]});
        state.copy_settings(&v).unwrap_err().code
    };
    assert_eq!(from(&"ab".repeat(32)), Code::NotFound);
    assert_eq!(from(&key.fingerprint()), Code::MachineOffline);
    site.stop();
}

/// A schedule that can't be read is left where it is, a change refused, the status saying
/// why; a damaged one is set aside, and that is said as a failed site backup.
#[test]
fn a_backup_schedule_that_cant_be_read_is_not_switched_off() {
    let d = TempDir::new("idn-sm-schedule-unread");
    let site = started(&d);
    let state = site.state_of_tests();
    let file = state.dir.join("backup-schedule.json");
    let away = state.dir.join("away");
    state
        .backup_schedule(&json!({"on": true, "every_hours": 12, "passphrase": "a long passphrase"}))
        .unwrap();
    assert_eq!(state.backups_state()["on"], true);
    std::fs::rename(&file, &away).unwrap();
    std::fs::create_dir(&file).unwrap();
    let change = json!({"keep": 3});
    assert_eq!(state.backup_schedule(&change).unwrap_err().code, Code::Busy);
    let shown = state.backups_state();
    assert_eq!(
        (&shown["on"], &shown["every_hours"]),
        (&json!(true), &json!(12))
    );
    assert!(shown["last_error"].as_str().is_some_and(|e| !e.is_empty()));
    assert!(file.is_dir(), "left where it is");
    std::fs::remove_dir(&file).unwrap();
    std::fs::rename(&away, &file).unwrap();
    state.backup_schedule(&change).unwrap();
    let shown = state.backups_state();
    assert_eq!((&shown["on"], &shown["keep"]), (&json!(true), &json!(3)));
    let failed = || {
        let (events, _, _) = state.watch.events.since(0);
        let failed = |e: &serde_json::Value| {
            e["event"] == "site_backup_failed"
                && e["error"].as_str().is_some_and(|e| e.contains("damaged"))
        };
        events.iter().filter(|(_, e)| failed(e)).count()
    };
    assert_eq!(failed(), 0);
    std::fs::write(&file, b"{\"on\": tru").unwrap();
    assert_eq!(state.backups_state()["on"], false);
    let end = std::time::Instant::now() + Duration::from_secs(30);
    while failed() == 0 {
        assert!(std::time::Instant::now() < end, "said");
        std::thread::sleep(Duration::from_millis(30));
    }
    state.backups_state();
    assert_eq!(failed(), 1);
    assert_eq!(idn_common::fsutil::set_aside_copies(&file).len(), 1);
    site.stop();
}

/// While the schedule's file can't be written, a failed backup counts all the same: said
/// once and shown in the status; a change a person makes later keeps it.
#[cfg(unix)]
#[test]
fn a_failed_backup_counts_while_the_schedule_cant_be_written() {
    use std::os::unix::fs::PermissionsExt as _;
    let d = TempDir::new("idn-sm-schedule-unwritten");
    let site = started(&d);
    let state = site.state_of_tests();
    // (On, with no passphrase: each run fails.)
    let file = state.dir.join("backup-schedule.json");
    std::fs::write(&file, b"{\"on\": true, \"every_hours\": 12}").unwrap();
    let mode = |m: u32| {
        std::fs::set_permissions(&state.dir, std::fs::Permissions::from_mode(m)).unwrap();
    };
    mode(0o500);
    if std::fs::write(state.dir.join("probe"), b"").is_ok() {
        // (Run as root, which may write anywhere.)
        mode(0o700);
        site.stop();
        return;
    }
    let made = [state.backup_now(), state.backup_now()];
    let shown = state.backups_state();
    let (events, _, _) = state.watch.events.since(0);
    let kept = std::fs::read_to_string(&file).unwrap();
    mode(0o700);
    assert!(made.iter().all(Result::is_err));
    let said = |e: &serde_json::Value| e["event"] == "site_backup_failed";
    assert_eq!(events.iter().filter(|(_, e)| said(e)).count(), 1);
    let why = shown["last_error"].as_str().unwrap();
    assert!(why.contains("no passphrase"), "{why}");
    assert!(!kept.contains("no passphrase"), "{kept}");
    state.backup_schedule(&json!({"keep": 3})).unwrap();
    let kept: serde_json::Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    assert_eq!((&kept["tries"], &kept["keep"]), (&json!(2), &json!(3)));
    site.stop();
}
