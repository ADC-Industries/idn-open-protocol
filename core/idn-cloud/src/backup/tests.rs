use super::*;
use idn_open_protocol::localtime::LocalTime;

#[test]
fn a_wait_between_looks_ends_at_a_stop() {
    let stop = Arc::new(AtomicBool::new(false));
    assert!(wait_unless_stopped(Duration::from_millis(20), &stop));
    let s = stop.clone();
    let t = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        s.store(true, Ordering::Relaxed);
    });
    let began = Instant::now();
    assert!(!wait_unless_stopped(LOOK, &stop));
    assert!(began.elapsed() < Duration::from_secs(2));
    t.join().unwrap();
}

fn at(day: u8, hour: u8) -> LocalTime {
    LocalTime {
        year: 2026,
        month: 12,
        day,
        hour,
        minute: 0,
        second: 0,
        weekday: 0,
    }
}

fn job(name: &str) -> Job {
    Job {
        name: name.into(),
        source: PathBuf::from("/srv/media"),
        exclude: vec!["/.library/trash/**".into()],
    }
}

#[test]
fn its_hours() {
    assert_eq!(night(1, 5, &at(14, 0)), None);
    assert_eq!(night(1, 5, &at(14, 1)).as_deref(), Some("2026-12-14"));
    assert_eq!(night(1, 5, &at(14, 5)), None);
    // Across midnight: one night from 22 to 4.
    assert_eq!(night(22, 4, &at(14, 23)).as_deref(), Some("2026-12-14"));
    assert_eq!(night(22, 4, &at(15, 3)).as_deref(), Some("2026-12-14"));
    assert_eq!(day_before(2027, 1, 1), (2026, 12, 31));
    assert_eq!(day_before(2028, 3, 1), (2028, 2, 29));
    assert_eq!(night(22, 4, &at(15, 12)), None);
    assert!(night(0, 0, &at(15, 12)).is_some());
}

#[test]
fn dates_as_days() {
    assert_eq!(days_since_1970("1970-01-01"), Some(0));
    assert_eq!(days_since_1970("2026-12-14"), Some(20_801));
    assert_eq!(days_since_1970("2026-13-14"), None);
    assert_eq!(days_since_1970("later"), None);
}

#[test]
fn machines_have_folders_of_their_own() {
    let fp = "3FA9C1D2E3F4";
    assert_eq!(machine_folder("Stage PC", fp, 6), "Stage PC (3fa9c1)");
    // Two machines of one name: apart by their fingerprints.
    assert_ne!(
        machine_folder("Stage PC", "aaaaaa11", 6),
        machine_folder("Stage PC", "bbbbbb11", 6)
    );
    // What no remote or system takes in a folder's name.
    assert_eq!(machine_folder("a/b\\c:d*?", "ab", 6), "a_b_c_d__ (ab)");
    assert_eq!(machine_folder(" .hidden. ", "ab", 6), "hidden (ab)");
    assert_eq!(machine_folder("", "ab", 6), "machine (ab)");
    assert!(folder_name_ok(&machine_folder("Stage PC", fp, 6)));
    assert!(!folder_name_ok(""));
    assert!(!folder_name_ok("a/b"));
    assert!(!folder_name_ok(".."));
    assert!(!folder_name_ok(" x"));
}

#[test]
fn two_jobs_never_share_a_folder() {
    let f = job_folders(&[job("library"), job("Library"), job("library"), job("a/b")]);
    assert_eq!(f, ["library", "Library (2)", "library (3)", "a_b"]);
}

#[test]
fn each_job_of_each_machine_in_its_own_folder() {
    let plan = Plan {
        remote: Remote::Folder {
            path: "/mnt/nas".into(),
            mount: None,
            create: false,
        },
        folder: "IDN/".into(),
        machine: "Stage PC (3fa9c1)".into(),
        jobs: vec![job("library")],
        ..Default::default()
    };
    assert_eq!(plan.job_path("library"), "IDN/library/Stage PC (3fa9c1)");
    let p = sync_params(&plan, &plan.jobs[0], "library", "2026-12-14/031500");
    assert_eq!(p["dstFs"], "/mnt/nas/IDN/library/Stage PC (3fa9c1)/current");
    assert_eq!(
        p["_config"]["BackupDir"],
        "/mnt/nas/IDN/library/Stage PC (3fa9c1)/removed/2026-12-14/031500"
    );
    assert_eq!(p["_async"], true);
    assert_eq!(p["_filter"]["ExcludeRule"][0], "/.library/trash/**");
    // At the remote's top.
    let top = Plan {
        folder: String::new(),
        ..plan
    };
    assert_eq!(top.job_path("site"), "site/Stage PC (3fa9c1)");
}

#[test]
fn a_plan_names_its_machine() {
    let plan = Plan {
        remote: Remote::Folder {
            path: "/mnt/nas".into(),
            mount: None,
            create: false,
        },
        folder: "IDN".into(),
        machine: "Stage PC (3fa9c1)".into(),
        limit: "5M".into(),
        ..Default::default()
    };
    assert_eq!(Plan::from_json(&plan.to_json()).unwrap(), plan);
    let mut v = plan.to_json();
    v["machine"] = json!("");
    assert!(Plan::from_json(&v).is_err());
    v["machine"] = json!("../other");
    assert!(Plan::from_json(&v).is_err());
}

#[test]
fn a_plan_says_when_a_run_is_held_back() {
    let plan = Plan {
        machine: "box".into(),
        remote: Remote::Folder {
            path: "/mnt/nas".into(),
            mount: None,
            create: false,
        },
        hold_back_percent: 80,
        ..Default::default()
    };
    let mut v = plan.to_json();
    assert_eq!(Plan::from_json(&v).unwrap().hold_back_percent, 80);
    // (Half when it isn't said; more than all is refused.)
    v.as_object_mut().unwrap().remove("hold_back_percent");
    assert_eq!(Plan::from_json(&v).unwrap().hold_back_percent, 50);
    v["hold_back_percent"] = json!(101);
    assert!(Plan::from_json(&v).is_err());
    v["hold_back_percent"] = json!(0);
    assert_eq!(Plan::from_json(&v).unwrap().hold_back_percent, 0);
}

#[test]
fn files_passed_over_are_named_in_the_warning() {
    assert_eq!(skipped_warning(&[]), "");
    let names: Vec<String> = (0..7).map(|n| format!("{n}\n.wav")).collect();
    let w = skipped_warning(&names);
    assert!(
        w.contains("0\u{fffd}.wav, 1") && w.contains(" and 2 more"),
        "{w}"
    );
    assert!(!w.contains('\n') && !w.contains("5\u{fffd}"), "{w}");
}

/// A round over a file whose name a copy can't keep finishes, and the job's status names
/// it until a round finds none.
#[cfg(target_os = "linux")]
#[test]
fn a_round_passes_over_an_odd_name_and_says_so() {
    use std::os::unix::ffi::OsStrExt as _;
    let d = idn_common::testing::TempDir::new("idn-cloud-backup-odd-name");
    let (src, dest) = (d.join("media"), d.join("dest"));
    std::fs::create_dir_all(&src).unwrap();
    std::fs::create_dir_all(&dest).unwrap();
    std::fs::write(src.join("a.txt"), "one").unwrap();
    let odd = src.join(std::ffi::OsStr::from_bytes(b"caf\xe9.wav"));
    std::fs::write(&odd, "x").unwrap();
    let plan = Plan {
        remote: Remote::Folder {
            path: dest.to_string_lossy().into_owned(),
            mount: None,
            create: false,
        },
        machine: "box".into(),
        jobs: vec![Job {
            name: "media".into(),
            source: src.clone(),
            exclude: Vec::new(),
        }],
        ..Default::default()
    };
    let b = Backup::start(d.join("work"), plan);
    let round = |after: u64| {
        b.run_now();
        let end = Instant::now() + Duration::from_secs(20);
        loop {
            let j = b.status()["jobs"][0].clone();
            if (j["running"] == false && j["last_ok"].as_u64().unwrap() > after)
                || Instant::now() > end
            {
                return j;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let j = round(0);
    assert_eq!(j["last_error"], "", "{j}");
    assert!(
        j["warning"].as_str().unwrap().contains("caf\u{fffd}.wav"),
        "{j}"
    );
    assert!(dest.join("media/box/current/a.txt").exists());
    std::fs::remove_file(&odd).unwrap();
    std::thread::sleep(Duration::from_millis(1100));
    let j = round(j["last_ok"].as_u64().unwrap());
    assert_eq!(j["warning"], "", "{j}");
}

#[test]
fn a_new_speed_doesnt_start_the_copy_again() {
    let plan = Plan {
        remote: Remote::Folder {
            path: "/mnt/nas".into(),
            mount: None,
            create: false,
        },
        folder: "IDN".into(),
        machine: "Stage PC (3fa9c1)".into(),
        jobs: vec![job("library")],
        limit: "5M".into(),
        ..Default::default()
    };
    let k = start_key(&plan);
    // Only the speed: the running copy takes it (its rclone told).
    for limit in ["1M", "", "8M:off"] {
        let p = Plan {
            limit: limit.into(),
            ..plan.clone()
        };
        assert_eq!(start_key(&p), k, "{limit}");
    }
    // Hours, remote, jobs: a new copy.
    let hours = Plan {
        from_hour: 2,
        ..plan.clone()
    };
    assert_ne!(start_key(&hours), k);
    let jobs = Plan {
        jobs: vec![job("library"), job("recordings-desk")],
        ..plan.clone()
    };
    assert_ne!(start_key(&jobs), k);
    let elsewhere = Plan {
        remote: Remote::Folder {
            path: "/mnt/other".into(),
            mount: None,
            create: false,
        },
        ..plan
    };
    assert_ne!(start_key(&elsewhere), k);
}

#[test]
fn failed_copies_wait_longer_each_time() {
    assert_eq!(retry_wait(1), Duration::from_secs(60));
    assert_eq!(retry_wait(2), Duration::from_secs(120));
    assert_eq!(retry_wait(4), Duration::from_secs(480));
    assert_eq!(retry_wait(5), Duration::from_secs(900));
    assert_eq!(retry_wait(60), Duration::from_secs(900));
}

#[test]
fn a_failed_copy_says_when() {
    let mut js = JobState::default();
    failed(&mut js, "the remote: unreachable", true, None, "now-1");
    assert!(js.failed_at > 0);
    assert_eq!(js.last_error, "the remote: unreachable");
    // Tried again once (a "now"), then done for the round.
    assert!(js.retry.is_some());
    failed(&mut js, "the remote: unreachable", true, None, "now-1");
    assert!(js.is_done("now-1") && js.done_night.is_empty());
    assert!(js.failed_at > 0);
}

#[test]
fn a_job_cut_off_by_the_hours_goes_after_the_others() {
    assert_eq!(run_order(&[]), Vec::<usize>::new());
    assert_eq!(run_order(&[false, false, false]), [0, 1, 2]);
    // The library cut off last night: the recordings first, then it.
    assert_eq!(run_order(&[true, false, false]), [1, 2, 0]);
    assert_eq!(run_order(&[false, true, false, true]), [0, 2, 1, 3]);
    assert_eq!(run_order(&[true, true]), [0, 1]);
}

#[test]
fn a_file_too_large_for_the_hours_said() {
    // As the manual gives core/stats' answer, two files on their way.
    let s = json!({"bytes": 10, "speed": 1000.0, "transferring": [
        {"bytes": 5, "eta": 10, "name": "a.wav", "percentage": 1, "speed": 2000.0,
            "speedAvg": 1900.0, "size": 1000},
        {"bytes": 5, "eta": null, "name": "Easter/service.mp4", "percentage": 0,
            "speed": 20480.0, "speedAvg": 0.0, "size": 314_572_800u64}
    ]});
    let f = in_flight(&s).unwrap();
    assert_eq!(
        (f.name.as_str(), f.size),
        ("Easter/service.mp4", 314_572_800)
    );
    let mut plan = Plan {
        from_hour: 1,
        to_hour: 2,
        limit: "20k".into(),
        ..Default::default()
    };
    assert_eq!(
        cut_warning(&f, &plan, &plan.limit),
        "a file of 300 MB (Easter/service.mp4) can't be sent within the hours at \
             20 KB/s (the cap 20k): widen the hours or raise the cap"
    );
    // One that fits the hours (all day), cut off because it began late.
    plan.to_hour = 1;
    assert!(cut_warning(&f, &plan, &plan.limit).contains("sent again whole next time"));
    // A file with no speed of its own: the copy's.
    let s = json!({"speed": 50.0, "transferring": [{"name": "b", "size": 4096}]});
    assert_eq!(in_flight(&s).unwrap().speed, 50.0);
    assert_eq!(in_flight(&json!({"transferring": []})), None);
    assert_eq!(in_flight(&json!({})), None);
    assert_eq!(hours_secs(22, 4), 6 * 3600);
    assert_eq!(hours_secs(3, 3), 86_400);
    assert_eq!(size_text(1536.0 * 1024.0 * 1024.0), "1.5 GB");
    assert_eq!(size_text(12.0), "12 B");
}

#[test]
fn files_counted_from_rclones_answers() {
    // As the manual gives core/stats' answer.
    let s = json!({"bytes": 5_000_000, "checks": 3, "transfers": 2, "totalTransfers": 4,
            "errors": 0, "speed": 1000.5});
    assert_eq!(stats_counts(&s), (5_000_000, 2));
    // core/transferred: one sent, one only checked, one failed, one deleted.
    let t = json!({"transferred": [
        {"name": "a.mp4", "size": 10, "bytes": 10, "checked": false, "what": "transferring",
            "timestamp": 1, "error": "", "jobid": 3},
        {"name": "b.mp4", "size": 10, "bytes": 0, "checked": true, "what": "checking",
            "timestamp": 1, "error": "", "jobid": 3},
        {"name": "c.mp4", "size": 10, "bytes": 4, "checked": false, "what": "transferring",
            "timestamp": 1, "error": "connection reset", "jobid": 3},
        {"name": "d.mp4", "size": 10, "bytes": 0, "checked": true, "what": "deleting",
            "timestamp": 1, "error": "", "jobid": 3}
    ]});
    assert_eq!(transferred_files(&t), 1);
    assert_eq!(transferred_files(&json!({})), 0);
}

#[test]
fn the_readable_index_beside_the_library() {
    let d = std::env::temp_dir().join(format!("idn-cloud-index-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    // No library there: nothing written.
    put_readable_index(&d, Ok("{}".into()));
    assert!(!d.join(READABLE_INDEX).exists());
    std::fs::create_dir_all(d.join(".library")).unwrap();
    put_readable_index(&d, Ok(r#"{"items": []}"#.into()));
    assert_eq!(
        std::fs::read_to_string(d.join(READABLE_INDEX)).unwrap(),
        r#"{"items": []}"#
    );
    // A failure leaves the one before.
    put_readable_index(&d, Err(io::Error::other("unreadable")));
    assert!(d.join(READABLE_INDEX).exists());
    let _ = std::fs::remove_dir_all(&d);
}

/// A whole round to a folder, with no rclone program: asked for now, each job copied
/// into its own folder, a second round moving what was deleted into `removed`, and a
/// folder that isn't there said as the job's error with nothing made.
#[test]
fn a_round_to_a_folder_runs_without_rclone() {
    let d = idn_common::testing::TempDir::new("idn-cloud-backup-own");
    let (src, dest) = (d.join("media"), d.join("dest"));
    std::fs::create_dir_all(src.join("songs")).unwrap();
    std::fs::create_dir_all(src.join(".library/trash")).unwrap();
    std::fs::create_dir_all(&dest).unwrap();
    std::fs::write(src.join("a.txt"), "one").unwrap();
    std::fs::write(src.join("songs/b.txt"), "two").unwrap();
    std::fs::write(src.join(".library/trash/old.txt"), "old").unwrap();
    let plan = |to: &Path| Plan {
        remote: Remote::Folder {
            path: to.to_string_lossy().into_owned(),
            mount: None,
            create: false,
        },
        folder: "IDN".into(),
        machine: "Stage PC (3fa9c1)".into(),
        jobs: vec![Job {
            name: "media".into(),
            source: src.clone(),
            exclude: vec!["/.library/trash/**".into()],
        }],
        ..Default::default()
    };
    // A round asked for now, waited for: the job's status after it.
    let round = |b: &Backup, ok_after: u64| {
        b.run_now();
        let end = Instant::now() + Duration::from_secs(20);
        loop {
            let j = b.status()["jobs"][0].clone();
            let done = j["running"] == false
                && (j["last_ok"].as_u64().unwrap_or(0) > ok_after
                    || j["last_error"].as_str().is_some_and(|e| !e.is_empty()));
            if done || Instant::now() > end {
                return j;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let b = Backup::start(d.join("work"), plan(&dest));
    let j = round(&b, 0);
    assert_eq!(j["last_error"], "", "{j}");
    // (Not its counts: where the hours allow, the night's own round follows a "now" at
    // once, sends nothing, and leaves them at 0.)
    assert_eq!(b.status()["program"], "");
    let cur = dest.join("IDN/media/Stage PC (3fa9c1)/current");
    assert_eq!(std::fs::read_to_string(cur.join("a.txt")).unwrap(), "one");
    assert_eq!(
        std::fs::read_to_string(cur.join("songs/b.txt")).unwrap(),
        "two"
    );
    assert!(!cur.join(".library").exists());
    // Read back whole, with no rclone either.
    let stop = AtomicBool::new(false);
    let rep = crate::verify::verify(
        &d.join("verify"),
        &plan(&dest).remote,
        "IDN",
        "",
        &Default::default(),
        &stop,
        &mut |_, _, _| {},
    );
    assert!(rep.ok(), "{}", rep.to_json());
    // The next round: what was deleted here is kept in the run's `removed`.
    std::fs::remove_file(src.join("songs/b.txt")).unwrap();
    let first = j["last_ok"].as_u64().unwrap();
    std::thread::sleep(Duration::from_millis(1100));
    let j = round(&b, first);
    assert_eq!(j["last_error"], "", "{j}");
    assert!(!cur.join("songs").exists());
    let removed = dest.join("IDN/media/Stage PC (3fa9c1)/removed");
    let day = std::fs::read_dir(&removed)
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    let time = std::fs::read_dir(day.path())
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(time.path().join("songs/b.txt")).unwrap(),
        "two"
    );
    drop(b);
    // A folder that isn't there: the job's error, and nothing made there.
    let gone = d.join("gone");
    let b = Backup::start(d.join("work2"), plan(&gone));
    let j = round(&b, 0);
    assert!(j["last_error"].as_str().unwrap().contains("gone"), "{j}");
    assert!(!gone.exists());
    drop(b);
}

/// A copy to a real S3 store stopped mid-file (when `IDN_TEST_S3` names one): what was
/// sent before is still remembered, and the next round sends only the file cut off.
#[test]
fn a_copy_to_a_real_store_stopped_mid_file_sends_only_that_file_again() {
    let Some(v) = idn_common::testing::need_value("s3", "IDN_TEST_S3") else {
        return;
    };
    let p: Vec<String> = v.split(',').map(|s| s.trim().to_owned()).collect();
    let d = idn_common::testing::TempDir::new("idn-cloud-backup-s3-stop");
    let src = d.join("media");
    std::fs::create_dir_all(src.join("lab")).unwrap();
    for name in [
        "a+b#c.txt",
        "kill9.bin",
        "limit.bin",
        "plain.txt",
        "with space.txt",
    ] {
        std::fs::write(src.join("lab").join(name), vec![7u8; 300_000]).unwrap();
    }
    let top = format!("idn-stop-test-{}", idn_common::epoch::millis());
    let plan = |limit: &str| Plan {
        remote: Remote::S3 {
            provider: String::new(),
            endpoint: p[0].clone(),
            region: p[1].clone(),
            access_key: p[3].clone(),
            secret_key: p[4].clone(),
            bucket: p[2].clone(),
            path: top.clone(),
        },
        folder: "IDN".into(),
        machine: "Stage PC (3fa9c1)".into(),
        jobs: vec![Job {
            name: "media".into(),
            source: src.clone(),
            exclude: Vec::new(),
        }],
        limit: limit.into(),
        ..Default::default()
    };
    let job = |b: &Backup| b.status()["jobs"][0].clone();
    let finished = |b: &Backup, ok_after: u64| {
        let end = Instant::now() + Duration::from_secs(60);
        loop {
            let j = job(b);
            let done = j["running"] == false
                && (j["last_ok"].as_u64().unwrap_or(0) > ok_after
                    || j["last_error"].as_str().is_some_and(|e| !e.is_empty()));
            if done || Instant::now() > end {
                return j;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let remembered = || {
        let dir = d.join("work/sent");
        let f = std::fs::read_dir(&dir).unwrap().next().unwrap().unwrap();
        let v: Value = serde_json::from_slice(&std::fs::read(f.path()).unwrap()).unwrap();
        v["files"].as_object().unwrap().len()
    };
    let b = Backup::start(d.join("work"), plan(""));
    b.run_now();
    let j = finished(&b, 0);
    assert_eq!(j["last_error"], "", "{j}");
    let first_ok = j["last_ok"].as_u64().unwrap();
    assert_eq!(remembered(), 5);
    drop(b);
    // When the store got each file.
    let place = idn_rclone::place::open(&plan("").remote).unwrap().unwrap();
    let put_at = || {
        let mut at = std::collections::BTreeMap::new();
        place
            .files("IDN", &mut |e| {
                at.insert(e.path, e.modified);
                Ok(())
            })
            .unwrap();
        at
    };
    let first = put_at();
    assert_eq!(first.len(), 5);
    std::thread::sleep(Duration::from_millis(1100));
    // A new large file, sent slowly: stopped while it is on its way.
    std::fs::write(src.join("lab/stopx1.bin"), vec![9u8; 4_000_000]).unwrap();
    let b = Backup::start(d.join("work"), plan("500k"));
    b.run_now();
    let end = Instant::now() + Duration::from_secs(30);
    while job(&b)["bytes"].as_u64().unwrap_or(0) == 0 && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(job(&b)["bytes"].as_u64().unwrap() > 0);
    drop(b);
    assert_eq!(remembered(), 5);
    // The next round: only the file cut off goes.
    let b = Backup::start(d.join("work"), plan(""));
    b.run_now();
    let j = finished(&b, first_ok);
    assert_eq!(j["last_error"], "", "{j}");
    assert_eq!(remembered(), 6);
    drop(b);
    let after = put_at();
    assert_eq!(after.len(), 6);
    for (path, at) in &first {
        assert_eq!(after.get(path), Some(at), "{path} was sent again");
    }
    place.remove_all("IDN").unwrap();
}

/// A copy to a folder of `d` of what is in `d`'s `media`, all day.
fn all_day(d: &idn_common::testing::TempDir) -> Plan {
    let (src, dest) = (d.join("media"), d.join("dest"));
    std::fs::create_dir_all(&src).unwrap();
    std::fs::create_dir_all(&dest).unwrap();
    std::fs::write(src.join("a.txt"), "one").unwrap();
    Plan {
        remote: Remote::Folder {
            path: dest.to_string_lossy().into_owned(),
            mount: None,
            create: false,
        },
        machine: "box".into(),
        jobs: vec![Job {
            name: "media".into(),
            source: src,
            exclude: Vec::new(),
        }],
        from_hour: 0,
        to_hour: 0,
        ..Default::default()
    }
}

/// A program started again in its hours doesn't copy again what this night has, and says
/// when that was from its start.
#[test]
fn a_night_copied_is_not_copied_again_after_a_restart() {
    let d = idn_common::testing::TempDir::new("idn-cloud-backup-restart");
    let plan = all_day(&d);
    let last_ok = |b: &Backup| b.status()["jobs"][0]["last_ok"].as_u64().unwrap();
    let night = || night(0, 0, &idn_open_protocol::localtime::now());
    let tonight = night();
    let b = Backup::start(d.join("work"), plan.clone());
    idn_common::testing::wait_for("the night's copy", Duration::from_secs(20), || {
        last_ok(&b) > 0
    });
    let ok = last_ok(&b);
    drop(b);
    let count = Arc::new(Mutex::new(0));
    let runs = count.clone();
    let start = |plan: Plan| {
        let runs = runs.clone();
        Backup::start_after(
            None,
            d.join("work"),
            plan,
            Arc::new(move |_: &Job| {
                *runs.lock_ok() += 1;
                Vec::new()
            }),
            Speed::new(""),
            Arc::default(),
        )
    };
    let b = start(plan.clone());
    assert_eq!(last_ok(&b), ok);
    // (It looks at the night before it runs the "now", and after: only the "now" ran.)
    b.run_now();
    let ran = || *count.lock_ok();
    idn_common::testing::wait_for("the copy asked for", Duration::from_secs(20), || ran() > 0);
    idn_common::testing::wait_until(Duration::from_millis(300), || ran() > 1);
    drop(b);
    if night() == tonight {
        assert_eq!(ran(), 1);
    }
    // Another folder under the same name: this night doesn't have it.
    let mut other = plan;
    other.jobs[0].source = d.join("media2");
    std::fs::create_dir_all(d.join("media2")).unwrap();
    std::fs::write(d.join("media2/a.txt"), "two").unwrap();
    let before = ran();
    let b = start(other);
    idn_common::testing::wait_for("the other folder", Duration::from_secs(20), || {
        ran() > before
    });
    drop(b);
}

/// A copy held by a restore doesn't run, and does once it is let go, with nothing said to
/// have failed.
#[test]
fn a_copy_waits_for_a_restore() {
    let d = idn_common::testing::TempDir::new("idn-cloud-backup-held");
    let plan = all_day(&d);
    let gate: Arc<Gate> = Arc::default();
    let hold = gate.hold();
    let b = Backup::start_after(
        None,
        d.join("work"),
        plan,
        Arc::new(|_: &Job| Vec::new()),
        Speed::new(""),
        gate.clone(),
    );
    b.run_now();
    let job = || b.status()["jobs"][0].clone();
    assert!(!idn_common::testing::wait_until(
        Duration::from_millis(300),
        || job()["last_ok"] != 0
    ));
    drop(hold);
    idn_common::testing::wait_for("the copy", Duration::from_secs(20), || {
        job()["last_ok"] != 0
    });
    let j = job();
    assert!(j["last_error"] == "" && j["failed_at"] == 0, "{j}");
}

/// One copy at a time works in a folder, whoever runs the other.
#[test]
fn the_working_folder_is_one_copys_at_a_time() {
    let d = idn_common::testing::TempDir::new("idn-cloud-backup-lock");
    let stop = AtomicBool::new(false);
    let mine = lock_work(d.path(), &stop);
    assert!(matches!(mine, Some(Some(_))));
    stop.store(true, Ordering::Relaxed);
    assert!(lock_work(d.path(), &stop).is_none());
    drop(mine);
    assert!(lock_work(d.path(), &stop).is_some());
}
