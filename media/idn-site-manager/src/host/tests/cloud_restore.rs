//! Restores from the cloud backup: a machine or a Site Manager taking the place of a lost
//! one.

use super::*;

/// A site put back without the key its locations' sign-ins are sealed with (a site backup
/// leaves it out): no machine is told to drop its plan, the copies' records stay, and the
/// location is said not to work, once, until its sign-in is given again.
#[test]
fn a_site_restored_without_its_key_leaves_the_machines_their_plans() {
    let machine = Arc::new(CloudMachine {
        library: true,
        ..Default::default()
    });
    let store = serde_json::json!({"kind": "s3", "endpoint": "http://127.0.0.1:9",
        "bucket": "copies", "access_key": "AKIAEXAMPLEKEY7890",
        "secret_key": "s3-secret-example-0123456789"});
    let (dir, site, _) = with_cloud_backup("idn-sm-cloud-no-key", machine.clone(), Some(store));
    let known = |site: &Handle| {
        let state = &site.api.as_ref().expect("its API serves").state;
        state.cloud_state()["copies"].clone()
    };
    cloud_until(&site, "the machine's copy is known", &|| {
        known(&site).as_array().is_some_and(|c| c.len() == 1)
    });
    site.stop();
    std::fs::remove_file(dir.join("site").join(idn_cloud::sealed::KEY_FILE)).unwrap();
    let before = machine.sent().len();
    let site = cloud_site(&dir);
    let state = &site.api.as_ref().expect("its API serves").state;
    *state.link_side.lock_ok() = Some(machine.clone());
    let said = || {
        let (events, _, _) = state.watch.events.since(0);
        events
            .iter()
            .filter(|(_, e)| e["event"] == idn_storage::health::FAILED)
            .count()
    };
    cloud_until(&site, "the machine asked again, and it is said", &|| {
        machine.sent()[before..].iter().any(|b| b["status"] == true) && said() > 0
    });
    let sent = machine.sent();
    assert!(
        sent.iter()
            .all(|b| b.get("plan").is_none_or(|p| !p.is_null())),
        "told to drop its plan: {sent:?}"
    );
    let c = known(&site);
    assert_eq!(
        (c[0]["last_ok"].as_u64(), c[0]["failing"].as_bool()),
        (Some(5), Some(false))
    );
    let st = state.cloud_state();
    assert_eq!(st["on"], true);
    assert_ne!(st["location_error"], "");
    state.cloud_backup_now().unwrap_err();
    let locations = state.storage_state()["locations"].clone();
    assert_eq!(
        locations[0]["machines"]["site-manager"]["code"],
        "sign_in_unreadable"
    );
    // The sign-in given again: the machine is sent the plan as before, and it was said once.
    let before = machine.sent().len();
    state
        .storage_command(
            "storage.location_change",
            &serde_json::json!({"id": "loc-copies", "remote": {
                "access_key": "AKIAEXAMPLEKEY7890",
                "secret_key": "s3-secret-example-0123456789"}}),
        )
        .unwrap();
    assert_eq!(state.cloud_state()["location_error"], "");
    cloud_until(&site, "the plan sent again", &|| {
        machine.sent()[before..]
            .iter()
            .any(|b| b["plan"].is_object())
    });
    assert_eq!(said(), 1);
    site.stop();
}

/// A machine that holds nothing is sent no plan, and is handed the sign-in with a restore
/// alone; the answer to who asked says nothing of it.
#[test]
fn a_machine_with_nothing_is_handed_the_sign_in_with_its_restore() {
    let machine = Arc::new(CloudMachine::default());
    let (dir, site, fp) = with_cloud_backup("idn-sm-cloud-restore-new", machine.clone(), None);
    let state = &site.api.as_ref().expect("its API serves").state;
    cloud_until(&site, "the machine told there is no plan for it", &|| {
        machine
            .sent()
            .iter()
            .any(|b| b.get("plan").is_some_and(serde_json::Value::is_null))
    });
    let answer = state
        .cloud_backup_restore(&serde_json::json!({
            "do": "start", "job": "library", "machine": fp, "mode": "merge"}))
        .unwrap();
    let copies = dir.join("copies").to_string_lossy().into_owned();
    assert!(!answer.to_string().contains(&copies), "{answer}");
    let sent = machine.sent();
    let restores: Vec<_> = sent.iter().filter(|b| b["restore"].is_object()).collect();
    assert_eq!(restores.len(), 1);
    // (The machine may not have the location yet.)
    let theirs = idn_storage::Storage::at(&dir.join("theirs"));
    let plan = idn_cloud::Plan::from_json(&restores[0]["restore"]["plan"], &theirs).unwrap();
    assert_eq!(plan.folder, "Church");
    assert!(plan.machine.starts_with("Stage PC ("), "{}", plan.machine);
    assert_eq!(plan.location.remote.to_json()["path"], copies);
    assert!(
        sent.iter().all(|b| !b["plan"].is_object()),
        "a plan to keep: {sent:?}"
    );
    site.stop();
}

/// A lost machine's copy is restored onto another, and its folder given to that one: the
/// plan it is sent copies there from then on. A machine that is connected keeps its own.
#[test]
fn a_machine_takes_the_place_of_a_lost_one() {
    let machine = Arc::new(CloudMachine {
        library: true,
        ..Default::default()
    });
    let (_dir, site, fp) = with_cloud_backup("idn-sm-cloud-adopt", machine.clone(), None);
    let state = &site.api.as_ref().expect("its API serves").state;
    let lost = "Old PC (aa11bb)";
    let last_plan = || {
        let sent = machine.sent();
        let last = sent.iter().rev().find(|b| b["plan"].is_object());
        last.map(|b| b["plan"]["machine"].as_str().unwrap().to_owned())
    };
    cloud_until(&site, "the machine's own folder", &|| {
        last_plan().is_some_and(|f| f.starts_with("Stage PC ("))
    });
    // Its copy, asked for with the machine it is of; a folder is named on a machine only.
    let look = |more: serde_json::Value| {
        let mut v = serde_json::json!({"job": "library", "machine": fp, "from": lost});
        for (k, x) in more.as_object().unwrap() {
            v[k] = x.clone();
        }
        state.restore_preview(&v)
    };
    look(serde_json::json!({})).unwrap();
    let asked = machine
        .sent()
        .into_iter()
        .find(|b| b["restore"].is_object())
        .unwrap();
    assert_eq!(asked["restore"]["do"], "look");
    assert_eq!(asked["restore"]["from"], lost);
    let e = look(serde_json::json!({"to": "/srv/x"})).unwrap_err();
    assert!(e.text.starts_with("to:"), "{e}");
    let adopt = |old: &str, machine: &str| {
        state.restore_adopt_machine(&serde_json::json!({"old_folder": old, "machine": machine}))
    };
    let other = idn_open_protocol::trust::pki::KeyFile::generate().unwrap();
    site.authority()
        .enrol_approved(&other.spki(), "Lobby", "app")
        .unwrap();
    let e = adopt(lost, "nobody").unwrap_err();
    assert!(e.text.starts_with("machine:"), "{e}");
    let its = format!("Lobby ({})", other.fingerprint()[..6].to_lowercase());
    let e = adopt(&its, &fp).unwrap_err();
    assert!(e.text.contains("is connected"), "{e}");
    let r = adopt(lost, &fp).unwrap();
    assert_eq!(
        (r["machine"].as_str(), &r["folder"]),
        (Some(&*fp), &lost.into())
    );
    assert!(r["was"].as_str().unwrap().starts_with("Stage PC ("), "{r}");
    cloud_until(&site, "the lost machine's folder", &|| {
        last_plan().as_deref() == Some(lost)
    });
    site.stop();
}

/// A new Site Manager takes the place of a lost one from what a destination holds alone:
/// listed, its newest backup staged with the passphrase, the lost one's site at the next
/// start, its folder in the destination still its own, nothing to type in again with the
/// recovery file.
#[test]
fn a_new_site_manager_takes_the_place_of_a_lost_one() {
    let d = idn_common::testing::TempDir::new("idn-sm-take-place");
    let cfg = |dir: &str| Config {
        discovery_port: idn_common::testing::test_port(),
        api_port: Some(idn_common::testing::test_port()),
        announce: false,
        ..Config::new(d.join(dir))
    };
    let copies = d.join("copies");
    std::fs::create_dir_all(&copies).unwrap();
    let remote = serde_json::json!({"kind": "folder", "path": copies});
    let a = start(cfg("a"), |_| {}).expect("A starts");
    let site_a = a.authority().ca_fingerprint();
    let recovery = {
        let state = &a.api.as_ref().unwrap().state;
        for (id, name, remote) in [
            ("loc-copies", "Copies", remote.clone()),
            (
                "loc-store",
                "Store",
                serde_json::json!({"kind": "s3", "endpoint": "https://s3.example.invalid",
                    "bucket": "media", "access_key": "AKIAEXAMPLEKEY7890",
                    "secret_key": "s3-secret-example-0123456789"}),
            ),
        ] {
            state
                .storage_command(
                    "storage.location_add",
                    &serde_json::json!({"id": id, "name": name, "remote": remote}),
                )
                .unwrap();
        }
        state
            .cloud_backup(&serde_json::json!({"on": true, "location": "loc-copies"}))
            .unwrap();
        let r = state
            .storage_command(
                "storage.recovery_export",
                &serde_json::json!({"passphrase": "a-backup-passphrase"}),
            )
            .unwrap();
        r["data"].as_str().unwrap().to_owned()
    };
    let settings = d.join("a").join("cloud-backup.json");
    let folder = {
        let v: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&settings).unwrap()).unwrap();
        v["machines"][&site_a].as_str().unwrap().to_owned()
    };
    let backup = a.backup("a-backup-passphrase").unwrap();
    a.stop();
    let there = copies.join("IDN/site").join(&folder).join("current");
    std::fs::create_dir_all(&there).unwrap();
    let name = "site-backup-o-1-20300102-030405.idnsite";
    std::fs::write(there.join(name), &backup).unwrap();
    // The new one: nothing set up.
    let b = start(cfg("b"), |_| {}).expect("B starts");
    let state = &b.api.as_ref().unwrap().state;
    state
        .restore_sources(&serde_json::json!({"remote": remote}))
        .unwrap();
    idn_common::testing::wait_for("the list", Duration::from_secs(60), || {
        state.restore_sources_state()["sources"]["running"].is_null()
    });
    let l = state.restore_sources_state()["sources"]["last"].clone();
    let listed = l["copies"].as_array().unwrap();
    assert!(
        listed
            .iter()
            .any(|c| c["kind"] == "site" && c["machine"] == *folder),
        "{l}"
    );
    let take = |pass: &str, backups: &str| {
        let r = state.restore_take_place(&serde_json::json!({"recovery": recovery,
            "name": "Copies", "from": folder, "passphrase": pass, "backup_passphrase": backups}))?;
        assert_eq!(r["ok"], true);
        let now = || state.restore_sources_state()["take_place"].clone();
        idn_common::testing::wait_for("its end", Duration::from_secs(60), || {
            now()["running"].is_null()
        });
        Ok::<_, String>(now()["last"].clone())
    };
    let e = take("another-passphrase", "").unwrap_err();
    assert!(!e.contains("another-passphrase"), "{e}");
    // What goes wrong once it runs is in its state; nothing of it is left here.
    let r = take("a-backup-passphrase", "another-passphrase").unwrap();
    let e = r["error"].as_str().unwrap();
    assert!(!e.is_empty() && !e.contains("another-passphrase"), "{r}");
    assert!(r["restart"].is_null());
    assert!(state.storage.here.locations().is_empty());
    // The lost site's backup is not among this one's until it is staged.
    let here = state.backups_folder().join(name);
    assert!(!here.exists());
    let server = voice_server_on(&d.join("b"));
    let r = take("a-backup-passphrase", "").unwrap();
    let first = r["stop_first"].as_str().unwrap_or_default();
    assert!(first.contains("idn-voice-server"), "{r}");
    drop(server);
    assert!(here.is_file() && !state.backups_folder().join("taking-over").exists());
    assert_eq!((&r["restart"], &r["file"]), (&true.into(), &name.into()));
    assert_eq!(
        (&r["error"], &r["folder_known"]),
        (&"".into(), &true.into())
    );
    // One entered between that and the restart is kept.
    state
        .storage_command(
            "storage.location_add",
            &serde_json::json!({"id": "loc-late", "name": "Late", "remote": remote}),
        )
        .unwrap();
    b.stop();
    let b = start(cfg("b"), |_| {}).expect("B starts again");
    assert_eq!(b.authority().ca_fingerprint(), site_a);
    let state = &b.api.as_ref().unwrap().state;
    // Nothing is typed in again: the locations came with the recovery file, sealed with this
    // machine's key now, and the cloud backup goes on where it did, in the same folder.
    let c = state.cloud_state();
    assert_eq!(
        (&c["on"], &c["location"]),
        (&true.into(), &"loc-copies".into())
    );
    assert_eq!(c["location_error"], "");
    assert_eq!(c["machine"], folder);
    let all = state.storage.here.locations();
    let secrets = all.get("loc-store").unwrap().remote.to_json();
    assert_eq!(secrets["secret_key"], "s3-secret-example-0123456789");
    assert_eq!(all.get("loc-late").unwrap().name, "Late");
    // The scheduled backups go on with the passphrase given.
    assert_eq!(state.backups_state()["passphrase_set"], true);
    b.stop();
}

/// A site's backup restored onto another machine: the locations entered there before and
/// after it was staged are the ones the site has then, not the backup's, whose sign-ins only
/// the lost machine could open.
#[test]
fn a_restored_site_keeps_the_locations_entered_on_the_new_machine() {
    let d = idn_common::testing::TempDir::new("idn-sm-restore-locations");
    let cfg = |dir: &str| Config {
        discovery_port: idn_common::testing::test_port(),
        api_port: Some(idn_common::testing::test_port()),
        announce: false,
        ..Config::new(d.join(dir))
    };
    let add = |h: &Handle, id: &str, key: &str| {
        let state = &h.api.as_ref().unwrap().state;
        let v = serde_json::json!({"id": id, "name": id, "remote": {"kind": "s3",
            "endpoint": "https://s3.example.invalid", "bucket": "media",
            "access_key": "AKIAEXAMPLEKEY7890", "secret_key": key}});
        state.storage_command("storage.location_add", &v).unwrap();
    };
    let a = start(cfg("a"), |_| {}).expect("A starts");
    for id in ["loc-1", "loc-2", "loc-3"] {
        add(&a, id, "the-lost-machines-key");
    }
    let site_a = a.authority().ca_fingerprint();
    let backup = a.backup("a-backup-passphrase").unwrap();
    a.stop();
    let b = start(cfg("b"), |_| {}).expect("B starts");
    add(&b, "loc-1", "entered-before-it");
    b.stage_restore(&backup, "a-backup-passphrase", false, false)
        .unwrap();
    add(&b, "loc-2", "entered-after-it");
    b.stop();
    let b = start(cfg("b"), |_| {}).expect("B starts again");
    assert_eq!(b.authority().ca_fingerprint(), site_a);
    let state = &b.api.as_ref().unwrap().state;
    let all = state.storage.here.locations();
    let key = |id: &str| all.get(id).unwrap().remote.to_json()["secret_key"].clone();
    assert_eq!(key("loc-1"), "entered-before-it");
    assert_eq!(key("loc-2"), "entered-after-it");
    assert!(all.listed("loc-3").is_some_and(|l| l.location.is_err()));
    b.stop();
}
