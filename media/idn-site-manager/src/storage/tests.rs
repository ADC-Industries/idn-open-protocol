use super::*;
use idn_common::testing::{TempDir, test_port};
use std::time::Instant;

/// The site's machines on the link: each has the storage locations of a Node's in a folder
/// of its own.
struct Machines {
    dir: PathBuf,
    sent: Mutex<Vec<(String, Value)>>,
    refuse: Mutex<bool>,
    /// Those that aren't connected.
    away: Mutex<BTreeSet<String>>,
    /// The locations each one's features name.
    wants: Mutex<BTreeMap<String, Vec<String>>>,
    /// What each holds that the cloud backup copies.
    has: Mutex<BTreeMap<String, Value>>,
}

impl Machines {
    fn sent(&self) -> Vec<(String, Value)> {
        self.sent.lock_ok().clone()
    }

    /// The features of `fp` name `ids` from now on, and no others.
    fn want(&self, fp: &str, ids: &[&str]) {
        let ids = ids.iter().map(|i| (*i).to_owned()).collect();
        self.wants.lock_ok().insert(fp.to_owned(), ids);
    }

    /// The ids of the locations `fp` was last sent, `None` before any item had some.
    fn last_given(&self, fp: &str) -> Option<Vec<String>> {
        let sent = self.sent.lock_ok();
        let whole = sent.iter().rev().filter(|(to, _)| to == fp);
        let last = whole.map(|(_, v)| v).find(|v| v["locations"].is_array())?;
        Some(ids(&last["locations"]))
    }

    fn of(&self, fp: &str) -> Arc<Storage> {
        let live = idn_storage::Live::new();
        Storage::with(&self.dir.join(&fp[..8]), None, live, None)
    }
}

impl machine_ops::LinkSide for Machines {
    fn online(&self, fp: &str) -> bool {
        !self.away.lock_ok().contains(fp)
    }

    fn request(
        &self,
        fp: &str,
        kind: &str,
        payload: Vec<u8>,
        _timeout: Duration,
    ) -> io::Result<(u8, Vec<u8>)> {
        if kind != LINK_STORAGE {
            let has = self.has.lock_ok().get(fp).cloned();
            let answer = json!({ "has": has });
            return Ok((idn_link::wire::ST_OK, answer.to_string().into_bytes()));
        }
        let v: Value = serde_json::from_slice(&payload).unwrap();
        self.sent.lock_ok().push((fp.to_owned(), v.clone()));
        if *self.refuse.lock_ok() {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "no answer"));
        }
        let s = self.of(fp);
        if let Some(given) = v["locations"].as_array() {
            let given = given.iter().map(|l| Location::from_json(l).unwrap());
            let keep = ids_in(&v["keep"]);
            s.locations()
                .take_site("site", given.collect(), &keep)
                .unwrap();
        }
        let wants = self.wants.lock_ok().get(fp).cloned().unwrap_or_default();
        for (i, id) in wants.iter().enumerate() {
            s.set_use(&format!("media library {i}"), Some(id));
        }
        if let Some(id) = v["test"].as_str() {
            s.test(id).unwrap();
        }
        let list: Vec<Value> = s
            .locations()
            .list()
            .iter()
            .map(|l| json!({"id": l.id, "health": s.health(&l.id).to_json()}))
            .collect();
        let live = match v["live"].is_null() {
            true => Value::Null,
            false => json!({"mode": v["live"]["mode"]}),
        };
        let answer = json!({"locations": list, "wants": s.wants(), "live": live});
        Ok((idn_link::wire::ST_OK, answer.to_string().into_bytes()))
    }
}

/// The ids of the locations in the list `v`.
fn ids(v: &Value) -> Vec<String> {
    let all = v.as_array().into_iter().flatten();
    all.map(|l| l["id"].as_str().unwrap().to_owned()).collect()
}

/// The ids in the list `v`.
fn ids_in(v: &Value) -> Vec<String> {
    let all = v.as_array().into_iter().flatten();
    all.map(|i| i.as_str().unwrap().to_owned()).collect()
}

/// The site kept in `d`, started.
fn started(d: &TempDir) -> crate::host::Handle {
    crate::host::start(
        crate::host::Config {
            dir: d.join("site"),
            passphrase: None,
            discovery_port: test_port(),
            api_port: Some(test_port()),
            announce: false,
            open_new_site: None,
            password: None,
            restored: false,
            host: None,
            node: None,
            voice: false,
            messaging: None,
            programs_dir: None,
            log_name: None,
            link: None,
        },
        |_| {},
    )
    .expect("it starts")
}

/// A site with the machines `names`, their stand-ins, and their fingerprints.
fn site(d: &TempDir, names: &[&str]) -> (crate::host::Handle, Arc<Machines>, Vec<String>) {
    let site = started(d);
    let mut fps = Vec::new();
    for n in names {
        let key = idn_open_protocol::trust::pki::KeyFile::generate().unwrap();
        site.authority()
            .enrol_approved(&key.spki(), n, "app")
            .unwrap();
        let all = site.authority().devices();
        fps.push(all.into_iter().find(|x| x.name == *n).unwrap().fingerprint);
    }
    let m = Arc::new(Machines {
        dir: d.join("machines"),
        sent: Mutex::default(),
        refuse: Mutex::default(),
        away: Mutex::default(),
        wants: Mutex::default(),
        has: Mutex::default(),
    });
    let state = site.state_of_tests();
    *state.link_side.lock_ok() = Some(m.clone());
    (site, m, fps)
}

/// The machines asked again and again until `done`.
fn until(state: &Arc<State>, what: &str, done: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < end, "{what}");
        state.storage_poll();
        std::thread::sleep(Duration::from_millis(30));
    }
}

#[test]
fn the_list_is_the_sites_and_each_machine_has_its_part() {
    let d = TempDir::new("site-storage");
    let (site, link, fps) = site(&d, &["Stage PC", "Booth PC"]);
    let state = site.state_of_tests();
    // Nothing set up: no machine is bothered.
    state.storage_poll();
    std::thread::sleep(Duration::from_millis(100));
    assert!(link.sent().is_empty());
    link.want(&fps[0], &["loc-store", "loc-disk"]);
    link.want(&fps[1], &["loc-store"]);
    let run = |cmd: &str, v: Value| state.storage_command(cmd, &v);
    let store = run(
        "storage.location_add",
        json!({"id": "loc-store", "name": "Store", "limit": "5M", "remote": {"kind": "smb", "host": "nas",
            "user": "idn", "pass": "hunter2hunter2", "share": "media"}}),
    )
    .unwrap();
    assert_eq!(store["location"]["scope"], "site");
    let disk = d.join("disk");
    std::fs::create_dir(&disk).unwrap();
    let on_stage = json!({"id": "loc-disk", "name": "Disk", "machine": fps[0],
        "remote": {"kind": "folder", "path": disk}});
    let disk_id = run("storage.location_add", on_stage).unwrap()["id"].clone();
    let nowhere = json!({"name": "X", "machine": "abcd",
        "remote": {"kind": "folder", "path": disk}});
    assert!(run("storage.location_add", nowhere).is_err());
    until(&state, "both told", || {
        let s = state.storage_state();
        s["locations"][1]["machines"][&fps[0]].is_object()
            && fps
                .iter()
                .all(|fp| s["locations"][0]["machines"][fp].is_object())
    });
    // Each with the sign-in it needs, and only its own.
    for (fp, v) in link.sent() {
        for l in v["locations"].as_array().into_iter().flatten() {
            assert!(l["scope"] == "site" || fp == fps[0], "{fp}: {l}");
            assert!(l["name"] != "Store" || l["remote"]["pass"] == "hunter2hunter2");
        }
    }
    // Told once: nothing new, nothing sent.
    let none_asked = || !state.storage.running.lock_ok().asking;
    until(&state, "all answered", none_asked);
    let n = link.sent().len();
    state.storage_poll();
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(link.sent().len(), n);
    // What is shown holds no sign-in.
    let shown = run("storage.locations", json!({})).unwrap();
    assert!(!shown.to_string().contains("hunter2"), "{shown}");
    assert_eq!(shown["worst"], "never_used");
    // In use on a machine: not removed. Tested there.
    let e = run("storage.location_remove", json!({"id": disk_id})).unwrap_err();
    assert!(e.text.contains("Stage PC: media library"), "{e}");
    let t = run("storage.location_test", json!({"id": disk_id})).unwrap();
    assert_eq!((&t["ok"], &t["machine"]), (&json!(true), &json!(fps[0])));
    let elsewhere = json!({"id": disk_id, "machine": fps[1]});
    assert!(run("storage.location_test", elsewhere).is_err());
    assert_eq!(state.storage_state()["locations"][1]["state"], "ok");
    // A change that leaves the sign-in out keeps it, and reaches the machines.
    // (Another folder of the share, while machines use it: only when that is meant.)
    let mut change = json!({"id": store["id"], "limit": "1M", "remote": {"path": "idn"}});
    let e = run("storage.location_change", change.clone()).unwrap_err();
    assert!(
        e.text.contains("moved") && e.text.contains("Booth PC: media library"),
        "{e}"
    );
    change["moved"] = json!(true);
    run("storage.location_change", change).unwrap();
    until(&state, "told of the change", || {
        link.sent().iter().any(|(_, v)| {
            v["locations"][0]["limit"] == "1M"
                && v["locations"][0]["remote"]["pass"] == "hunter2hunter2"
        })
    });
    // The recovery file, its locations as they were.
    let r = run(
        "storage.recovery_export",
        json!({"passphrase": "a long passphrase"}),
    )
    .unwrap();
    let b = idn_common::text::unbase64(r["data"].as_str().unwrap()).unwrap();
    let back = idn_storage::recovery::open(&b, "a long passphrase").unwrap();
    assert_eq!(back.len(), 2);
    assert!(run("storage.recovery_export", json!({"passphrase": "short"})).is_err());
    site.stop();
}

/// Asks every machine again at the next look, as after a while.
fn a_while_later(state: &State) {
    for m in state.storage.running.lock_ok().machines.values_mut() {
        m.at = m.at.saturating_sub(ASK_WANTS);
    }
}

/// A machine is sent the site's locations it uses and no others: none, the one the cloud
/// backup's plan names where the plan goes, the ones its features name; and what it no longer
/// uses is gone there.
#[test]
fn a_machine_is_sent_only_what_it_uses() {
    let d = TempDir::new("site-storage-uses");
    let (site, link, fps) = site(&d, &["Lobby", "Stage PC", "Booth PC"]);
    let state = site.state_of_tests();
    let [lobby, stage, booth] = [0, 1, 2].map(|i| fps[i].as_str());
    {
        let mut has = link.has.lock_ok();
        has.insert(lobby.into(), json!({"library": false, "recordings": false}));
        has.insert(stage.into(), json!({"library": true, "recordings": false}));
        has.insert(booth.into(), json!({"library": false, "recordings": false}));
    }
    link.want(booth, &["loc-b"]);
    for id in ["loc-a", "loc-b"] {
        let store = json!({"id": id, "name": id, "remote": {"kind": "s3",
            "endpoint": "http://127.0.0.1:9", "bucket": "idn", "access_key": "AKIDEXAMPLE1234",
            "secret_key": format!("secret-of-{id}")}});
        state
            .storage_command("storage.location_add", &store)
            .unwrap();
    }
    // (The hours far from now: nothing is copied by itself.)
    let hour = u64::from(idn_open_protocol::localtime::now().hour);
    state
        .cloud_backup(&json!({"on": true, "location": "loc-a",
            "from_hour": (hour + 12) % 24, "to_hour": (hour + 13) % 24}))
        .unwrap();
    let given = |fp: &str| link.last_given(fp).unwrap_or_default();
    let heard = |fp: &str| {
        let r = state.storage.running.lock_ok();
        r.machines.get(fp).is_some_and(|m| m.wants.is_some())
    };
    let polled = |what: &str, done: &dyn Fn() -> bool| {
        until(&state, what, || {
            state.cloud_poll();
            done()
        });
    };
    polled("each its own", &|| {
        given(stage) == ["loc-a"] && given(booth) == ["loc-b"] && heard(lobby)
    });
    // The first item is before anything is known of a machine: it names none of them.
    let sent = link.sent();
    for fp in [lobby, booth] {
        let (_, first) = sent.iter().find(|(to, _)| to == fp).unwrap();
        assert!(ids(&first["locations"]).is_empty(), "{first}");
        assert!(ids_in(&first["keep"]).is_empty(), "{first}");
    }
    let to = |fp: &str| {
        let sent = link.sent().into_iter().filter(|(to, _)| to == fp);
        sent.map(|(_, v)| v.to_string()).collect::<String>()
    };
    assert!(!to(lobby).contains("secret-of-"));
    assert!(!to(stage).contains("secret-of-loc-b") && !to(booth).contains("secret-of-loc-a"));
    // Not tested where nothing uses it: that would send it there.
    let test = json!({"id": "loc-b", "machine": lobby});
    let e = state
        .storage_command("storage.location_test", &test)
        .unwrap_err();
    assert!(e.text.contains("nothing there uses loc-b"), "{e}");
    // A feature names another one: heard when the machine is next asked, with nothing sent to
    // ask, and the new set follows.
    link.want(booth, &["loc-a"]);
    a_while_later(&state);
    polled("the other one", &|| given(booth) == ["loc-a"]);
    assert!(link.sent().contains(&(booth.to_owned(), json!({}))));
    let its = || {
        let list = link.of(booth).locations().list();
        list.into_iter().map(|l| l.id).collect::<Vec<_>>()
    };
    polled("and the one before gone there", &|| its() == ["loc-a"]);
    link.want(booth, &[]);
    a_while_later(&state);
    polled("none any more", &|| its().is_empty());
    assert!(!to(lobby).contains("secret-of-"));
    site.stop();
}

/// When a machine is sent its locations, and when it is only asked.
#[test]
fn a_machine_is_due_its_locations_or_a_question() {
    let item = json!({"locations": []});
    let mut m = Machine {
        sent: "h".into(),
        sent_at: 1000,
        at: 1000,
        ..Default::default()
    };
    let due =
        |m: &Machine, hash: &str, wants: bool, now: u64| m.due(item.clone(), hash, wants, now);
    assert_eq!(due(&m, "h", true, 1000 + ASK_WANTS - 1), None);
    assert_eq!(due(&m, "h", true, 1000 + ASK_WANTS), Some(json!({})));
    assert_eq!(due(&m, "h", false, 1000 + ASK_WANTS), None);
    // Another set, or a long time: sent.
    assert_eq!(due(&m, "h2", true, 1001), Some(item.clone()));
    m.at = 1000 + ASK_EVERY - 1;
    assert_eq!(due(&m, "h", true, 1000 + ASK_EVERY), Some(item.clone()));
    // One that didn't answer: a while after.
    m.error = "no answer".into();
    assert_eq!(due(&m, "h2", true, m.at + 1), None);
    assert_eq!(due(&m, "h2", true, m.at + ASK_AGAIN), Some(item.clone()));
}

#[test]
fn a_pause_reaches_the_machines_and_one_can_go_on() {
    let d = TempDir::new("site-storage-live");
    let (site, link, fps) = site(&d, &["Stage PC", "Booth PC"]);
    let state = site.state_of_tests();
    let live = |v: Value| state.storage_command("storage.live", &v);
    let says = |fp: &str| state.storage_state()["live"]["now"][fp]["mode"].clone();
    live(json!({"mode": "pause"})).unwrap();
    assert_eq!(says(SITE_MANAGER), "pause");
    until(&state, "both paused", || {
        fps.iter().all(|fp| says(fp) == "pause")
    });
    live(json!({"mode": "resume", "machine": fps[1]})).unwrap();
    until(&state, "one goes on", || says(&fps[1]).is_null());
    assert_eq!(says(&fps[0]), "pause");
    live(json!({"mode": "slow", "limit": "2M"})).unwrap();
    until(&state, "both slowed", || {
        fps.iter().all(|fp| says(fp) == "slow")
    });
    live(json!({"mode": "resume"})).unwrap();
    assert!(says(SITE_MANAGER).is_null());
    until(&state, "both go on", || {
        fps.iter().all(|fp| says(fp).is_null())
    });
    assert!(live(json!({"mode": "slow"})).is_err());
    assert!(live(json!({"mode": "pause", "machine": "abcd"})).is_err());
    // One that doesn't answer is said so, and not asked at every look.
    *link.refuse.lock_ok() = true;
    live(json!({"mode": "pause"})).unwrap();
    until(&state, "the error is shown", || {
        let e = state.storage_state()["machine_errors"].clone();
        fps.iter().all(|fp| e[fp] == "no answer")
    });
    let n = link.sent().len();
    for _ in 0..5 {
        state.storage_poll();
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(link.sent().len(), n);
    live(json!({"mode": "resume"})).unwrap();
    site.stop();
}

#[test]
fn orders_for_the_site_and_for_one_machine() {
    let pause = LiveRule {
        mode: LiveMode::Pause,
        lift_after: idn_storage::live::LIFT_AFTER,
    };
    let mut o = Orders::default();
    assert!(!o.any() && o.of("a").is_none());
    o.give(Some("a"), Some(&pause));
    assert!(o.of("a").is_some() && o.of("b").is_none());
    o.give(Some("a"), None);
    assert!(!o.any());
    o.give(None, Some(&pause));
    o.give(Some("a"), None);
    assert!(o.of("a").is_none() && o.of("b").is_some());
    // Read back after a restart.
    let d = TempDir::new("site-storage-orders");
    let f = d.join("orders.json");
    std::fs::write(&f, o.to_json().to_string()).unwrap();
    let back = Orders::load(&f);
    assert!(back.of("a").is_none());
    assert_eq!(back.of("b"), o.of("b"));
    o.give(None, None);
    assert!(!o.any());
}

#[test]
fn one_sign_for_a_location_used_on_some_machines() {
    use Works::*;
    assert_eq!(of_all(&[]), NeverUsed);
    assert_eq!(of_all(&[NeverUsed, Ok]), Ok);
    assert_eq!(of_all(&[NeverUsed, Ok, Failing]), Failing);
}

/// Two features on one location: both named as its users, one limit for the two, one event
/// for an outage both meet, and it stays while either uses it.
#[test]
fn two_features_share_a_location() {
    let d = TempDir::new("site-storage-shared");
    let (site, _, fps) = site(&d, &["Stage PC"]);
    let state = site.state_of_tests();
    let run = |cmd: &str, v: Value| state.storage_command(cmd, &v);
    let copies = d.join("copies");
    std::fs::create_dir(&copies).unwrap();
    for (id, name, machine) in [
        ("loc-a", "Disk", SITE_MANAGER),
        ("loc-b", "Stage disk", fps[0].as_str()),
    ] {
        run(
            "storage.location_add",
            json!({"id": id, "name": name, "machine": machine, "limit": "5M",
                "remote": {"kind": "folder", "path": copies}}),
        )
        .unwrap();
    }
    state.cloud_backup(&json!({"location": "loc-a"})).unwrap();
    // (The site's backups are made here: not into another machine's folder.)
    let e = state
        .backup_schedule(&json!({"location": "loc-b"}))
        .unwrap_err();
    assert!(e.text.contains("another machine"), "{e}");
    state
        .backup_schedule(&json!({"location": "loc-a", "folder": "site"}))
        .unwrap();
    assert_eq!(
        state.storage_state()["locations"][0]["used_by"],
        json!(["cloud copy", "site backup"])
    );
    // One limit, whichever feature opens it, and a change of it for both.
    let here = &state.storage.here;
    let open = |folder: &str| here.open("loc-a", folder, Arc::default()).unwrap();
    let (cloud, backups) = (open("IDN"), open("site"));
    assert!(Arc::ptr_eq(
        &here.speed_of("loc-a"),
        &here.speed_of("loc-a")
    ));
    run(
        "storage.location_change",
        json!({"id": "loc-a", "limit": "1M"}),
    )
    .unwrap();
    assert_eq!(here.speed_of("loc-a").limit(), "1M");
    assert!(!cloud.stale() && !backups.stale(), "a limit is followed");
    // Both fail on it: said once, and its end once.
    let said = |over: bool| {
        let (events, _, _) = state.watch.events.since(0);
        events
            .iter()
            .filter(|(_, e)| {
                e["event"] == idn_storage::health::FAILED && (e["over"] == true) == over
            })
            .count()
    };
    let e = idn_rclone::place::told(idn_rclone::place::Trouble::NotReached, "gone");
    for _ in 0..2 {
        here.report_failed("loc-a", &e);
    }
    assert_eq!((said(false), said(true)), (1, 0));
    here.report_ok("loc-a");
    here.report_ok("loc-a");
    assert_eq!((said(false), said(true)), (1, 1));
    // Each lets go of it by itself.
    let remove = || run("storage.location_remove", json!({"id": "loc-a"}));
    let e = remove().unwrap_err();
    assert!(e.text.contains("cloud copy, site backup"), "{e}");
    state.cloud_backup(&json!({"location": ""})).unwrap();
    let e = remove().unwrap_err();
    assert!(
        e.text.contains("site backup") && !e.text.contains("cloud"),
        "{e}"
    );
    state.backup_schedule(&json!({"location": ""})).unwrap();
    remove().unwrap();
    assert!(cloud.stale() && backups.stale(), "gone");
    site.stop();
}

fn s3(id: &str) -> Value {
    json!({"id": id, "name": id, "remote": {"kind": "s3", "endpoint": "http://127.0.0.1:9",
        "bucket": "idn", "access_key": "AKIDEXAMPLE1234", "secret_key": format!("secret-of-{id}")}})
}

/// What a machine uses is known after a restart of the Site Manager, the machine away or not:
/// it keeps it, and it isn't removed. Of a machine that never said, that is said too.
#[test]
fn what_the_machines_use_is_known_after_a_restart() {
    let d = TempDir::new("site-storage-restart");
    let (site, link, fps) = site(&d, &["Lobby", "Booth PC"]);
    let state = site.state_of_tests();
    let (lobby, booth) = (fps[0].as_str(), fps[1].as_str());
    link.away.lock_ok().insert(lobby.into());
    link.want(booth, &["loc-a", "loc-later"]);
    for id in ["loc-a", "loc-b"] {
        state
            .storage_command("storage.location_add", &s3(id))
            .unwrap();
    }
    until(&state, "it is had there", || {
        let used = state.storage_state()["locations"][0]["used_by"].clone();
        used == json!(["Booth PC: media library 0"])
    });
    drop(state);
    site.stop();
    let kept = std::fs::read_to_string(d.join("site").join(MACHINES_FILE)).unwrap();
    assert!(
        kept.contains("loc-later") && !kept.contains("secret-of"),
        "{kept}"
    );

    let site = started(&d);
    let state = site.state_of_tests();
    // (Nobody has answered yet: its machine is given what it uses, and no other's named.)
    let (item, _) = state.storage.item(booth, None);
    assert_eq!(ids(&item["locations"]), ["loc-a"]);
    assert!(ids_in(&item["keep"]).is_empty(), "{item}");
    let (item, _) = state.storage.item(lobby, None);
    assert!(
        ids(&item["locations"]).is_empty() && ids_in(&item["keep"]).is_empty(),
        "{item}"
    );
    *state.link_side.lock_ok() = Some(link.clone());
    link.away.lock_ok().insert(booth.into());
    let remove = |id: &str, force: bool| {
        let v = json!({"id": id, "force": force});
        state.storage_command("storage.location_remove", &v)
    };
    let e = remove("loc-a", false).unwrap_err();
    assert!(
        e.text.contains("Booth PC: media library 0") && e.text.contains("Lobby: not known"),
        "{e}"
    );
    // One that only the machine never heard from could use.
    let e = remove("loc-b", false).unwrap_err();
    assert!(e.text.contains("Lobby") && !e.text.contains("Booth"), "{e}");
    link.away.lock_ok().remove(lobby);
    until(&state, "it said it uses none", || {
        !state.storage.running.lock_ok().asking && remove("loc-b", false).is_ok()
    });
    remove("loc-a", true).unwrap();
    // What a feature here uses isn't removed whatever is said.
    state
        .storage_command("storage.location_add", &s3("loc-c"))
        .unwrap();
    state.cloud_backup(&json!({"location": "loc-c"})).unwrap();
    assert!(
        remove("loc-c", true)
            .unwrap_err()
            .text
            .contains("cloud copy")
    );
    site.stop();
}

/// A location is taken from a machine that uses it only when that is meant, and never from a
/// feature here.
#[test]
fn another_scope_leaves_no_machine_without_its_location() {
    let d = TempDir::new("site-storage-scope");
    let (site, link, fps) = site(&d, &["Stage PC", "Booth PC"]);
    let state = site.state_of_tests();
    let run = |cmd: &str, v: Value| state.storage_command(cmd, &v);
    link.want(&fps[1], &["loc-a"]);
    run("storage.location_add", s3("loc-a")).unwrap();
    until(&state, "it is used", || {
        state.storage_state()["locations"][0]["used_by"] == json!(["Booth PC: media library 0"])
    });
    let to = |machine: &str, force: bool| {
        run(
            "storage.location_change",
            json!({"id": "loc-a", "scope": "machine", "machine": machine, "force": force}),
        )
    };
    let e = to(&fps[0], false).unwrap_err();
    assert!(
        e.text.contains("Booth PC: media library") && e.text.contains("force"),
        "{e}"
    );
    to(&fps[1], false).unwrap();
    run(
        "storage.location_change",
        json!({"id": "loc-a", "scope": "site"}),
    )
    .unwrap();
    to(&fps[0], true).unwrap();
    to(SITE_MANAGER, true).unwrap();
    state.cloud_backup(&json!({"location": "loc-a"})).unwrap();
    let e = to(&fps[0], true).unwrap_err();
    assert!(e.text.contains("cloud copy"), "{e}");
    site.stop();
}

/// A location refused here and on the machines gets the right key: the site's one sign says so
/// at once, for a machine that is away too, and stays so with what the machines answer.
#[test]
fn a_corrected_sign_in_is_no_longer_shown_as_refused() {
    let d = TempDir::new("site-storage-corrected");
    let (site, link, fps) = site(&d, &["Stage PC", "Booth PC"]);
    let state = site.state_of_tests();
    let run = |cmd: &str, v: Value| state.storage_command(cmd, &v).unwrap();
    for fp in &fps {
        link.want(fp, &["loc-a"]);
    }
    run("storage.location_add", s3("loc-a"));
    let refused = idn_rclone::place::told(idn_rclone::place::Trouble::Refused, "no");
    let has = |fp: &str| link.of(fp).locations().listed("loc-a").is_some();
    until(&state, "sent", || fps.iter().all(|fp| has(fp)));
    state.storage.here.report_failed("loc-a", &refused);
    for fp in &fps {
        link.of(fp).report_failed("loc-a", &refused);
    }
    let shown = |fp: &str| state.storage_state()["locations"][0]["machines"][fp]["state"].clone();
    until(&state, "refused everywhere", || {
        a_while_later(&state);
        fps.iter().all(|fp| shown(fp) == "refused")
    });
    let all_answered = || !state.storage.running.lock_ok().asking;
    until(&state, "all answered", all_answered);
    link.away.lock_ok().insert(fps[1].clone());
    // Another limit is no reason to think it works.
    run(
        "storage.location_change",
        json!({"id": "loc-a", "limit": "5M"}),
    );
    assert_eq!(state.storage_state()["locations"][0]["state"], "refused");
    let key = json!({"id": "loc-a", "remote": {"secret_key": "the-right-one"}});
    run("storage.location_change", key);
    let new_key = || {
        let sent = link.sent();
        sent.iter()
            .any(|(_, v)| v["locations"][0]["remote"]["secret_key"] == "the-right-one")
    };
    let its = |s: &Value| s["locations"][0]["state"].clone();
    assert_eq!(its(&state.storage_state()), "never_used");
    until(&state, "the new key sent", || new_key() && all_answered());
    let s = state.storage_state();
    assert_eq!(
        (its(&s), &s["worst"]),
        (json!("never_used"), &json!("never_used"))
    );
    assert_eq!(link.of(&fps[0]).health("loc-a").state, Works::NeverUsed);
    site.stop();
}

/// Another place is told from a new sign-in to the same one.
#[test]
fn a_new_sign_in_is_no_other_place() {
    let d = TempDir::new("site-storage-places");
    let all = idn_storage::Locations::load(d.path());
    let mut n = 0;
    let mut moved = |remote: Value, change: Value| {
        n += 1;
        let v = json!({"name": format!("L{n}"), "remote": remote});
        let l = Location::from_call(&v, SITE_MANAGER).unwrap();
        let id = l.id.clone();
        all.add(l).unwrap();
        moves(&all.listed(&id).unwrap(), &json!({ "remote": change })).unwrap()
    };
    let s3 = json!({"kind": "s3", "endpoint": "http://nas:9000", "bucket": "a",
        "access_key": "AKIDEXAMPLE1234", "secret_key": "s", "path": "idn"});
    let smb = json!({"kind": "smb", "host": "nas", "user": "a", "pass": "p", "share": "media"});
    let drive = json!({"kind": "drive", "token": "{}"});
    let folder = json!({"kind": "folder", "path": "/srv/a"});
    let sftp = json!({"kind": "rclone", "fs": ":sftp,host=nas,user=a,pass='x:,y':media/idn"});
    for (r, same) in [
        (
            &s3,
            json!({"access_key": "AKIDEXAMPLE5678", "secret_key": "t"}),
        ),
        (
            &s3,
            json!({"endpoint": "http://NAS:9000/", "path": "/idn/"}),
        ),
        (&s3, json!({"ca": "/etc/ca.pem", "region": "garage"})),
        (&smb, json!({"user": "b", "pass": "q", "port": 445})),
        (&drive, json!({"token": "{\"a\":1}"})),
        (&folder, json!({"path": "/srv/a/", "create": true})),
        (
            &sftp,
            json!({"fs": ":sftp,user=b,host=nas,pass=z:media/idn"}),
        ),
    ] {
        assert!(!moved(r.clone(), same.clone()), "{same}");
    }
    for (r, other) in [
        (&s3, json!({"bucket": "b"})),
        (&s3, json!({"path": ""})),
        (
            &s3,
            json!({"endpoint": "http://nas2:9000", "access_key": "AKIDEXAMPLE1234", "secret_key": "s"}),
        ),
        (&s3, smb.clone()),
        (&smb, json!({"host": "nas2", "pass": "p"})),
        (&smb, json!({"share": "other"})),
        (&drive, json!({"folder": "Copies"})),
        (&drive, json!({"shared_drive": "0AB"})),
        (&folder, json!({"path": "/srv/b"})),
        (
            &sftp,
            json!({"fs": ":sftp,host=nas2,user=a,pass=z:media/idn"}),
        ),
        (&sftp, json!({"fs": ":sftp,host=nas,user=a,pass=z:media"})),
    ] {
        assert!(moved(r.clone(), other.clone()), "{other}");
    }
}

/// A pause holds for a Site Manager started again whose work folder is gone, and ends when it
/// would have.
#[test]
fn an_order_is_kept_without_the_work_folder() {
    let d = TempDir::new("site-storage-orders-kept");
    let pause = LiveRule {
        mode: LiveMode::Pause,
        lift_after: idn_storage::live::LIFT_AFTER,
    };
    let s = SiteStorage::new(d.path());
    s.running.lock_ok().orders.give(None, Some(&pause));
    s.save_orders().unwrap();
    let id = s.running.lock_ok().orders.of("a").unwrap().id.clone();
    drop(s);
    let _ = std::fs::remove_dir_all(d.join(idn_storage::WORK_DIR));
    let s = SiteStorage::new(d.path());
    assert_eq!(s.running.lock_ok().orders.of("a").unwrap().id, id);
    // Its time over while nothing ran: it holds no more.
    let file = d.join(ORDERS_FILE);
    let mut v: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    v["site"]["lifts_at"] = json!(idn_common::epoch::secs() - 1);
    std::fs::write(&file, v.to_string()).unwrap();
    let s = SiteStorage::new(d.path());
    assert!(s.running.lock_ok().orders.of("a").is_none());
}

/// A program that has no storage locations uses none; one known to use some that says so is
/// only stopping.
#[test]
fn a_program_without_storage_locations_uses_none() {
    let d = TempDir::new("site-storage-none");
    let s = SiteStorage::new(d.path());
    assert!(s.uses_none("a"));
    let hears = |wants: Value| s.answered("a", String::new(), false, &Ok(json!({"wants": wants})));
    assert!(hears(json!([])), "that is new");
    assert!(!hears(json!([])));
    assert!(s.uses_none("a"));
    assert!(hears(json!(["loc-a"])));
    assert!(!s.uses_none("a"));
    // (No answer: what it said before stays.)
    assert!(!s.answered("a", String::new(), false, &Err("away".into())));
    assert!(!s.uses_none("a"));
}

/// What a machine said of a location's next try isn't shown once that time has come, and what
/// it tells by itself is shown at once.
#[test]
fn a_next_try_on_a_machine_is_never_shown_once_it_has_passed() {
    let d = TempDir::new("site-storage-next-retry");
    let (site, link, fps) = site(&d, &["Stage PC"]);
    let state = site.state_of_tests();
    let fp = fps[0].as_str();
    link.want(fp, &["loc-a"]);
    state
        .storage_command("storage.location_add", &s3("loc-a"))
        .unwrap();
    let shown = || state.storage_state()["locations"][0]["machines"][fp].clone();
    until(&state, "the machine said how it does", || {
        shown().is_object()
    });
    let all_answered = || !state.storage.running.lock_ok().asking;
    until(&state, "all answered", all_answered);
    let told = |works: &str, next_retry: Option<u64>| {
        let health = json!({"state": works, "next_retry": next_retry, "error": ""});
        state.storage.told(fp, "loc-a", &health);
        let h = shown();
        (h["state"].clone(), h["next_retry"].clone())
    };
    let now = idn_common::epoch::secs();
    let failing = json!("failing");
    // It waits for a later try; that time comes with nothing more said; it runs; it worked.
    assert_eq!(
        told("failing", Some(now + 600)),
        (failing.clone(), json!(now + 600))
    );
    assert_eq!(
        told("failing", Some(now - 1)),
        (failing.clone(), Value::Null)
    );
    assert_eq!(told("failing", None), (failing, Value::Null));
    assert_eq!(told("ok", None), (json!("ok"), Value::Null));
    // A location the machine never spoke of, and no health at all: nothing changes.
    let health = json!({"state": "failing"});
    state.storage.told(fp, "loc-b", &health);
    state.storage.told("no-machine", "loc-a", &health);
    state.storage.told(fp, "loc-a", &Value::Null);
    assert_eq!(shown()["state"], "ok");
    site.stop();
}
