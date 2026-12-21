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
fn a_new_speed_doesnt_start_the_copy_again() {
    let plan = Plan {
        remote: Remote::Folder {
            path: "/mnt/nas".into(),
            mount: None,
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
    assert_eq!(js.done_night, "now-1");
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
