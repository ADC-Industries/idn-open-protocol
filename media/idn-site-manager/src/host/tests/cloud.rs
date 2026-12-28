//! The cloud backup: the machines' folders and plans, its schedule, what is said when it
//! can't be made.

use super::*;

/// The folders of the programs of the machine the Site Manager runs on, handed over by its
/// Node: copied, listed and restored here, from another machine's copy too. One around the
/// site's keys never is.
#[test]
fn the_folders_of_this_machines_programs_are_copied_here() {
    use idn_open_protocol::node::folders::{OwnFolder, hand_over};
    let dir = idn_common::testing::TempDir::new("idn-sm-cloud-own-programs");
    let (copies, show) = (dir.join("copies"), dir.join("show"));
    let put = |p: std::path::PathBuf, body: &str| {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    };
    let day = "2030-01-01/show.json";
    let own = OwnFolder::settings("show", &show);
    put(own.path.join(day), "here");
    let old = "Church/settings-show/Old PC (aaaaaa)/current/2029-12-31/show.json";
    put(copies.join(old), "lost");
    let site = cloud_site(&dir);
    let state = site.api.as_ref().expect("its API serves").state.clone();
    let around = OwnFolder::recordings("odd", dir.path());
    assert!(hand_over(&dir.join("site"), &[own.clone(), around]).unwrap());
    state
        .storage_command(
            "storage.location_add",
            &serde_json::json!({"id": "loc-copies", "name": "Copies",
                "remote": {"kind": "folder", "path": copies}}),
        )
        .unwrap();
    // A location in one of the folders it would copy: refused, and nothing set.
    state
        .storage_command(
            "storage.location_add",
            &serde_json::json!({"id": "loc-inside", "name": "Inside",
                "remote": {"kind": "folder", "path": own.path.join("copies")}}),
        )
        .unwrap();
    let inside = serde_json::json!({"on": true, "location": "loc-inside", "settings": true});
    let e = state.cloud_backup(&inside).unwrap_err();
    assert_eq!(e.code, idn_common::code::Code::Conflict, "{e}");
    assert!(e.text.contains("outside that folder"), "{e}");
    assert_eq!(state.cloud_state()["on"], false);
    // (The hours far from now: nothing is copied by itself.)
    let hour = u64::from(idn_open_protocol::localtime::now().hour);
    state
        .cloud_backup(&serde_json::json!({"on": true, "folder": "Church",
            "location": "loc-copies", "settings": true, "from_hour": (hour + 12) % 24,
            "to_hour": (hour + 13) % 24}))
        .unwrap();
    state.cloud_backup_now().unwrap();
    let machine = state.cloud_state()["machine"].as_str().unwrap().to_owned();
    let folder = format!("Church/settings-show/{machine}");
    let job = |name: &str| {
        let jobs = state.cloud_state()["here"]["jobs"].clone();
        let of = |j: &&serde_json::Value| j["name"] == name;
        jobs.as_array()
            .and_then(|l| l.iter().find(of).cloned())
            .unwrap_or_default()
    };
    cloud_until(&site, "its copy finished", &|| {
        job("settings-show")["last_ok"].as_u64() > Some(0)
    });
    assert_eq!(job("settings-show")["folder"], folder.as_str());
    let copy = copies.join(&folder).join("current").join(day);
    assert_eq!(std::fs::read_to_string(copy).unwrap(), "here");
    let note = job("recordings-odd")["note"].clone();
    assert!(note.as_str().is_some_and(|n| n.contains("own folder")));
    cloud_until(&site, "it is watched", &|| {
        let c = state.cloud_state()["copies"].clone();
        c.as_array()
            .is_some_and(|l| l.iter().any(|c| c["folder"] == folder.as_str()))
    });
    // The lost machine's copy, into the folder the program has here: with no machine named,
    // or this one by its folder.
    let restore = |more: serde_json::Value| {
        let mut v = serde_json::json!({"do": "start", "job": "settings-show",
            "mode": "merge", "from": "Old PC (aaaaaa)", "keep_free": 0});
        for (k, x) in more.as_object().unwrap() {
            v[k] = x.clone();
        }
        state.cloud_backup_restore(&v)
    };
    restore(serde_json::json!({})).unwrap();
    let last = || state.cloud_state()["restore"]["site"].clone();
    cloud_until(&site, "the restore's end", &|| {
        last()["running"].is_null() && last()["last"].is_object()
    });
    assert_eq!(last()["last"]["error"], "", "{}", last());
    let came = own.path.join("2029-12-31/show.json");
    assert_eq!(std::fs::read_to_string(came).unwrap(), "lost");
    assert!(own.path.join(day).exists());
    restore(serde_json::json!({"machine": machine})).unwrap();
    // One no program here has told of, and one that isn't copied.
    for job in ["settings-other", "recordings-odd"] {
        let e = restore(serde_json::json!({"machine": machine, "job": job})).unwrap_err();
        assert_eq!(e.code, idn_common::code::Code::NotFound, "{e}");
    }
    site.stop();
}

/// The backup's location chosen anew, a machine's copy known from before: what the machine
/// said before the plan reached it is not "its files are gone". Its library emptied is.
#[test]
fn a_machine_not_sent_its_plan_yet_has_not_lost_its_files() {
    let holds = |library: bool| {
        Arc::new(CloudMachine {
            library,
            ..Default::default()
        })
    };
    let (dir, site, fp) = with_cloud_backup("idn-sm-cloud-first-plan", holds(true), None);
    let state_of = |site: &Handle| site.api.as_ref().expect("its API serves").state.clone();
    cloud_until(&site, "the machine's copy is known", &|| {
        let c = state_of(&site).cloud_state()["copies"].clone();
        c.as_array().is_some_and(|c| c.len() == 1)
    });
    site.stop();
    // The settings without their location: the machine is only asked how it does.
    let file = dir.join("site").join("cloud-backup.json");
    let mut kept: serde_json::Value = idn_common::fsutil::load_json(&file).unwrap().unwrap();
    kept["location"] = serde_json::json!("");
    idn_common::fsutil::write_private(&file, kept.to_string().as_bytes()).unwrap();
    let site = cloud_site(&dir);
    let state = state_of(&site);
    *state.link_side.lock_ok() = Some(holds(true));
    cloud_until(&site, "the machine said what it holds", &|| {
        state.cloud_state()["machines"][&fp]["answer"]["has"]["library"] == true
    });
    let lost = || {
        let (events, _, _) = state.watch.events.since(0);
        events
            .iter()
            .filter(|(_, e)| e["event"] == "cloud_backup_failed" && e["no_files"] == true)
            .count()
    };
    state
        .cloud_backup(&serde_json::json!({"location": "loc-copies"}))
        .unwrap();
    cloud_until(&site, "the machine makes its copy", &|| {
        state.cloud_state()["machines"][&fp]["answer"]["backup"].is_object()
    });
    state.cloud_poll();
    assert_eq!(lost(), 0);
    let c = state.cloud_state()["copies"].clone();
    assert_eq!(c.as_array().map(Vec::len), Some(1), "{c}");
    assert_eq!(c[0]["no_files"], false, "{c}");
    // Its library emptied: said, once.
    *state.link_side.lock_ok() = Some(holds(false));
    state
        .cloud_backup(&serde_json::json!({"overdue_days": 3}))
        .unwrap();
    cloud_until(&site, "its files are gone", &|| lost() > 0);
    state.cloud_poll();
    assert_eq!(lost(), 1);
    site.stop();
}

/// A cloud copy that is on with no storage location, and scheduled backups on without their
/// passphrase: each said at the start, once however often it starts, and ended.
#[test]
fn a_backup_that_cannot_be_made_is_said_at_the_start() {
    let dir = idn_common::testing::TempDir::new("idn-sm-backups-unset");
    cloud_site(&dir).stop();
    let kept = |file: &str, v: serde_json::Value| {
        idn_common::fsutil::write_private(&dir.join("site").join(file), v.to_string().as_bytes())
            .unwrap();
    };
    kept(
        "cloud-backup.json",
        serde_json::json!({"on": true, "remote": {"kind": "folder", "path": "/mnt/x"}}),
    );
    // (Made just now: the next isn't due for long.)
    let now = idn_common::epoch::secs();
    kept(
        crate::backups::SCHEDULE_FILE,
        serde_json::json!({"on": true, "every_hours": 24, "folder": "/mnt/x",
            "last_ok": now, "last_at": now}),
    );
    let said = |site: &Handle, name: &str| -> Vec<serde_json::Value> {
        let state = &site.api.as_ref().expect("its API serves").state;
        let (events, _, _) = state.watch.events.since(0);
        events
            .into_iter()
            .map(|(_, e)| e)
            .filter(|e| e["event"] == name)
            .collect()
    };
    let (cloud, backup) = ("cloud_backup_failed", "site_backup_failed");
    for _ in 0..2 {
        let site = cloud_site(&dir);
        let state = &site.api.as_ref().expect("its API serves").state;
        state.cloud_poll();
        state.cloud_poll();
        for name in [cloud, backup] {
            // (The site's own look may be the one that says it.)
            idn_common::testing::wait_for(name, Duration::from_secs(10), || {
                !said(&site, name).is_empty()
            });
            let l = said(&site, name);
            assert_eq!(l.len(), 1, "{l:?}");
            assert_eq!(l[0]["level"], "error");
        }
        assert_eq!(state.backups_state()["folder"], "");
        site.stop();
    }
    let site = cloud_site(&dir);
    let state = &site.api.as_ref().expect("its API serves").state;
    let copies = dir.join("copies");
    std::fs::create_dir_all(&copies).unwrap();
    state
        .storage_command(
            "storage.location_add",
            &serde_json::json!({"id": "loc-copies", "name": "Copies",
                "remote": {"kind": "folder", "path": copies}}),
        )
        .unwrap();
    // (The hours far from now: nothing is copied by itself.)
    let hour = u64::from(idn_open_protocol::localtime::now().hour);
    state
        .cloud_backup(&serde_json::json!({"location": "loc-copies",
            "from_hour": (hour + 12) % 24, "to_hour": (hour + 13) % 24}))
        .unwrap();
    state.cloud_poll();
    idn_common::testing::wait_for("its end", Duration::from_secs(10), || {
        said(&site, cloud).len() == 2
    });
    let l = said(&site, cloud);
    assert_eq!(l[1]["level"], "ok");
    assert_eq!(l[1]["over"], true);
    // The site's job says what is missing.
    let c = state.cloud_state();
    let jobs = c["here"]["jobs"].as_array().unwrap();
    let job = jobs.iter().find(|j| j["name"] == "site").unwrap();
    let note = job["note"].as_str().unwrap();
    assert!(note.contains("no passphrase is set"), "{note}");
    state
        .backup_schedule(&serde_json::json!({"passphrase": "a-backup-passphrase"}))
        .unwrap();
    state.backup_now().unwrap();
    let l = said(&site, backup);
    assert_eq!(l.len(), 2, "{l:?}");
    assert_eq!(l[1]["over"], true);
    site.stop();
}

/// The backups' and the restores' status read by the host on a new site: as the API's
/// status has them, nothing run yet. Without the API both are refused.
#[test]
fn a_new_sites_backups_and_restores_are_read_by_the_host() {
    let dir = idn_common::testing::TempDir::new("idn-sm-backups-status");
    let site = cloud_site(&dir);
    let s = site.backups_status().expect("with the API");
    let b = &s["backups"];
    assert_eq!(b["on"], false);
    assert_eq!(b["passphrase_set"], false);
    assert!(b["last_at"].is_null() && b["sent_at"].is_null(), "{b}");
    assert_eq!(b["files"], serde_json::json!([]));
    assert_eq!(s["cloud"]["on"], false);
    let r = site.restore_status().expect("with the API");
    let none = serde_json::json!({"site": {"running": null, "last": null}, "machines": {}});
    assert_eq!(r, none);
    let state = &site.api.as_ref().expect("its API serves").state;
    let http = state.status_for(crate::users::ADMIN, Some(crate::users::Role::Admin));
    assert_eq!(http["backups"], *b);
    assert_eq!(http["cloud"]["restore"], r);
    let keys = |v: &serde_json::Value| -> Vec<String> {
        v.as_object().expect("an object").keys().cloned().collect()
    };
    assert_eq!(keys(&http["cloud"]), keys(&s["cloud"]));
    site.stop();

    let dir = idn_common::testing::TempDir::new("idn-sm-backups-status-no-api");
    let site = start(
        Config {
            discovery_port: idn_common::testing::test_port(),
            announce: false,
            ..Config::new(dir.to_path_buf())
        },
        |_| {},
    )
    .expect("it starts");
    for r in [site.backups_status(), site.restore_status()] {
        assert_eq!(r.unwrap_err().code, crate::Code::NotRunning);
    }
    site.stop();
}

/// A backup schedule with a field it doesn't have, or a value of another kind, is refused and
/// nothing of it is set: it was answered as done.
#[test]
fn a_backup_schedule_with_an_unknown_field_is_refused() {
    let dir = idn_common::testing::TempDir::new("idn-sm-schedule-unknown");
    let site = cloud_site(&dir);
    let state = &site.api.as_ref().expect("its API serves").state;
    let before = state.backups_state();
    for (asked, named) in [
        (serde_json::json!({"every_hours": 12, "evry": 1}), "evry"),
        (serde_json::json!({"keep": 5, "on": "perhaps"}), "on"),
        (serde_json::json!({"keep": 5, "location": 7}), "location"),
        (serde_json::json!({"every_hours": "12"}), "every_hours"),
        (serde_json::json!({"keep": 0}), "keep"),
    ] {
        let e = state.backup_schedule(&asked).unwrap_err();
        assert_eq!(e.code, idn_common::code::Code::BadRequest, "{asked}");
        assert!(e.text.contains(named), "{asked}: {}", e.text);
        assert_eq!(state.backups_state(), before, "{asked}");
    }
    site.stop();
}

/// `BackupSchedule` with nothing set only reads: it answers the schedule, and writes no
/// file, no audit line and no log line, and sends nothing before its time.
#[test]
fn a_backup_schedule_with_nothing_set_changes_nothing() {
    let dir = idn_common::testing::TempDir::new("idn-sm-schedule-read");
    let site = cloud_site(&dir);
    let state = &site.api.as_ref().expect("its API serves").state;
    let file = dir.join("site").join(crate::backups::SCHEDULE_FILE);
    let ask = || {
        let nothing = crate::typed::SiteCommand::BackupSchedule {
            on: None,
            every_hours: None,
            keep: None,
            location: None,
            folder: None,
            passphrase: None,
        };
        site.run("admin", &nothing).expect("the schedule")
    };
    let noted = || {
        let audit = state.users.audit_log(100);
        let audited = audit.iter().filter(|e| e["action"] == "backup_schedule");
        let log = state.log.lock_ok();
        let logged = log.iter().filter(|l| l.contains("backups: "));
        (audited.count(), logged.count())
    };
    // A new site: the defaults, and no file made of them.
    let before = noted();
    let a = ask();
    assert_eq!(a["ok"], true);
    assert_eq!(a["backups"], state.backups_state());
    assert_eq!(a["backups"]["every_hours"], 24);
    assert!(!file.exists(), "nothing is written");
    assert_eq!(noted(), before);
    // One set, with a backup owed to the location, tried a moment ago.
    let out = dir.join("out");
    std::fs::create_dir(&out).unwrap();
    state
        .storage_command(
            "storage.location_add",
            &serde_json::json!({"id": "loc-1", "name": "Copies",
                "remote": {"kind": "folder", "path": out}}),
        )
        .unwrap();
    state
        .backup_schedule(&serde_json::json!({"every_hours": 12, "location": "loc-1",
            "passphrase": "a-backup-passphrase"}))
        .unwrap();
    idn_common::testing::wait_for("the first round", Duration::from_secs(30), || {
        state.backups_state()["unsent"] == false
    });
    let mut s: serde_json::Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    s["unsent"] = true.into();
    s["send_tries"] = 5.into();
    s["send_tried_at"] = idn_common::epoch::secs().into();
    idn_common::fsutil::write_private(&file, s.to_string().as_bytes()).unwrap();
    let kept = std::fs::read(&file).unwrap();
    let before = noted();
    let a = ask();
    assert_eq!(a["backups"], state.backups_state());
    assert_eq!(a["backups"]["every_hours"], 12);
    assert_eq!(a["backups"]["passphrase_set"], true);
    assert!(!a.to_string().contains("a-backup-passphrase"));
    // (The sending thread looks every 2 s for a send asked for: a try would be written down.)
    std::thread::sleep(Duration::from_millis(2500));
    assert_eq!(std::fs::read(&file).unwrap(), kept, "the schedule's file");
    assert_eq!(noted(), before);
    site.stop();
}

/// Backups are made on time while one is sent for ever; what goes to a place left behind is
/// let go of; none is begun while transfers are paused, and it goes there after.
#[test]
fn a_send_that_never_ends_holds_up_no_backup() {
    let d = idn_common::testing::TempDir::new("idn-sm-slow-send");
    let out = d.join("out");
    std::fs::create_dir(&out).unwrap();
    let site = start(
        Config {
            discovery_port: idn_common::testing::test_port(),
            api_port: Some(idn_common::testing::test_port()),
            announce: false,
            ..Config::new(d.join("sm"))
        },
        |_| {},
    )
    .expect("it starts");
    let state = &site.api.as_ref().unwrap().state;
    let storage = |cmd: &str, v: serde_json::Value| state.storage_command(cmd, &v).unwrap();
    // (So slow that the first piece is waited for longer than the test lives.)
    storage(
        "storage.location_add",
        serde_json::json!({"id": "loc-1", "name": "Slow", "limit": "100B",
            "remote": {"kind": "folder", "path": out}}),
    );
    state
        .backup_schedule(
            &serde_json::json!({"on": true, "every_hours": 1, "location": "loc-1",
            "folder": "one", "passphrase": "a-backup-passphrase"}),
        )
        .unwrap();
    let names = |folder: &std::path::Path| -> Vec<String> {
        std::fs::read_dir(folder)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect()
    };
    let whole = |folder: &str| {
        let l = names(&out.join(folder));
        l.iter().filter(|n| n.ends_with(".idnsite")).count()
    };
    let until = |what: &str, done: &dyn Fn() -> bool| {
        idn_common::testing::wait_for(what, Duration::from_secs(60), done);
    };
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (step, look) = (Duration::from_millis(20), Duration::from_millis(50));
    crate::backups::begin_every(state, stop.clone(), step, look).unwrap();
    let on_its_way = || {
        names(&out.join("one"))
            .iter()
            .any(|n| n.ends_with(".partial"))
    };
    // (The first is made by the schedule itself.)
    until("the send begun", &on_its_way);
    until("the first noted", &|| {
        state.backups_state()["last_file"] != ""
    });
    // Another is due, as if the hour had passed.
    let file = d.join("sm").join(crate::backups::SCHEDULE_FILE);
    let mut s: serde_json::Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    s["last_ok"] = 0.into();
    s["last_at"] = 0.into();
    idn_common::fsutil::write_private(&file, s.to_string().as_bytes()).unwrap();
    let made = state.backups_folder();
    let here = || {
        let l = names(&made);
        l.iter().filter(|n| n.ends_with(".idnsite")).count()
    };
    until("the next made", &|| here() == 2);
    assert!(on_its_way() && whole("one") == 0);
    assert_eq!(state.backups_state()["unsent"], true);
    // Another folder: the one that hangs isn't waited for.
    storage(
        "storage.location_change",
        serde_json::json!({"id": "loc-1", "limit": ""}),
    );
    state
        .backup_schedule(&serde_json::json!({"location": "loc-1", "folder": "two"}))
        .unwrap();
    until("all sent", &|| state.backups_state()["unsent"] == false);
    assert_eq!((whole("one"), whole("two")), (0, 2));
    assert!(!on_its_way(), "half a file left");
    assert!(state.backups_state()["sent_at"].is_u64());
    // Paused: made, not sent, and no failure; sent once it is over.
    storage("storage.live", serde_json::json!({"mode": "pause"}));
    state.backup_now().unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!((here(), whole("two")), (3, 2));
    assert_eq!(state.backups_state()["unsent"], true);
    storage("storage.live", serde_json::json!({"mode": "resume"}));
    until("sent after it", &|| whole("two") == 3);
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    site.stop();
}
