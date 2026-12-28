use super::*;
use idn_open_protocol::localtime::LocalTime;
use idn_rclone::place::RclonePlace;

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

/// A copy told to stop just before it rests doesn't rest, whatever wake-ups it saw; one
/// that rests already is woken.
#[test]
fn a_copy_told_to_stop_doesnt_rest() {
    let state: Shared = Arc::default();
    let stop = Arc::new(AtomicBool::new(true));
    let began = Instant::now();
    rest(&state, REST, 0, 0, &stop);
    assert!(began.elapsed() < REST / 2);
    let d = idn_common::testing::TempDir::new("idn-cloud-backup-stop-rest");
    for n in 0..20 {
        let b = Backup::start(d.join("work"), all_day(&d), storage(&d)).unwrap();
        std::thread::sleep(Duration::from_millis(n * 5));
        let began = Instant::now();
        drop(b);
        assert!(began.elapsed() < REST / 2, "{n}");
    }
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

/// The folder `path` as a location.
fn folder(path: &str) -> Location {
    let remote = Remote::Folder {
        path: path.into(),
        mount: None,
        create: false,
    };
    unlisted(remote, "")
}

/// The storage of a test in `d`.
fn storage(d: &idn_common::testing::TempDir) -> Arc<Storage> {
    Storage::at(&d.join("state"))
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
    // A Windows device's name, which no share there can make a folder of.
    let f = job_folders(&[job("CON"), job("_con"), job("nul.x"), job("console")]);
    assert_eq!(f, ["_CON", "_con (2)", "_nul.x", "console"]);
    assert!(f.iter().all(|f| folder_name_ok(f)));
}

#[test]
fn each_job_of_each_machine_in_its_own_folder() {
    let plan = Plan {
        location: folder("/mnt/nas"),
        folder: "IDN/".into(),
        machine: "Stage PC (3fa9c1)".into(),
        jobs: vec![job("library")],
        ..Default::default()
    };
    assert_eq!(plan.job_path("library"), "IDN/library/Stage PC (3fa9c1)");
    // At the remote's top.
    let top = Plan {
        folder: String::new(),
        ..plan
    };
    assert_eq!(top.job_path("site"), "site/Stage PC (3fa9c1)");
}

/// When each folder was copied, in a file that can't be read (a folder in its place), is not
/// written over with one folder's.
#[test]
fn done_that_cant_be_read_is_not_saved_over() {
    let d = idn_common::testing::TempDir::new("idn-cloud-backup-unread");
    let file = Kept::file(&d);
    std::fs::create_dir(&file).unwrap();
    let plan = Plan {
        location: folder("/mnt/nas"),
        jobs: vec![job("library")],
        ..Default::default()
    };
    let done = JobState {
        last_ok: 5,
        folder: "IDN/library/box".into(),
        ..Default::default()
    };
    Kept::keep(&d, &plan, &plan.jobs[0], &done);
    assert!(file.is_dir() && Kept::load(&d).is_err());
    std::fs::remove_dir(&file).unwrap();
    Kept::keep(&d, &plan, &plan.jobs[0], &done);
    assert_eq!(Kept::load(&d).unwrap().0.len(), 1);
}

#[test]
fn a_plan_names_its_machine() {
    let plan = Plan {
        location: folder("/mnt/nas"),
        folder: "IDN".into(),
        machine: "Stage PC (3fa9c1)".into(),
        ..Default::default()
    };
    // Whole, for a machine that doesn't have the location; else by its id alone.
    let d = idn_common::testing::TempDir::new("idn-cloud-backup-plan");
    let storage = storage(&d);
    let read = |v: &Value| Plan::from_json(v, &storage);
    assert_eq!(read(&plan.to_json_whole()).unwrap(), plan);
    let mut v = plan.to_json();
    assert!(v["at"].is_null());
    assert!(read(&v).is_err_and(|e| e.code == Code::NotFound && e.text.starts_with("location:")));
    storage.locations().add(plan.location.clone()).unwrap();
    assert_eq!(read(&v).unwrap(), plan);
    v["machine"] = json!("");
    assert!(read(&v).is_err());
    v["machine"] = json!("../other");
    assert!(read(&v).is_err());
}

#[test]
fn a_plan_says_when_a_run_is_held_back() {
    let plan = Plan {
        machine: "box".into(),
        location: folder("/mnt/nas"),
        hold_back_percent: 80,
        ..Default::default()
    };
    let d = idn_common::testing::TempDir::new("idn-cloud-backup-hold");
    let storage = storage(&d);
    let mut v = plan.to_json_whole();
    assert_eq!(Plan::from_json(&v, &storage).unwrap().hold_back_percent, 80);
    // (Half when it isn't said; more than all is refused.)
    v.as_object_mut().unwrap().remove("hold_back_percent");
    assert_eq!(Plan::from_json(&v, &storage).unwrap().hold_back_percent, 50);
    v["hold_back_percent"] = json!(101);
    assert!(Plan::from_json(&v, &storage).is_err());
    v["hold_back_percent"] = json!(0);
    assert_eq!(Plan::from_json(&v, &storage).unwrap().hold_back_percent, 0);
}

#[test]
fn files_passed_over_are_named_in_the_warning() {
    let mut p = own::Progress::default();
    assert_eq!(passed_over(&p), "");
    p.skipped = (0..7).map(|n| format!("{n}\n.wav")).collect();
    let w = passed_over(&p);
    assert!(
        w.contains("0\u{fffd}.wav, 1") && w.contains(" and 2 more"),
        "{w}"
    );
    assert!(!w.contains('\n') && !w.contains("5\u{fffd}"), "{w}");
    p.clashes = vec![("a.txt".into(), "A.txt".into())];
    p.old_folders = vec!["Songs/".into()];
    let w = passed_over(&p);
    assert!(w.contains("2 more; rename") && w.contains("a.txt (from A.txt)"));
    assert!(w.ends_with("didn't rename them: Songs/"), "{w}");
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
        location: folder(&dest.to_string_lossy()),
        machine: "box".into(),
        jobs: vec![Job {
            name: "media".into(),
            source: src.clone(),
            exclude: Vec::new(),
        }],
        ..Default::default()
    };
    let b = Backup::start(d.join("work"), plan, storage(&d)).unwrap();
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
        location: folder("/mnt/nas"),
        folder: "IDN".into(),
        machine: "Stage PC (3fa9c1)".into(),
        jobs: vec![job("library")],
        ..Default::default()
    };
    let k = start_key(&plan);
    // Only the location's limit, or its name: the running copy goes on.
    for (limit, name) in [("1M", "a"), ("", "b"), ("8M:off", "a")] {
        let mut p = plan.clone();
        p.location.limit = limit.into();
        p.location.name = name.into();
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
        location: Location {
            remote: folder("/mnt/other").remote,
            ..plan.location.clone()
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
    failed(&mut js, "a file: unreadable", false, true, None, "now-1");
    assert!(js.failed_at > 0);
    assert_eq!(js.last_error, "a file: unreadable");
    // Tried again once (a "now"), then done for the round, and nothing waits.
    assert!(js.retry.is_some() && js.retry_at > 0);
    failed(&mut js, "a file: unreadable", false, true, None, "now-1");
    assert!(js.is_done("now-1") && js.done_night.is_empty());
    assert!(js.failed_at > 0);
    assert!(js.retry.is_none() && js.retry_at == 0);
}

/// A "now" whose location fails is tried again for as long as it does; a fault of its own
/// after that still has its one more try.
#[test]
fn a_now_is_tried_again_while_its_location_fails() {
    let mut js = JobState::default();
    for n in 1..=8 {
        let before = idn_common::epoch::secs();
        failed(&mut js, "the location: gone", true, true, None, "now-1");
        assert!(js.location_failed && !js.is_done("now-1"), "{n}");
        assert!(js.retry_at >= before + retry_wait(n).as_secs(), "{n}");
        assert_eq!(soonest(std::slice::from_ref(&js)), Some(js.retry_at));
    }
    failed(&mut js, "a file: unreadable", false, true, None, "now-1");
    assert!(!js.location_failed && !js.is_done("now-1"));
    assert_eq!(soonest(std::slice::from_ref(&js)), None);
    failed(&mut js, "a file: unreadable", false, true, None, "now-1");
    assert!(js.is_done("now-1"));
    // The night's round ends with its hours, whatever fails.
    let mut js = JobState::default();
    let night = Some("2026-12-05");
    failed(&mut js, "gone", true, false, night, "2026-12-05");
    assert!(js.retry_at > 0);
    failed(&mut js, "gone", true, false, None, "2026-12-05");
    assert!(js.is_done("2026-12-05") && js.retry_at == 0);
}

#[test]
fn a_try_that_has_passed_is_not_the_next() {
    let now = idn_common::epoch::secs();
    let waits = |retry_at| JobState {
        location_failed: true,
        retry_at,
        ..Default::default()
    };
    assert_eq!(soonest(&[]), None);
    assert_eq!(soonest(&[waits(0), waits(now - 5)]), None);
    let (soon, later) = (now + 500, now + 900);
    assert_eq!(
        soonest(&[waits(later), waits(now - 5), waits(soon)]),
        Some(soon)
    );
}

#[test]
fn a_now_gives_way_to_the_hours_that_begin_after_it() {
    let (first, second) = (Some("2026-12-05"), Some("2026-12-06"));
    // Asked outside the hours: until they begin.
    assert!(!hours_began(None, None));
    assert!(hours_began(first, None));
    // Asked inside them: past their end, until the next.
    assert!(!hours_began(first, first));
    assert!(!hours_began(None, first));
    assert!(hours_began(second, first));
}

/// The health's next try is this copy's to change only while it is the one it told.
#[test]
fn the_next_try_said_is_the_copys_own() {
    let d = idn_common::testing::TempDir::new("idn-cloud-backup-say-retry");
    let storage = storage(&d);
    let l = all_day(&d).location;
    storage.locations().add(l.clone()).unwrap();
    let next = || storage.health(&l.id).next_retry;
    let gone = told(idn_rclone::place::Trouble::NotReached, "gone");
    storage.report_failed(&l.id, &gone);
    let mut said = None;
    say_retry(&storage, &l.id, &mut said, Some(50));
    assert_eq!((next(), said), (Some(50), Some(50)));
    say_retry(&storage, &l.id, &mut said, None);
    assert_eq!((next(), said), (None, None));
    // Another feature's since: left.
    say_retry(&storage, &l.id, &mut said, Some(60));
    storage.retry_at(&l.id, Some(70));
    say_retry(&storage, &l.id, &mut said, None);
    assert_eq!(next(), Some(70));
    // It works: nothing waits for it.
    storage.report_ok(&l.id);
    say_retry(&storage, &l.id, &mut said, Some(80));
    assert_eq!(next(), None);
}

/// A copy asked for outside the hours, its location away: tried again more than once, its
/// health saying when, until the location is back; one that is stopped leaves no next try.
#[test]
fn a_now_outside_the_hours_goes_on_until_its_location_is_back() {
    let d = idn_common::testing::TempDir::new("idn-cloud-backup-now-away");
    let mut plan = all_day(&d);
    let hour = idn_open_protocol::localtime::now().hour;
    plan.from_hour = (hour + 2) % 24;
    plan.to_hour = (hour + 3) % 24;
    let dest = d.join("dest");
    std::fs::remove_dir(&dest).unwrap();
    let storage = storage(&d);
    storage.locations().add(plan.location.clone()).unwrap();
    let id = plan.location.id.clone();
    let wait = Duration::from_secs(20);
    let start = || Backup::start(d.join("work"), plan.clone(), storage.clone()).unwrap();
    let retry_at = |b: &Backup| b.status()["jobs"][0]["retry_at"].as_u64().unwrap();
    let next = || storage.health(&id).next_retry;

    let b = start();
    b.run_now();
    // (Each wait is longer than the one before: a later time is another try that failed.)
    let mut last = idn_common::epoch::secs();
    for n in 0..3 {
        idn_common::testing::wait_for("a failed try", wait, || {
            retry_at(&b) > last && next() == Some(retry_at(&b))
        });
        assert!(storage.health(&id).state.is_bad(), "{n}");
        // (The try that found it away has ended.)
        assert_eq!(b.status()["jobs"][0]["running"], false, "{n}");
        last = retry_at(&b);
        if n < 2 {
            b.wake();
        }
    }
    drop(b);
    assert_eq!(next(), None);
    assert!(storage.health(&id).state.is_bad());

    let b = start();
    b.run_now();
    idn_common::testing::wait_for("a failed try", wait, || next().is_some());
    std::fs::create_dir_all(&dest).unwrap();
    b.wake();
    idn_common::testing::wait_for("the copy", wait, || b.status()["jobs"][0]["last_ok"] != 0);
    let h = storage.health(&id);
    assert_eq!((h.state.as_str(), h.next_retry), ("ok", None));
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
    let f = InFlight {
        name: "Easter/service.mp4".into(),
        size: 314_572_800,
        speed: 20_480.0,
    };
    let mut plan = Plan {
        from_hour: 1,
        to_hour: 2,
        ..Default::default()
    };
    assert_eq!(
        cut_warning(&f, &plan, "20k"),
        "a file of 300 MB (Easter/service.mp4) can't be sent within the hours at \
             20 KB/s (the cap 20k): widen the hours or raise the cap"
    );
    // One that fits the hours (all day), cut off because it began late.
    plan.to_hour = 1;
    assert!(cut_warning(&f, &plan, "20k").contains("sent again whole next time"));
    assert_eq!(hours_secs(22, 4), 6 * 3600);
    assert_eq!(hours_secs(3, 3), 86_400);
    assert_eq!(size_text(1536.0 * 1024.0 * 1024.0), "1.5 GB");
    assert_eq!(size_text(12.0), "12 B");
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
        location: folder(&to.to_string_lossy()),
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
    let b = Backup::start(d.join("work"), plan(&dest), storage(&d)).unwrap();
    let j = round(&b, 0);
    assert_eq!(j["last_error"], "", "{j}");
    // (Not its counts: where the hours allow, the night's own round follows a "now" at
    // once, sends nothing, and leaves them at 0.)
    assert_eq!(j["location_failed"], false);
    let cur = dest.join("IDN/media/Stage PC (3fa9c1)/current");
    assert_eq!(std::fs::read_to_string(cur.join("a.txt")).unwrap(), "one");
    assert_eq!(
        std::fs::read_to_string(cur.join("songs/b.txt")).unwrap(),
        "two"
    );
    assert!(!cur.join(".library").exists());
    // Read back whole, with no rclone either.
    let stop = Arc::default();
    let rep = crate::verify::verify(
        &storage(&d),
        &plan(&dest).location,
        "IDN",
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
    let b = Backup::start(d.join("work2"), plan(&gone), storage(&d)).unwrap();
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
        location: unlisted(
            Remote::S3 {
                provider: String::new(),
                endpoint: p[0].clone(),
                region: p[1].clone(),
                access_key: p[3].clone(),
                secret_key: p[4].clone(),
                bucket: p[2].clone(),
                path: top.clone(),
                path_style: None,
                ca: None,
            },
            limit,
        ),
        folder: "IDN".into(),
        machine: "Stage PC (3fa9c1)".into(),
        jobs: vec![Job {
            name: "media".into(),
            source: src.clone(),
            exclude: Vec::new(),
        }],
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
    let b = Backup::start(d.join("work"), plan(""), storage(&d)).unwrap();
    b.run_now();
    let j = finished(&b, 0);
    assert_eq!(j["last_error"], "", "{j}");
    let first_ok = j["last_ok"].as_u64().unwrap();
    assert_eq!(remembered(), 5);
    drop(b);
    // When the store got each file.
    let place = idn_rclone::place::open(&plan("").location.remote)
        .unwrap()
        .unwrap();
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
    let b = Backup::start(d.join("work"), plan("500k"), storage(&d)).unwrap();
    b.run_now();
    let end = Instant::now() + Duration::from_secs(30);
    while job(&b)["bytes"].as_u64().unwrap_or(0) == 0 && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(job(&b)["bytes"].as_u64().unwrap() > 0);
    drop(b);
    assert_eq!(remembered(), 5);
    // The next round: only the file cut off goes.
    let b = Backup::start(d.join("work"), plan(""), storage(&d)).unwrap();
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
        location: folder(&dest.to_string_lossy()),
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
    let b = Backup::start(d.join("work"), plan.clone(), storage(&d)).unwrap();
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
                Ok(LeftOut::default())
            }),
            storage(&d),
            Arc::default(),
        )
        .unwrap()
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
        Arc::new(|_: &Job| Ok(LeftOut::default())),
        storage(&d),
        gate.clone(),
    )
    .unwrap();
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

/// A copy under way that a restore holds is said to be held, not to run, until it goes on
/// after the restore.
#[test]
fn a_copy_under_way_is_said_to_be_held_by_a_restore() {
    let d = idn_common::testing::TempDir::new("idn-cloud-backup-held-running");
    let plan = all_day(&d);
    // (Hours at this speed.)
    std::fs::write(d.join("media/big.bin"), vec![7u8; 2 << 20]).unwrap();
    let gate: Arc<Gate> = Arc::default();
    let storage = storage(&d);
    let mut plan = plan;
    plan.location.limit = "1k".into();
    storage.locations().add(plan.location.clone()).unwrap();
    let id = plan.location.id.clone();
    let b = Backup::start_after(
        None,
        d.join("work"),
        plan,
        Arc::new(|_: &Job| Ok(LeftOut::default())),
        storage.clone(),
        gate.clone(),
    )
    .unwrap();
    let said = || {
        let j = b.status()["jobs"][0].clone();
        (j["running"] == true, j["held"] == true)
    };
    let wait = Duration::from_secs(20);
    idn_common::testing::wait_for("the copy", wait, || said() == (true, false));
    let hold = gate.hold();
    // At once, while it still ends, and once it has.
    assert_eq!(said(), (false, true));
    assert!(hold.idle(wait));
    assert_eq!(said(), (false, true));
    let no_limit = json!({"limit": ""});
    storage.locations().change(&id, &no_limit).unwrap();
    drop(hold);
    idn_common::testing::wait_for("the copy's end", wait, || {
        b.status()["jobs"][0]["last_ok"] != 0
    });
    assert_eq!(said(), (false, false));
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

/// A job copied through rclone, file by file; one told to stop says so.
#[test]
fn a_job_is_copied_through_rclone_one_file_a_call() {
    let d = idn_common::testing::TempDir::new("idn-cloud-backup-rclone");
    let plan = all_day(&d);
    let r = idn_rclone::testing::Stand::default();
    let stop = AtomicBool::new(false);
    let place = RclonePlace::new(&r, &plan.location.remote, &d.join("tmp"), &stop);
    let limit = own::Limiter::default();
    let state: Shared = Arc::default();
    state.0.lock_ok().jobs.push(JobState::default());
    let run = |stamp: &str| {
        copy(
            &place,
            None,
            &limit,
            &String::new,
            &d.join("work"),
            &plan,
            &plan.jobs[0],
            Vec::new(),
            "media",
            stamp,
            &state,
            0,
            &stop,
            true,
            &Gate::default(),
        )
    };
    assert!(run("2030-01-02/030405").is_ok_and(|warning| warning.is_empty()));
    let to = d.join("dest/media/box");
    let text = |path: &str| std::fs::read_to_string(to.join(path)).unwrap();
    assert_eq!(text("current/a.txt"), "one");
    {
        let st = state.0.lock_ok();
        assert_eq!((st.jobs[0].files, st.jobs[0].bytes), (1, 3));
    }
    std::fs::write(d.join("media/a.txt"), "newer").unwrap();
    assert!(run("2030-01-03/030405").is_ok());
    assert_eq!(text("current/a.txt"), "newer");
    assert_eq!(text("removed/2030-01-03/030405/a.txt"), "one");
    assert!(!r.methods().iter().any(|m| m.starts_with("sync/")));
    stop.store(true, Ordering::Relaxed);
    assert!(matches!(run("2030-01-04/030405"), Err(Fail::Stopped)));
}

/// Copies whose clock is years past the last good one: what was set aside stays, at the first
/// of them and at the next, and so does what they set aside themselves.
#[test]
fn a_clock_far_off_deletes_nothing_old() {
    let d = idn_common::testing::TempDir::new("idn-cloud-backup-clock");
    let mut plan = all_day(&d);
    plan.keep_days = 1;
    let base = plan.job_path("media");
    let copy = d.join("dest").join(&base);
    idn_common::testing::put_file(&copy, "removed/2020-01-05/010203/old.txt", "old", None);
    idn_common::testing::put_file(&copy, "current/a.txt", "before", Some(1_000));
    // The last good copy, by a clock of years ago.
    let then = json!({"seen": 1_578_186_000u64, "counted": 0, "days": {"2020-01-05": 0}});
    let id = copy_id(&plan.location.remote, &base);
    let kept = json!({(id): {"last_ok": 1_578_186_000u64,
        "night": "2020-01-05", "source": "", "cut_off": false, "removed": then}});
    std::fs::create_dir_all(d.join("work")).unwrap();
    std::fs::write(Kept::file(&d.join("work")), kept.to_string()).unwrap();
    let runs = Arc::new(Mutex::new(0));
    let counted = runs.clone();
    let b = begun(
        &d,
        plan,
        Arc::new(move |_: &Job| {
            *counted.lock_ok() += 1;
            Ok(LeftOut::default())
        }),
    );
    let most = Duration::from_secs(20);
    idn_common::testing::wait_for("the first copy", most, || *runs.lock_ok() == 1);
    b.run_now();
    idn_common::testing::wait_for("the second copy", most, || {
        *runs.lock_ok() == 2 && b.status()["jobs"][0]["running"] == false
    });
    // (What is old goes just after the run.)
    let old = copy.join("removed/2020-01-05/010203/old.txt");
    let gone = || !old.exists();
    assert!(!idn_common::testing::wait_until(
        Duration::from_millis(500),
        gone
    ));
    drop(b);
    let days = std::fs::read_dir(copy.join("removed")).unwrap().count();
    assert_eq!(days, 2, "what the first run replaced is there too");
}

/// A location in the folder it copies: the job fails and says so, and nothing is made there.
#[test]
fn a_location_in_its_own_source_is_not_copied_to() {
    let d = idn_common::testing::TempDir::new("idn-cloud-backup-nested");
    let mut plan = all_day(&d);
    let inside = d.join("media/backup");
    plan.location.remote = Remote::Folder {
        path: inside.to_string_lossy().into_owned(),
        mount: None,
        create: true,
    };
    let b = Backup::start(d.join("work"), plan, storage(&d)).unwrap();
    let job = || b.status()["jobs"][0].clone();
    idn_common::testing::wait_for("its failure", Duration::from_secs(20), || {
        job()["last_error"] != ""
    });
    let why = job()["last_error"].as_str().unwrap().to_owned();
    assert!(why.contains("outside that folder"), "{why}");
    drop(b);
    assert!(!inside.exists());
}

/// `plan` copied with `before` done before each run.
fn begun(d: &idn_common::testing::TempDir, plan: Plan, before: BeforeRun) -> Backup {
    let gate = Arc::default();
    Backup::start_after(None, d.join("work"), plan, before, storage(d), gate).unwrap()
}

/// A panic in what is done before a run ends the copy, which says so and is known to have
/// ended.
#[test]
fn a_copy_that_breaks_off_is_dead_and_says_so() {
    let d = idn_common::testing::TempDir::new("idn-cloud-backup-broke");
    let b = begun(
        &d,
        all_day(&d),
        Arc::new(|_: &Job| -> io::Result<LeftOut> { panic!("a fault") }),
    );
    idn_common::testing::wait_for("its end", Duration::from_secs(20), || b.is_dead());
    let j = b.status()["jobs"][0].clone();
    assert_eq!(j["running"], false, "{j}");
    assert!(j["last_error"].as_str().unwrap().contains("fault"), "{j}");
}

/// What a run leaves out that is to be done about is the job's warning, though it ended well.
#[test]
fn what_a_run_leaves_out_is_said() {
    let d = idn_common::testing::TempDir::new("idn-cloud-backup-left-out");
    let left = LeftOut {
        rules: vec!["/b.txt".into()],
        warning: "a file is owed".into(),
        ..Default::default()
    };
    let b = begun(&d, all_day(&d), Arc::new(move |_: &Job| Ok(left.clone())));
    let job = || b.status()["jobs"][0].clone();
    idn_common::testing::wait_for("the copy", Duration::from_secs(20), || {
        job()["last_ok"].as_u64() > Some(0)
    });
    assert_eq!(job()["warning"], "a file is owed");
}

/// The site's backups all replaced since the last copy: not taken for a disk that is gone.
#[test]
fn the_sites_backups_may_all_be_replaced() {
    let d = idn_common::testing::TempDir::new("idn-cloud-backup-site");
    let mut plan = all_day(&d);
    plan.jobs[0].name = SITE_JOB.into();
    let src = d.join("media");
    for n in 0..12 {
        std::fs::write(src.join(format!("old-{n}")), "x").unwrap();
    }
    let copy = d.join("dest").join(plan.job_path(SITE_JOB)).join("current");
    let b = Backup::start(d.join("work"), plan, storage(&d)).unwrap();
    let most = Duration::from_secs(20);
    idn_common::testing::wait_for("the first copy", most, || {
        b.status()["jobs"][0]["last_ok"].as_u64() > Some(0)
    });
    assert!(copy.join("old-11").exists());
    std::fs::remove_file(src.join("a.txt")).unwrap();
    for n in 0..12 {
        std::fs::remove_file(src.join(format!("old-{n}"))).unwrap();
        std::fs::write(src.join(format!("new-{n}")), "y").unwrap();
    }
    b.run_now();
    idn_common::testing::wait_for("the next copy", most, || {
        copy.join("new-11").exists() && !copy.join("old-11").exists()
    });
}

/// A copy before this one that doesn't end is said, and a stop is seen while it is waited
/// for: it is left to whoever waits next.
#[test]
fn a_copy_that_waits_for_one_that_hangs_says_so_and_stops() {
    let end = Arc::new(AtomicBool::new(false));
    let e = end.clone();
    let hangs = std::thread::spawn(move || {
        while !e.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(5));
        }
    });
    let behind: Behind = Arc::new(Mutex::new(Some(Stopping {
        thread: Some(hangs),
        behind: Behind::default(),
    })));
    let state: Shared = Arc::default();
    state.0.lock_ok().jobs.push(JobState::default());
    let stop = AtomicBool::new(false);
    let error = || state.0.lock_ok().jobs[0].last_error.clone();
    std::thread::scope(|s| {
        let waits = s.spawn(|| wait_behind(&behind, &state, &stop, Duration::ZERO));
        let said =
            idn_common::testing::wait_until(Duration::from_secs(20), || error() == OLD_HANGS);
        stop.store(true, Ordering::Relaxed);
        assert!(!waits.join().unwrap());
        assert!(said);
    });
    // The next that waits for this one waits for that one too.
    let this = Stopping {
        thread: None,
        behind,
    };
    let left = this.wait_for(Duration::from_millis(20));
    assert!(left.is_some());
    end.store(true, Ordering::Relaxed);
    assert!(left.unwrap().wait_for(Duration::from_secs(20)).is_none());
}
