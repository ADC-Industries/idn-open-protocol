use super::*;

fn console(name: &str, f: impl FnOnce(&mut ConsoleConfig)) -> Console {
    let mut cfg = ConsoleConfig {
        name: name.into(),
        channels: 4,
        inputs: 4,
        mdns: Some(false),
        iem: crate::iem::IemConfig {
            port: Some(0),
            ..Default::default()
        },
        ..Default::default()
    };
    f(&mut cfg);
    Console::start(cfg).unwrap()
}

/// The events named `name` so far (watching now and then meanwhile), within `max`.
fn wait_event(c: &Console, name: &str, level: &str, max: Duration) -> Value {
    let end = Instant::now() + max;
    loop {
        c.watch_problems();
        let (all, _) = c.failure_events().since(0);
        if let Some(e) = all
            .into_iter()
            .find(|e| e["event"] == name && e["level"] == level)
        {
            return e;
        }
        assert!(Instant::now() < end, "no {name} ({level}) event");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn has_problem(c: &Console, name: &str) -> bool {
    c.problems().iter().any(|p| p["problem"] == name)
}

/// A channel's backup input takes over when nothing arrives on its first one: a
/// `failover` event and problem; back on its first, the same `over`.
#[test]
fn a_backup_input_taking_over_is_an_event() {
    let c = console("Failover test", |_| {});
    c.command(
        "channel",
        &json!({"n": 1, "name": "Pastor", "input_b": 2, "failover": true, "shown": true}),
    )
    .unwrap();
    let live = |a: bool| {
        let mut l = vec![true; 4];
        l[0] = a;
        c.shared.desk.lock_ok().set_live(l);
    };
    live(false);
    let e = wait_event(&c, "failover", "warning", Duration::from_secs(5));
    assert_eq!(
        (
            e["channel"].as_u64(),
            e["input"].as_u64(),
            e["backup"].as_u64()
        ),
        (Some(1), Some(1), Some(2)),
        "{e}"
    );
    assert_eq!(e["type"], "event");
    assert!(
        c.state()["problems"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["problem"] == "failover"),
    );
    live(true);
    let e = wait_event(&c, "failover", "ok", Duration::from_secs(5));
    assert_eq!(e["over"], true);
    // (Only this one: a loaded test machine may be `overloaded` too.)
    assert!(!has_problem(&c, "failover"));
}

/// The X32 the setting names doesn't answer (its fake stopped): `x32_unreachable`;
/// one that answers: the same `over`.
#[test]
fn an_x32_not_answering_is_an_event() {
    let gone = crate::x32::fake::Fake::start("X32", Duration::from_secs(10));
    let addr = gone.addr.to_string();
    drop(gone);
    let c = console("X32 events test", |cfg| cfg.x32 = Some(addr.clone()));
    let e = wait_event(&c, "x32_unreachable", "warning", Duration::from_secs(8));
    assert_eq!(e["address"], json!(addr), "{e}");
    assert!(
        c.problems()
            .iter()
            .any(|p| p["problem"] == "x32_unreachable")
    );
    let fake = crate::x32::fake::Fake::start("X32", Duration::from_secs(10));
    c.desk(&json!({"x32": {"address": fake.addr.to_string()}}))
        .unwrap();
    let e = wait_event(&c, "x32_unreachable", "ok", Duration::from_secs(8));
    assert_eq!(e["over"], true);
    assert!(!has_problem(&c, "x32_unreachable"));
}

/// The clock skipping blocks (forced: the count it keeps) makes the desk overloaded.
#[test]
fn blocks_late_make_the_desk_overloaded() {
    let c = console("Overload test", |_| {});
    c.watch_problems();
    c.shared.late.fetch_add(25, Ordering::Relaxed);
    let e = wait_event(&c, "overloaded", "warning", Duration::from_secs(3));
    assert_eq!(e["part"], "dsp");
    assert!(e["late_blocks"].as_u64().unwrap() >= 25);
    assert!(c.problems().iter().any(|p| p["problem"] == "overloaded"));
    // The newest first, as `GET /api/v1/events/recent` gives them.
    assert_eq!(c.failure_events().newest(1)[0]["event"], "overloaded");
}

/// The desk's receiver is a desk; its output says its sound is the desk's buses, and
/// says it again when a bus is renamed.
#[test]
fn the_outputs_origin_follows_the_bus_names() {
    let c = console("Origin test", |_| {});
    let first = c.shared.origin.lock_ok().clone();
    assert!(!first.is_empty());
    c.command("bus", &json!({"bus": "main", "name": "Wedges"}))
        .unwrap();
    c.watch_problems();
    let now = c.shared.origin.lock_ok().clone();
    assert_ne!(first, now);
    assert!(now.iter().any(|l| l.contains("Wedges")), "{now:?}");
}

fn names(e: &[Ev]) -> Vec<&str> {
    e.iter().map(|x| x.0).collect()
}

fn src(inputs: &[usize], ago: Option<u64>) -> SourceLook {
    SourceLook {
        inputs: inputs.to_vec(),
        heard_ago: ago.map(Duration::from_millis),
    }
}

/// A routed source silent for 2 s is lost (not listed: `not_found`), back when heard;
/// one never heard is lost after 5 s; a route taken away is forgotten.
#[test]
fn routed_sources_lost_and_back() {
    let t0 = Instant::now();
    let mut w = Watcher::default();
    let tx = "STAGE (Box)".to_owned();
    let mut l = Look::default();
    l.sources.insert(tx.clone(), src(&[1, 2], Some(10)));
    assert!(w.round(&l, t0).is_empty());
    l.sources.insert(tx.clone(), src(&[1, 2], Some(2500)));
    let e = w.round(&l, t0 + Duration::from_secs(1));
    assert_eq!(names(&e), ["lost"]);
    assert_eq!(
        (e[0].3["cause"].as_str(), e[0].3["inputs"].clone()),
        (Some("unreachable"), json!([1, 2]))
    );
    assert_eq!(w.problems()[0]["problem"], "lost");
    assert!(w.round(&l, t0 + Duration::from_secs(2)).is_empty());
    l.sources.insert(tx.clone(), src(&[1, 2], Some(5)));
    assert_eq!(
        names(&w.round(&l, t0 + Duration::from_secs(3))),
        ["recovered"]
    );
    assert!(w.problems().is_empty());
    // Not on the network: not found.
    l.listed = Some(BTreeSet::new());
    l.sources.insert(tx.clone(), src(&[1, 2], Some(3000)));
    let e = w.round(&l, t0 + Duration::from_secs(4));
    assert_eq!(e[0].3["cause"], "not_found");
    // Taken away: forgotten, nothing said.
    l.sources.clear();
    assert!(w.round(&l, t0 + Duration::from_secs(5)).is_empty());
    assert!(w.problems().is_empty());
    // Never heard: lost after 5 s.
    l.listed = None;
    l.sources.insert("B (C)".into(), src(&[3], None));
    assert!(w.round(&l, t0 + Duration::from_secs(6)).is_empty());
    assert_eq!(names(&w.round(&l, t0 + Duration::from_secs(12))), ["lost"]);
}

/// A backup input taking over, and back.
#[test]
fn failover_and_back() {
    let t0 = Instant::now();
    let mut w = Watcher::default();
    let mut l = Look::default();
    l.failover.insert(
        1,
        FailoverLook {
            name: "Pastor".into(),
            input: 1,
            backup: 2,
        },
    );
    let e = w.round(&l, t0);
    assert_eq!((e[0].0, e[0].1), ("failover", "warning"));
    assert_eq!(
        (e[0].3["channel"].as_u64(), e[0].3["backup"].as_u64()),
        (Some(1), Some(2))
    );
    assert!(w.round(&l, t0).is_empty());
    assert_eq!(w.problems().len(), 1);
    l.failover.clear();
    let e = w.round(&l, t0);
    assert_eq!(
        (e[0].0, e[0].1, e[0].3["over"].as_bool()),
        ("failover", "ok", Some(true))
    );
}

/// The plugin host's restart and a strip's error; the recorder's error and its disk;
/// the X32 not answering; a card's errors; the DSP late.
#[test]
fn plugins_recorder_x32_cards_and_load() {
    let t0 = Instant::now();
    let at = |s: u64| t0 + Duration::from_secs(s);
    let mut w = Watcher::default();
    let mut l = Look {
        period_ms: 2.0,
        ..Default::default()
    };
    assert!(w.round(&l, at(0)).is_empty());
    // Plugins.
    l.plugin_restarts = 1;
    l.plugin_errors.insert(
        ("channel 3".into(), None),
        json!({"strip": "channel 3", "error": "crashed"}),
    );
    let e = w.round(&l, at(1));
    assert_eq!(names(&e), ["plugin_failed", "plugin_failed"]);
    assert_eq!(
        (&e[0].3["strip"], &e[0].3["scope"]),
        (&json!("host"), &json!("strip"))
    );
    l.plugin_errors.clear();
    assert_eq!(w.round(&l, at(2))[0].1, "ok");
    // The recorder.
    l.record = Some(RecordLook {
        folder: "Sunday".into(),
        path: "/rec/Sunday".into(),
        error: None,
        code: None,
        ended: false,
        free: Some((50_000_000_000, 100_000_000_000)),
    });
    assert!(w.round(&l, at(3)).is_empty());
    l.record.as_mut().unwrap().free = Some((3_000_000_000, 100_000_000_000));
    let e = w.round(&l, at(4));
    assert_eq!((e[0].0, e[0].1), ("disk_low", "warning"));
    l.record.as_mut().unwrap().free = Some((500_000_000, 100_000_000_000));
    l.record.as_mut().unwrap().error = Some("No space left on device".into());
    l.record.as_mut().unwrap().code = Some("disk_full");
    l.record.as_mut().unwrap().ended = true;
    let e = w.round(&l, at(5));
    assert_eq!(names(&e), ["recorder_failed", "disk_low"]);
    assert_eq!(e[0].3["code"], "disk_full");
    assert_eq!(e[1].1, "error");
    assert_eq!(w.problems().len(), 2);
    l.record = None;
    assert!(w.round(&l, at(6)).is_empty());
    assert!(w.problems().is_empty());
    // A recording refused, its folder's disk not there: a problem until it is back.
    l.record_away = Some(("/rec".into(), "its disk isn't there".into()));
    let e = w.round(&l, at(6));
    assert_eq!((e[0].0, e[0].1), ("recorder_failed", "error"));
    assert_eq!(
        (&e[0].3["path"], &e[0].3["folder"], &e[0].3["code"]),
        (&json!("/rec"), &json!(""), &json!("disk_gone"))
    );
    assert!(w.round(&l, at(6)).is_empty());
    assert_eq!(w.problems().len(), 1);
    l.record_away = None;
    assert!(w.round(&l, at(6)).is_empty());
    assert!(w.problems().is_empty());
    // The X32: not answering for 3 s, then answering.
    l.x32 = Some(X32Look {
        address: "10.0.0.9".into(),
        ..Default::default()
    });
    assert!(w.round(&l, at(7)).is_empty());
    let e = w.round(&l, at(10));
    assert_eq!(names(&e), ["x32_unreachable"]);
    assert!(w.round(&l, at(11)).is_empty());
    l.x32.as_mut().unwrap().connected = true;
    assert_eq!(w.round(&l, at(12))[0].3["over"], true);
    // A card's errors: lost at once; back after 5 s without.
    l.cards.push(CardLook {
        part: "output",
        device: "USB".into(),
        error: None,
        errors: 0,
    });
    assert!(w.round(&l, at(13)).is_empty());
    l.cards[0].errors = 3;
    assert_eq!(names(&w.round(&l, at(14))), ["card_lost"]);
    assert!(w.round(&l, at(15)).is_empty());
    assert_eq!(w.round(&l, at(20))[0].1, "ok");
    // An error for 3 s.
    l.cards[0].error = Some("device gone".into());
    assert!(w.round(&l, at(21)).is_empty());
    assert_eq!(w.round(&l, at(24))[0].0, "card_lost");
    // The DSP: blocks skipped, then 10 s calm.
    l.cards.clear();
    l.late_blocks = 4;
    l.block_ms = 2.4;
    let e = w.round(&l, at(25));
    assert_eq!(
        (e[0].0, e[0].3["dsp_load_pct"].as_f64()),
        ("overloaded", Some(120.0))
    );
    assert!(w.round(&l, at(26)).is_empty());
    assert!(w.problems().iter().any(|p| p["problem"] == "overloaded"));
    assert_eq!(w.round(&l, at(37))[0].1, "ok");
    l.slow_blocks = SLOW_PER_ROUND;
    assert_eq!(names(&w.round(&l, at(38))), ["overloaded"]);
}

/// A strip's plugin that fails is named by its place, name and key, in the event, in the
/// problem and when it is over; two on one strip are told apart.
#[test]
fn a_failed_plugin_is_named() {
    let t0 = Instant::now();
    let mut w = Watcher::default();
    let mut l = Look::default();
    assert!(w.round(&l, t0).is_empty());
    let entry = |index: u64, name: &str| {
        json!({"strip": "channel 1", "error": format!("{name}: no such file"),
               "index": index, "name": name, "key": format!("clap:/{name}#x")})
    };
    let at = |index: u64| ("channel 1".to_owned(), Some(index));
    l.plugin_errors.insert(at(0), entry(0, "EQ"));
    l.plugin_errors.insert(at(1), entry(1, "Verb"));
    let e = w.round(&l, t0);
    assert_eq!(names(&e), ["plugin_failed", "plugin_failed"]);
    assert_eq!(e[1].3, entry(1, "Verb"));
    let p = w.problems();
    assert_eq!(p.len(), 2);
    assert_eq!(
        (&p[1]["index"], &p[1]["name"], &p[1]["key"]),
        (&json!(1), &json!("Verb"), &json!("clap:/Verb#x"))
    );
    assert!(w.round(&l, t0).is_empty(), "told once");
    l.plugin_errors.remove(&at(1));
    let e = w.round(&l, t0);
    assert_eq!(e.len(), 1);
    assert_eq!(e[0].1, "ok");
    assert_eq!(
        e[0].3,
        json!({"strip": "channel 1", "over": true, "index": 1, "name": "Verb",
               "key": "clap:/Verb#x"})
    );
    assert_eq!(w.problems().len(), 1);
}

/// The transmitter chosen as the clock and not followed: missing after the grace,
/// over once followed; nothing while none is chosen.
#[test]
fn a_clock_device_not_followed_is_a_problem() {
    let t0 = Instant::now();
    let at = |s: u64| t0 + Duration::from_secs(s);
    let mut w = Watcher::default();
    let mut l = Look {
        period_ms: 2.0,
        clock_device: Some(("STAGE (Desk A)".into(), false)),
        ..Default::default()
    };
    assert!(w.round(&l, at(0)).is_empty());
    assert!(w.round(&l, at(1)).is_empty());
    let e = w.round(&l, at(CLOCK_GRACE.as_secs()));
    assert_eq!((e[0].0, e[0].1), ("clock_device_missing", "warning"));
    assert_eq!(e[0].3["device"], "STAGE (Desk A)");
    assert!(
        w.problems()
            .iter()
            .any(|p| p["problem"] == "clock_device_missing")
    );
    l.clock_device = Some(("STAGE (Desk A)".into(), true));
    let e = w.round(&l, at(10));
    assert_eq!((e[0].0, e[0].1), ("clock_device_missing", "ok"));
    assert!(w.problems().is_empty());
    l.clock_device = None;
    assert!(w.round(&l, at(11)).is_empty());
}

/// The missing transmitter replaced by another: over for the first, the new one its
/// own grace and problem; another clock chosen: over for it too.
#[test]
fn a_clock_device_replaced_or_unchosen_is_over() {
    let t0 = Instant::now();
    let at = |s: u64| t0 + Duration::from_secs(s);
    let mut w = Watcher::default();
    let mut l = Look {
        period_ms: 2.0,
        clock_device: Some(("STAGE (Desk A)".into(), false)),
        ..Default::default()
    };
    assert!(w.round(&l, at(0)).is_empty());
    assert_eq!(names(&w.round(&l, at(6))), ["clock_device_missing"]);
    // Another transmitter chosen, not followed either.
    l.clock_device = Some(("STAGE (Desk B)".into(), false));
    let e = w.round(&l, at(7));
    assert_eq!(e.len(), 1);
    assert_eq!((e[0].0, e[0].1), ("clock_device_missing", "ok"));
    assert_eq!(e[0].3["device"], "STAGE (Desk A)");
    assert!(w.problems().is_empty(), "the new one within its grace");
    assert!(w.round(&l, at(12)).is_empty());
    let e = w.round(&l, at(13));
    assert_eq!(
        (e[0].1, &e[0].3["device"]),
        ("warning", &json!("STAGE (Desk B)"))
    );
    let p = w.problems();
    assert_eq!(p.len(), 1);
    assert_eq!(p[0]["device"], "STAGE (Desk B)");
    // Another clock chosen (not a device): over for it.
    l.clock_device = None;
    let e = w.round(&l, at(14));
    assert_eq!((e[0].0, e[0].1), ("clock_device_missing", "ok"));
    assert_eq!(e[0].3["device"], "STAGE (Desk B)");
    assert!(w.problems().is_empty());
}

/// The desk falling behind real time: one `behind` event when it starts (with `now`
/// true), none while it goes on, one when it ends (`now` false) after it has stayed
/// within the threshold for `BEHIND_SETTLE`; nothing for what came before the first round;
/// never a problem.
#[test]
fn falling_behind_is_told_when_it_starts_and_when_it_stops() {
    let t0 = Instant::now();
    let at = |ms: u64| t0 + Duration::from_millis(ms);
    let mut w = Watcher::default();
    let mut l = Look::default();
    l.behind.count = 2;
    l.behind.threshold_ms = 5.0;
    assert!(w.round(&l, at(0)).is_empty(), "before the first round");
    assert!(w.round(&l, at(1000)).is_empty(), "no new one");
    // Starts.
    l.behind.count = 3;
    l.behind.now = true;
    l.behind.last_ms = 7.5;
    l.behind.worst_ms = 12.0;
    l.behind_round_worst_ms = 7.5;
    l.samples_run = 48_000;
    let e = w.round(&l, at(2000));
    assert_eq!((names(&e), e[0].1), (vec!["behind"], "warning"));
    assert_eq!(
        (
            e[0].3["now"].as_bool(),
            e[0].3["count"].as_u64(),
            e[0].3["last_ms"].as_f64(),
            e[0].3["worst_ms"].as_f64(),
            e[0].3["samples_run"].as_u64()
        ),
        (Some(true), Some(3), Some(7.5), Some(12.0), Some(48_000))
    );
    // Goes on (more times behind, then a round on time at last): nothing told.
    l.behind.count = 5;
    l.behind_round_worst_ms = 9.0;
    assert!(w.round(&l, at(3000)).is_empty());
    l.behind.now = false;
    l.behind_round_worst_ms = 0.0;
    assert!(w.round(&l, at(4000)).is_empty(), "settling");
    assert!(w.round(&l, at(4900)).is_empty(), "settling");
    // Stopped: within the threshold for the settle time.
    let e = w.round(&l, at(5000));
    assert_eq!((names(&e), e[0].1), (vec!["behind"], "ok"));
    let f = &e[0].3;
    assert_eq!(
        (f["now"].as_bool(), f["count"].as_u64(), f["times"].as_u64()),
        (Some(false), Some(5), Some(3))
    );
    assert_eq!(
        (f["lasted_ms"].as_f64(), f["episode_worst_ms"].as_f64()),
        (Some(2000.0), Some(9.0))
    );
    assert_eq!(f["total_ms"].as_f64(), Some(0.0));
    assert!(w.round(&l, at(6000)).is_empty(), "told once");
    assert!(w.problems().is_empty());
    // Behind again: a new one, told as it starts.
    l.behind.count = 6;
    l.behind.now = true;
    let e = w.round(&l, at(7000));
    assert_eq!(e[0].3["now"].as_bool(), Some(true));
}

/// The clock's thread woken late: a line for the log at most every 10 s, with how many and
/// the latest and its CPU; more than the setting in a minute is a problem, over after a
/// minute without one.
#[test]
fn a_clock_woken_late_is_logged_and_often_is_a_problem() {
    let t0 = Instant::now();
    let at = |s: u64| t0 + Duration::from_secs(s);
    let mut w = Watcher::default();
    let mut l = Look {
        held_max: 3,
        ..Default::default()
    };
    let held = |l: &mut Look, count: u64, ms: f64, cpu: Option<u32>| {
        l.held.count = count;
        (l.held.last_ms, l.held.last_cpu) = (ms, cpu);
        l.held_round_worst = HeldAt { ms, cpu };
    };
    assert!(w.round(&l, at(0)).is_empty());
    assert_eq!(w.held_line(at(0)), None);
    held(&mut l, 1, 7.4, Some(3));
    assert!(w.round(&l, at(1)).is_empty(), "one is no problem");
    let line = w.held_line(at(1)).unwrap();
    assert!(line.contains("7.4 ms late, on CPU 3"), "{line}");
    assert!(!line.contains("times"), "{line}");
    // Two more within 10 s: gathered in the next line, the latest of them named.
    held(&mut l, 2, 9.0, Some(5));
    assert!(w.round(&l, at(2)).is_empty());
    assert_eq!(w.held_line(at(2)), None);
    held(&mut l, 3, 4.0, None);
    assert!(w.round(&l, at(3)).is_empty());
    l.held_round_worst = HeldAt::default();
    assert!(w.round(&l, at(11)).is_empty());
    let line = w.held_line(at(11)).unwrap();
    assert!(line.contains("9.0 ms late, on CPU 5 (2 times"), "{line}");
    assert_eq!(w.held_line(at(30)), None, "nothing new");
    // The fourth in a minute.
    held(&mut l, 4, 6.0, Some(3));
    let e = w.round(&l, at(31));
    assert_eq!((names(&e), e[0].1), (vec!["clock_held"], "warning"));
    assert_eq!(e[0].3["times"].as_u64(), Some(4));
    assert_eq!(e[0].3["last_cpu"].as_u64(), Some(3));
    l.held_round_worst = HeldAt::default();
    assert!(w.round(&l, at(80)).is_empty(), "told once");
    let p = w.problems();
    assert_eq!((p.len(), p[0]["times"].as_u64()), (1, Some(1)));
    // A minute without one.
    let e = w.round(&l, at(91));
    assert_eq!((names(&e), e[0].1), (vec!["clock_held"], "ok"));
    assert!(w.problems().is_empty());
}

/// A return within the threshold shorter than the settle time ends nothing: no stop
/// followed by a start; the time behind that was told goes on.
#[test]
fn a_brief_return_within_the_settle_time_tells_nothing() {
    let t0 = Instant::now();
    let at = |ms: u64| t0 + Duration::from_millis(ms);
    let mut w = Watcher::default();
    let mut l = Look::default();
    assert!(w.round(&l, at(0)).is_empty());
    l.behind.count = 1;
    l.behind.now = true;
    assert_eq!(names(&w.round(&l, at(1000))), ["behind"]);
    // On time for half a settle time, then behind again.
    l.behind.now = false;
    assert!(w.round(&l, at(1500)).is_empty());
    l.behind.count = 2;
    l.behind.now = true;
    assert!(w.round(&l, at(2000)).is_empty());
    // A time behind that came and went between two rounds counts as behind too.
    l.behind.now = false;
    assert!(w.round(&l, at(2500)).is_empty());
    l.behind.count = 3;
    assert!(w.round(&l, at(3300)).is_empty());
    // Settling restarts from the round that found it on time.
    assert!(w.round(&l, at(4000)).is_empty());
    assert!(w.round(&l, at(4400)).is_empty());
    let e = w.round(&l, at(5000));
    assert_eq!(e[0].3["now"].as_bool(), Some(false));
    assert_eq!(e[0].3["times"].as_u64(), Some(3));
}

/// A low disk's problem follows the disk while its level stays, with no event; it is told
/// before anything records, by the folder the next recording goes in, and goes on through a
/// recording there. Another folder's disk has a level of its own.
#[test]
fn a_low_disk_is_told_before_a_recording_and_kept_up_to_date() {
    const GB: u64 = 1_000_000_000;
    let (mut w, now) = (Watcher::default(), Instant::now());
    let next = |dir: &str, gb: u64| Look {
        next_disk: Some((dir.into(), Some((gb * GB, 100 * GB)))),
        ..Default::default()
    };
    assert!(w.round(&next("/rec", 50), now).is_empty());
    let e = w.round(&next("/rec", 4), now);
    assert_eq!((e[0].0, e[0].1), ("disk_low", "warning"));
    assert_eq!(
        (&e[0].3["folder"], &e[0].3["path"]),
        (&json!(""), &json!("/rec"))
    );
    assert!(w.round(&next("/rec", 3), now).is_empty());
    let p = w.problems();
    assert_eq!(p.len(), 1);
    assert_eq!(p[0]["free_bytes"], 3 * GB);
    assert_eq!(
        p[0]["text"],
        "the recordings' disk is almost full (3 GB left)"
    );
    // A recording there: the same disk, no event again.
    let l = Look {
        record: Some(RecordLook {
            folder: "Sunday".into(),
            path: "/rec/Sunday".into(),
            free: Some((2 * GB, 100 * GB)),
            ..Default::default()
        }),
        ..Default::default()
    };
    assert!(w.round(&l, now).is_empty());
    let p = w.problems();
    assert_eq!(
        (&p[0]["folder"], &p[0]["free_gb"]),
        (&json!("Sunday"), &json!(2.0))
    );
    // Not told by the disk for a moment, or one that says nothing: as it was.
    let mut unknown = next("/rec", 0);
    unknown.next_disk = Some(("/rec".into(), None));
    assert!(w.round(&unknown, now).is_empty());
    unknown.next_disk = Some(("/rec".into(), Some((0, 0))));
    assert!(w.round(&unknown, now).is_empty());
    assert_eq!(w.problems().len(), 1);
    // Between the limits it stays; in another folder it is another disk's.
    assert!(w.round(&next("/rec", 8), now).is_empty());
    assert_eq!(w.problems().len(), 1);
    let e = w.round(&next("/other", 8), now);
    assert_eq!((e[0].1, &e[0].3["over"]), ("ok", &json!(true)));
    assert!(w.problems().is_empty());
}

/// An error the recording goes on after isn't said to have stopped it; the same error is
/// said again as what stopped it once it has.
#[test]
fn a_recording_that_goes_on_isnt_said_stopped() {
    let mut w = Watcher::default();
    let now = Instant::now();
    let mut l = Look {
        record: Some(RecordLook {
            folder: "Sunday".into(),
            error: Some("Input/output error".into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let e = w.round(&l, now);
    assert_eq!((e[0].0, e[0].1), ("recorder_failed", "warning"));
    assert!(!e[0].2.contains("stopped"), "{}", e[0].2);
    assert!(w.round(&l, now).is_empty());
    l.record.as_mut().unwrap().ended = true;
    let e = w.round(&l, now);
    assert_eq!((e[0].0, e[0].1), ("recorder_failed", "error"));
    assert!(e[0].2.contains("stopped"), "{}", e[0].2);
    assert_eq!(w.problems().len(), 1);
}

fn playing(recording: &str, underruns: u64) -> Look {
    Look {
        soundcheck: Some(SoundcheckLook {
            recording: recording.into(),
            underruns,
        }),
        ..Default::default()
    }
}

/// A soundcheck's blocks not read in time: a problem from the first, its numbers following
/// the count with no event, kept until 30 s after the last one; `new` counts from its start.
#[test]
fn a_soundcheck_read_too_late_is_a_problem_until_it_is_calm() {
    let t0 = Instant::now();
    let at = |s: u64| t0 + Duration::from_secs(s);
    let mut w = Watcher::default();
    assert!(w.round(&playing("Sunday", 0), at(0)).is_empty());
    let e = w.round(&playing("Sunday", 1), at(1));
    assert_eq!(names(&e), ["soundcheck_late"]);
    assert_eq!(e[0].1, "warning");
    assert_eq!(
        e[0].3,
        json!({"recording": "Sunday", "underruns": 1, "new": 1})
    );
    assert!(e[0].2.ends_with("1 block was silent"), "{}", e[0].2);
    // More of them: the same problem, its numbers now.
    assert!(w.round(&playing("Sunday", 12), at(20)).is_empty());
    let p = w.problems();
    assert_eq!(p.len(), 1);
    assert_eq!(
        (&p[0]["problem"], &p[0]["underruns"], &p[0]["new"]),
        (&json!("soundcheck_late"), &json!(12), &json!(12))
    );
    // Kept for 30 s after the last one, not after the first.
    assert!(w.round(&playing("Sunday", 12), at(49)).is_empty());
    assert_eq!(w.problems().len(), 1);
    let e = w.round(&playing("Sunday", 12), at(50));
    assert_eq!((e[0].0, e[0].1), ("soundcheck_late", "ok"));
    assert_eq!(
        e[0].3,
        json!({"recording": "Sunday", "underruns": 12, "new": 12, "over": true})
    );
    assert!(w.problems().is_empty());
    assert!(w.round(&playing("Sunday", 12), at(51)).is_empty());
    // Again: `new` from here on, `underruns` the whole soundcheck's.
    let e = w.round(&playing("Sunday", 15), at(60));
    assert_eq!(
        e[0].3,
        json!({"recording": "Sunday", "underruns": 15, "new": 3})
    );
    assert!(e[0].2.ends_with("3 blocks were silent"), "{}", e[0].2);
}

/// The soundcheck stopped, or loaded again: the problem is over at once; the next one's
/// count is its own.
#[test]
fn a_soundcheck_stopped_ends_its_late_problem() {
    let now = Instant::now();
    let mut w = Watcher::default();
    // (Late before the first look at it: told.)
    assert_eq!(
        names(&w.round(&playing("Sunday", 5), now)),
        ["soundcheck_late"]
    );
    let e = w.round(&Look::default(), now);
    assert_eq!((e[0].0, e[0].1), ("soundcheck_late", "ok"));
    assert_eq!(
        (&e[0].3["underruns"], &e[0].3["over"]),
        (&json!(5), &json!(true))
    );
    assert!(w.problems().is_empty());
    assert!(w.round(&Look::default(), now).is_empty());
    // Late, then loaded again between two looks: over; not late yet.
    assert_eq!(w.round(&playing("Sunday", 5), now).len(), 1);
    let e = w.round(&playing("Sunday", 0), now);
    assert_eq!((e.len(), e[0].1), (1, "ok"));
    assert!(w.problems().is_empty());
    // Another recording, late at once: the first's over, then its own.
    assert_eq!(w.round(&playing("Sunday", 2), now).len(), 1);
    let e = w.round(&playing("Monday", 4), now);
    assert_eq!((e[0].1, e[1].1), ("ok", "warning"));
    assert_eq!(
        (&e[1].3["recording"], &e[1].3["new"]),
        (&json!("Monday"), &json!(4))
    );
    assert_eq!(w.problems().len(), 1);
}
