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
        dropped: 0,
        lag_s: 0.0,
        buffer_s: 4.0,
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

/// A desk that can't keep up names the three plugins with the largest mean time, the largest
/// first, with their strip, time and share of the block; those that take none, or that the
/// host hasn't told, are not named. The problem follows while blocks go on being late.
#[test]
fn an_overloaded_desk_names_its_costliest_plugins() {
    use crate::plugins::PluginTime;
    use idn_plugin_host::protocol::PluginCost;
    let plugin = |strip: &str, index: usize, name: &str, mean_us: Option<f64>| PluginTime {
        strip: strip.into(),
        index,
        name: name.into(),
        key: format!("clap:/{name}#x"),
        cost: mean_us.map(|mean_us| PluginCost {
            mean_us,
            // (Not what they are chosen by.)
            worst_us: 3000.0 - mean_us,
            ..Default::default()
        }),
    };
    let desk = |reverb: f64| {
        crate::plugins::costliest(
            vec![
                strip_of(
                    3,
                    vec![
                        plugin("channel 3", 0, "Gate", Some(12.0)),
                        plugin("channel 3", 1, "Reverb", Some(reverb)),
                    ],
                ),
                strip_of(
                    4,
                    vec![
                        plugin("channel 4", 0, "Asleep", Some(0.0)),
                        plugin("channel 4", 1, "Unknown", None),
                    ],
                ),
                strip_of(
                    1000,
                    vec![
                        plugin("main", 0, "Limiter", Some(250.0)),
                        plugin("main", 1, "EQ", Some(80.0)),
                    ],
                ),
            ],
            COSTLIEST,
        )
    };
    let t0 = Instant::now();
    let mut w = Watcher::default();
    let mut l = Look {
        period_ms: 2.0,
        costliest: desk(900.0),
        ..Default::default()
    };
    assert!(w.round(&l, t0).is_empty());
    l.late_blocks = 5;
    let e = w.round(&l, t0 + Duration::from_secs(1));
    let named = |f: &Value| -> Vec<(String, f64, f64)> {
        let all = f["plugins"].as_array().unwrap().iter();
        all.map(|p| {
            let n = |k: &str| p[k].as_f64().unwrap();
            (s(p, "name").to_owned(), n("block_us"), n("load_pct"))
        })
        .collect()
    };
    let one = |name: &str, us: f64, pct: f64| (name.to_owned(), us, pct);
    assert_eq!(
        named(&e[0].3),
        [
            one("Reverb", 900.0, 45.0),
            one("Limiter", 250.0, 12.5),
            one("EQ", 80.0, 4.0)
        ]
    );
    assert_eq!(e[0].3["plugins"][0]["strip"], "channel 3");
    assert_eq!(e[0].3["plugins"][0]["index"], 1);
    assert!(
        e[0].2
            .contains("Reverb on channel 3 900 µs (45% of a block)"),
        "{}",
        e[0].2
    );
    // Later than before, the reverb gone lighter: no new event, the problem's list follows.
    l.late_blocks = 9;
    l.costliest = desk(100.0);
    assert!(w.round(&l, t0 + Duration::from_secs(2)).is_empty());
    let p = w.problems();
    assert_eq!(named(&p[0])[0], one("Limiter", 250.0, 12.5));
    // Without plugins the text is as it was.
    l.costliest.clear();
    assert!(!overloaded(&l, LateBy::Work).0.contains("plugin"));
}

/// The desk's late blocks are put down to what most of the newest had, not to what there
/// was before, and never to the plugins: those are beside it.
#[test]
fn an_overloaded_desk_says_its_own_reason() {
    let t0 = Instant::now();
    let at = |s: u64| t0 + Duration::from_secs(s);
    let counts = |work: u64, not_run: u64, waited: u64| SlowCounts {
        work,
        not_run,
        waited,
        plugins: 0,
    };
    let mut w = Watcher::default();
    let mut l = Look {
        period_ms: 2.0,
        slow_blocks: 500,
        slow_by: counts(500, 0, 0),
        costliest: vec![late_plugin("Reverb", 900.0)],
        ..Default::default()
    };
    assert!(w.round(&l, at(0)).is_empty());
    l.slow_blocks += 12;
    l.slow_by = counts(502, 9, 1);
    let e = w.round(&l, at(1));
    assert_eq!(
        (names(&e), &e[0].3["why"]),
        (vec!["overloaded"], &json!("not_run"))
    );
    assert_eq!(
        e[0].3["slow_blocks_by"],
        json!({"work": 502, "not_run": 9, "waited": 1, "plugins": 0})
    );
    let (reason, beside) = e[0]
        .2
        .split_once("; plugins also use processor time: ")
        .unwrap();
    assert!(
        reason.contains("its clock didn't run all through"),
        "{reason}"
    );
    assert!(beside.starts_with("Reverb on channel 3"), "{beside}");
    // The problem's reason follows.
    let mut why = |l: &Look, s: u64| {
        assert!(w.round(l, at(s)).is_empty());
        w.problems()[0]["why"].clone()
    };
    l.slow_blocks += 10;
    l.slow_by = counts(502, 9, 11);
    assert_eq!(why(&l, 2), "waited");
    l.slow_blocks += 10;
    l.slow_by = counts(507, 14, 11);
    assert_eq!(why(&l, 3), "work", "as many of both");
    // Blocks left out, none of them over its time.
    l.late_blocks = 4;
    assert_eq!(why(&l, 4), "skipped");
}

/// A plugin of channel 3 that takes `mean_us` a block.
fn late_plugin(name: &str, mean_us: f64) -> crate::plugins::PluginTime {
    crate::plugins::PluginTime {
        strip: "channel 3".into(),
        index: 1,
        name: name.into(),
        key: format!("clap:/{name}#x"),
        cost: Some(idn_plugin_host::protocol::PluginCost {
            mean_us,
            ..Default::default()
        }),
    }
}

/// A look at channel 3, whose plugins were late for `late` blocks so far.
fn late_strip(late: u64) -> Look {
    let at = StripLook {
        late,
        costliest: Some(late_plugin("Reverb", 900.0)),
    };
    Look {
        period_ms: 2.0,
        strips: [("channel 3".to_owned(), at)].into(),
        ..Default::default()
    }
}

/// A strip whose plugins are late is named with its costliest plugin, once, from the third
/// block on; its numbers follow, and it is over by itself after the calm time. One block
/// alone is nothing, nor what was late before the first look; the desk isn't overloaded.
#[test]
fn a_strip_with_late_plugins_is_a_problem_until_it_is_calm() {
    let t0 = Instant::now();
    let at = |s: u64| t0 + Duration::from_secs(s);
    let mut w = Watcher::default();
    assert!(w.round(&late_strip(40), at(0)).is_empty());
    assert!(w.round(&late_strip(41), at(1)).is_empty(), "one alone");
    assert!(w.round(&late_strip(41), at(11)).is_empty(), "forgotten");
    assert!(w.round(&late_strip(43), at(12)).is_empty(), "two");
    let e = w.round(&late_strip(44), at(13));
    assert_eq!((names(&e), e[0].1), (vec!["plugins_late"], "warning"));
    assert_eq!(
        e[0].3,
        json!({"strip": "channel 3", "new": 3, "late_blocks": 44,
               "plugin": {"index": 1, "name": "Reverb", "key": "clap:/Reverb#x",
                          "block_us": 900.0, "load_pct": 45.0}})
    );
    assert!(
        e[0].2.starts_with("channel 3: ") && e[0].2.contains("Reverb 900 µs (45% of a block)"),
        "{}",
        e[0].2
    );
    assert!(w.round(&late_strip(50), at(14)).is_empty(), "told once");
    let p = w.problems();
    assert_eq!((p.len(), &p[0]["new"]), (1, &json!(9)));
    assert!(w.round(&late_strip(50), at(23)).is_empty());
    let e = w.round(&late_strip(50), at(24));
    assert_eq!(
        (e[0].1, &e[0].3),
        (
            "ok",
            &json!({"strip": "channel 3", "late_blocks": 50, "over": true})
        )
    );
    assert!(w.problems().is_empty());
    // Late again, and its plugins taken off it.
    assert_eq!(names(&w.round(&late_strip(60), at(25))), ["plugins_late"]);
    let e = w.round(&Look::default(), at(26));
    assert_eq!((names(&e), e[0].1), (vec!["plugins_late"], "ok"));
    assert!(w.problems().is_empty());
}

/// Late plugins on a desk nothing goes through are only counted. On a strip that is out
/// whole they are told by `plugin_failed` alone, also at the look it is back; a strip out at
/// one look only was late, and is told as that.
#[test]
fn late_plugins_of_an_idle_desk_or_a_strip_that_is_out_are_not_told() {
    let t0 = Instant::now();
    let at = |s: u64| t0 + Duration::from_secs(s);
    let late = |e: &[Ev]| -> Vec<&str> {
        let own = e.iter().filter(|x| x.0 == "plugins_late");
        own.map(|x| x.1).collect()
    };
    let idle = |n: u64| Look {
        through: NOTHING,
        ..late_strip(n)
    };
    let mut w = Watcher::default();
    assert!(w.round(&idle(0), at(0)).is_empty());
    assert!(w.round(&idle(20), at(1)).is_empty());
    assert!(w.round(&late_strip(20), at(2)).is_empty(), "nor later");
    assert_eq!(late(&w.round(&late_strip(30), at(3))), ["warning"]);
    assert!(
        w.round(&idle(40), at(4)).is_empty(),
        "idle at this look only"
    );
    assert_eq!(late(&w.round(&idle(50), at(5))), ["ok"]);
    let is_out = |n: u64| {
        let mut l = late_strip(n);
        let e = json!({"strip": "channel 3", "error": "stopped answering", "scope": "strip"});
        l.plugin_errors.insert(("channel 3".to_owned(), None), e);
        l
    };
    let mut w = Watcher::default();
    w.round(&late_strip(0), at(0));
    for s in 1..4 {
        assert!(late(&w.round(&is_out(500 * s), at(s))).is_empty(), "{s}");
    }
    assert!(late(&w.round(&late_strip(1600), at(4))).is_empty());
    assert!(late(&w.round(&late_strip(1600), at(5))).is_empty());
    assert!(late(&w.round(&is_out(1700), at(6))).is_empty());
    assert_eq!(late(&w.round(&late_strip(1800), at(7))), ["warning"]);
}

/// A strip's plugins as the desk lists them.
fn strip_of(chain: u32, plugins: Vec<crate::plugins::PluginTime>) -> crate::plugins::StripTime {
    crate::plugins::StripTime { chain, plugins }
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
    l.behind_round_fell = (1, 7.5);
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
    l.behind_round_fell = (3, 21.0);
    assert!(w.round(&l, at(3000)).is_empty());
    l.behind.now = false;
    l.behind_round_worst_ms = 0.0;
    l.behind_round_fell = (0, 0.0);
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
        (Some(28.5), Some(9.0))
    );
    assert_eq!(f["blocks"].as_u64(), Some(4));
    assert_eq!(
        e[0].2,
        "the desk is on time again: 4 blocks late in the last episode, the worst 9.0 ms, \
         28.5 ms behind in all"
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

/// A round's blocks behind for the watch: `times` more times behind, `blocks` late, the
/// latest `worst_ms`, the latest of each time `fell_ms` in all.
fn late_round(l: &mut Look, times: u64, blocks: u64, worst_ms: f64, fell_ms: f64) {
    l.behind.count += times;
    if times > 0 {
        l.behind.last_ms = worst_ms;
    }
    l.behind.worst_ms = l.behind.worst_ms.max(worst_ms);
    l.behind_round_worst_ms = worst_ms;
    l.behind_round_fell = (blocks, fell_ms);
}

/// One late block lasted as long as it was late, not as long as the watch took to see the
/// desk on time again.
#[test]
fn one_late_block_lasts_as_long_as_it_was_late() {
    let t0 = Instant::now();
    let at = |s: u64| t0 + Duration::from_secs(s);
    let (mut w, mut l) = (Watcher::default(), Look::default());
    assert!(w.round(&l, at(0)).is_empty());
    late_round(&mut l, 1, 1, 8.5, 8.5);
    assert_eq!(w.round(&l, at(1))[0].3["now"], json!(true));
    late_round(&mut l, 0, 0, 0.0, 0.0);
    assert!(w.round(&l, at(2)).is_empty(), "settling");
    let e = w.round(&l, at(3));
    let f = &e[0].3;
    assert_eq!(
        (&f["now"], &f["times"], &f["blocks"]),
        (&json!(false), &json!(1), &json!(1))
    );
    assert_eq!(
        (&f["lasted_ms"], &f["episode_worst_ms"]),
        (&json!(8.5), &json!(8.5))
    );
    assert_eq!(
        e[0].2,
        "the desk is on time again: 1 block late in the last episode, by 8.5 ms"
    );
}

/// Two times behind apart: each with its own blocks, latest and sum, nothing of the one
/// before.
#[test]
fn two_times_behind_apart_are_told_each_with_its_own() {
    let t0 = Instant::now();
    let at = |s: u64| t0 + Duration::from_secs(s);
    let (mut w, mut l) = (Watcher::default(), Look::default());
    assert!(w.round(&l, at(0)).is_empty());
    let (mut stops, mut texts) = (Vec::new(), Vec::new());
    for (start, times, blocks, worst, late) in [(1, 2, 3, 8.5, 14.5), (10, 1, 2, 6.0, 6.0)] {
        late_round(&mut l, times, blocks, worst, late);
        assert_eq!(w.round(&l, at(start))[0].3["now"], json!(true));
        late_round(&mut l, 0, 0, 0.0, 0.0);
        assert!(w.round(&l, at(start + 1)).is_empty(), "settling");
        let (_, _, text, f) = w.round(&l, at(start + 2)).remove(0);
        texts.push(text);
        stops.push(f);
    }
    let of = |f: &Value| {
        let n = |k: &str| f[k].as_f64().unwrap();
        ["times", "blocks", "episode_worst_ms", "lasted_ms"].map(n)
    };
    assert_eq!(of(&stops[0]), [2.0, 3.0, 8.5, 14.5]);
    assert_eq!(of(&stops[1]), [1.0, 2.0, 6.0, 6.0]);
    // (In all only of more than one.)
    assert!(
        texts[0].ends_with(
            "3 blocks late in the last episode, the worst 8.5 ms, 14.5 ms behind in all"
        ),
        "{}",
        texts[0]
    );
    assert!(
        texts[1].ends_with("2 blocks late in the last episode, the worst 6.0 ms"),
        "{}",
        texts[1]
    );
}

/// A desk nothing goes through.
const NOTHING: ThroughLook = ThroughLook {
    silent_inputs: true,
    silent_outputs: true,
    recording: false,
    export: false,
};

/// Any one thing that goes through the desk, or may, is something.
#[test]
fn nothing_goes_through_only_with_none_of_all() {
    assert!(NOTHING.nothing());
    assert!(!ThroughLook::default().nothing(), "not known: something");
    let some: [fn(&mut ThroughLook); 4] = [
        |t| t.silent_inputs = false,
        |t| t.silent_outputs = false,
        |t| t.recording = true,
        |t| t.export = true,
    ];
    for (k, change) in some.iter().enumerate() {
        let mut t = NOTHING;
        change(&mut t);
        assert!(!t.nothing(), "{k}: {t:?}");
    }
}

/// What a running desk's look says goes through it: nothing once it has been silent, though
/// it has an output card, a tap on its output and a channel in the IEM flow; a recording of
/// silence is something.
#[test]
fn a_look_sees_what_goes_through_the_desk() {
    let dir = idn_common::testing::TempDir::new("mixer-through");
    let c = console("Through test", |cfg| {
        cfg.recordings = Some(dir.path().to_owned());
        // (None of that name: the desk goes on trying to open it.)
        cfg.card_out = Some(crate::card::CardOut {
            device: Some("no such card (through test)".into()),
        });
    });
    let _tap = c.output().tap(|_| {});
    c.command("channel", &json!({"n": 1, "iem": true})).unwrap();
    let through = || look(&c.shared).through;
    assert!(!through().nothing(), "not silent for long enough yet");
    // 10 s of silence, run beside the clock's own blocks.
    let (block, outputs) = (c.shared.said.block(), c.shared.said.io().1);
    let mut out = vec![vec![0.0; block]; outputs];
    for _ in 0..=10 * c.shared.rate as usize / block {
        c.shared.desk.lock_ok().process(&[], &mut out);
    }
    assert_eq!(through(), NOTHING);
    c.record_start(Some(vec![1]), Some("Take")).unwrap();
    assert!(through().recording && !through().nothing());
    c.record_stop().unwrap();
    assert!(!through().recording);
}

/// A desk nothing goes through: a late block is counted, with no event and no problem, and
/// isn't told later either. With sound on an input, or a recording with silent inputs, it is
/// told as ever.
#[test]
fn an_idle_desk_late_is_only_counted() {
    let sound = ThroughLook {
        silent_inputs: false,
        ..NOTHING
    };
    let recording = ThroughLook {
        recording: true,
        ..NOTHING
    };
    for busy in [sound, recording] {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut w = Watcher::default();
        let mut l = Look {
            through: NOTHING,
            ..Default::default()
        };
        assert!(w.round(&l, at(0)).is_empty());
        late_round(&mut l, 1, 1, 8.0, 8.0);
        assert!(w.round(&l, at(1)).is_empty(), "idle");
        assert!(w.problems().is_empty());
        // Something goes through it: what was before isn't told.
        l.through = busy;
        late_round(&mut l, 0, 0, 0.0, 0.0);
        assert!(w.round(&l, at(2)).is_empty(), "{busy:?}");
        late_round(&mut l, 1, 1, 6.0, 6.0);
        let e = w.round(&l, at(3));
        assert_eq!((names(&e), e[0].1), (vec!["behind"], "warning"), "{busy:?}");
        assert_eq!(e[0].3["count"], json!(2), "the idle one counted");
        late_round(&mut l, 0, 0, 0.0, 0.0);
        assert!(w.round(&l, at(4)).is_empty());
        let e = w.round(&l, at(5));
        assert_eq!(
            (&e[0].3["times"], &e[0].3["lasted_ms"]),
            (&json!(1), &json!(6.0))
        );
    }
}

/// The desk becomes idle while it is behind: the stop is told at once, though it is still
/// late, so no start is left open; not at the first idle look, as something may have gone
/// through since the one before. Still behind as something goes through again: a new start.
#[test]
fn a_desk_that_becomes_idle_ends_its_time_behind() {
    let t0 = Instant::now();
    let at = |s: u64| t0 + Duration::from_secs(s);
    let (mut w, mut l) = (Watcher::default(), Look::default());
    assert!(w.round(&l, at(0)).is_empty());
    l.behind.now = true;
    late_round(&mut l, 1, 2, 9.0, 9.0);
    assert_eq!(w.round(&l, at(1))[0].1, "warning");
    l.through = NOTHING;
    late_round(&mut l, 0, 1, 7.0, 0.0);
    assert!(w.round(&l, at(2)).is_empty(), "idle at this look only");
    let e = w.round(&l, at(3));
    assert_eq!((names(&e), e[0].1), (vec!["behind"], "ok"));
    assert_eq!(e[0].3["now"], json!(false));
    assert_eq!(e[0].3["lasted_ms"], json!(9.0));
    assert!(
        e[0].2
            .starts_with("nothing goes through the desk any more: 4 blocks late"),
        "{}",
        e[0].2
    );
    assert!(w.round(&l, at(4)).is_empty(), "told once");
    assert!(w.problems().is_empty());
    l.through = ThroughLook::default();
    let e = w.round(&l, at(5));
    assert_eq!((e[0].1, &e[0].3["now"]), ("warning", &json!(true)));
    // It is as far behind as it got, though it grew no more since.
    l.behind.now = false;
    late_round(&mut l, 0, 0, 0.0, 0.0);
    assert!(w.round(&l, at(6)).is_empty(), "settling");
    assert_eq!(w.round(&l, at(7))[0].3["lasted_ms"], json!(9.0));
}

/// Blocks skipped on a desk nothing goes through: counted, no overload, then or later; one
/// there is as the desk becomes idle is over.
#[test]
fn an_idle_desk_is_not_overloaded() {
    let t0 = Instant::now();
    let at = |s: u64| t0 + Duration::from_secs(s);
    let mut w = Watcher::default();
    let mut l = Look {
        through: NOTHING,
        ..Default::default()
    };
    assert!(w.round(&l, at(0)).is_empty());
    l.late_blocks = 20;
    l.slow_blocks = 2 * SLOW_PER_ROUND;
    assert!(w.round(&l, at(1)).is_empty());
    assert!(w.problems().is_empty());
    l.through = ThroughLook::default();
    assert!(w.round(&l, at(2)).is_empty(), "not told later");
    l.late_blocks = 21;
    let e = w.round(&l, at(3));
    assert_eq!((names(&e), e[0].1), (vec!["overloaded"], "warning"));
    assert_eq!(e[0].3["late_blocks"], json!(21), "the idle ones counted");
    l.through = NOTHING;
    assert!(w.round(&l, at(4)).is_empty(), "idle at this look only");
    assert_eq!(w.problems().len(), 1);
    let e = w.round(&l, at(5));
    assert_eq!((names(&e), e[0].1), (vec!["overloaded"], "ok"));
    assert_eq!(e[0].3["over"], json!(true));
    assert!(w.problems().is_empty());
}

/// The clock's thread woken late on a desk nothing goes through: logged, no problem, and
/// not part of one later; a problem there is as the desk becomes idle is over.
#[test]
fn a_clock_woken_late_is_no_problem_on_an_idle_desk() {
    let t0 = Instant::now();
    let at = |s: u64| t0 + Duration::from_secs(s);
    let mut w = Watcher::default();
    let mut l = Look {
        held_max: 1,
        through: NOTHING,
        ..Default::default()
    };
    assert!(w.round(&l, at(0)).is_empty());
    l.held.count = 5;
    l.held_round_worst = HeldAt { ms: 6.0, cpu: None };
    assert!(w.round(&l, at(1)).is_empty());
    assert!(w.held_line(at(1)).is_some(), "logged");
    assert!(w.problems().is_empty());
    l.through = ThroughLook::default();
    l.held.count = 6;
    assert!(w.round(&l, at(2)).is_empty(), "the idle ones don't count");
    l.held.count = 7;
    let e = w.round(&l, at(3));
    assert_eq!((names(&e), e[0].1), (vec!["clock_held"], "warning"));
    assert_eq!(e[0].3["times"], json!(2));
    l.through = NOTHING;
    assert!(w.round(&l, at(4)).is_empty());
    assert_eq!(w.problems().len(), 1);
    let e = w.round(&l, at(5));
    assert_eq!((names(&e), e[0].1), (vec!["clock_held"], "ok"));
    assert_eq!(e[0].3["over"], json!(true));
    assert!(w.problems().is_empty());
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
    assert_eq!(e[0].3["timer"], Value::Null);
    l.held_round_worst = HeldAt::default();
    assert!(w.round(&l, at(80)).is_empty(), "told once");
    let p = w.problems();
    assert_eq!((p.len(), p[0]["times"].as_u64()), (1, Some(1)));
    // A minute without one.
    let e = w.round(&l, at(91));
    assert_eq!((names(&e), e[0].1), (vec!["clock_held"], "ok"));
    assert!(w.problems().is_empty());
}

/// A coarse timer is named as the reason, in the log and the problem, and no other program.
#[test]
fn a_clock_woken_late_by_a_coarse_timer_is_told_so() {
    let t0 = Instant::now();
    let text = |timer: Timer| {
        let mut w = Watcher::default();
        let mut l = Look {
            timer: Some(timer),
            ..Default::default()
        };
        assert!(w.round(&l, t0).is_empty());
        l.held.count = 1;
        l.held_round_worst = HeldAt { ms: 7.8, cpu: None };
        let e = w.round(&l, t0 + Duration::from_secs(1));
        assert_eq!(e[0].3["timer"], json!(timer.name()));
        let line = w.held_line(t0 + Duration::from_secs(1)).unwrap();
        assert!(line.contains("7.8 ms late"), "{line}");
        [e[0].2.clone(), line]
    };
    for t in text(Timer::Coarse) {
        assert!(t.contains("timer") && !t.contains("program"), "{t}");
    }
    for t in text(Timer::HighResolution) {
        assert!(t.contains("program") && !t.contains("timer"), "{t}");
    }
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

fn recording(folder: &str, dropped: u64, lag_s: f64) -> Look {
    Look {
        record: Some(RecordLook {
            folder: folder.into(),
            path: format!("/rec/{folder}"),
            dropped,
            lag_s,
            buffer_s: 4.0,
            ..Default::default()
        }),
        record_late_s: 2.0,
        record_late_clear: Duration::from_secs(30),
        ..Default::default()
    }
}

/// A recording's blocks lost to a slow disk: a problem from the first, its numbers following
/// with no event, kept until 30 s after the last one; `new` counts from its start.
#[test]
fn a_recording_that_loses_blocks_is_a_problem_until_its_disk_keeps_up() {
    let t0 = Instant::now();
    let at = |s: u64| t0 + Duration::from_secs(s);
    let mut w = Watcher::default();
    assert!(w.round(&recording("Sunday", 0, 0.1), at(0)).is_empty());
    let e = w.round(&recording("Sunday", 1, 4.02), at(1));
    assert_eq!(names(&e), ["recorder_late"]);
    assert_eq!(e[0].1, "warning");
    assert_eq!(
        e[0].3,
        json!({"folder": "Sunday", "path": "/rec/Sunday", "dropped_blocks": 1, "new": 1,
               "lag_s": 4.0})
    );
    assert!(e[0].2.contains("1 block was lost"), "{}", e[0].2);
    assert!(e[0].2.contains("4.0 s behind"), "{}", e[0].2);
    // More of them: the same problem, its numbers now.
    assert!(w.round(&recording("Sunday", 2120, 5.0), at(8)).is_empty());
    let p = w.problems();
    assert_eq!(p.len(), 1);
    assert_eq!(
        (&p[0]["problem"], &p[0]["dropped_blocks"], &p[0]["lag_s"]),
        (&json!("recorder_late"), &json!(2120), &json!(5.0))
    );
    // Caught up: kept for 30 s after the last look that was bad.
    assert!(w.round(&recording("Sunday", 2120, 0.0), at(37)).is_empty());
    assert_eq!(w.problems().len(), 1);
    let e = w.round(&recording("Sunday", 2120, 0.0), at(38));
    assert_eq!((e[0].0, e[0].1), ("recorder_late", "ok"));
    assert_eq!(
        (&e[0].3["dropped_blocks"], &e[0].3["over"]),
        (&json!(2120), &json!(true))
    );
    assert!(w.problems().is_empty());
    assert!(w.round(&recording("Sunday", 2120, 0.0), at(39)).is_empty());
    // Again: `new` from here on.
    let e = w.round(&recording("Sunday", 2123, 0.0), at(50));
    assert_eq!(
        (&e[0].3["dropped_blocks"], &e[0].3["new"]),
        (&json!(2123), &json!(3))
    );
}

/// A recording far behind is a problem before anything of it is lost; a little behind isn't.
#[test]
fn a_recording_far_behind_is_a_problem_before_it_loses_blocks() {
    let t0 = Instant::now();
    let at = |s: u64| t0 + Duration::from_secs(s);
    let mut w = Watcher::default();
    assert!(w.round(&recording("Sunday", 0, 1.9), at(0)).is_empty());
    let e = w.round(&recording("Sunday", 0, 2.5), at(1));
    assert_eq!((e[0].0, e[0].1), ("recorder_late", "warning"));
    assert_eq!(e[0].3["new"], 0);
    assert!(e[0].2.contains("2.5 s behind"), "{}", e[0].2);
    // Still behind long after: still a problem, told once.
    assert!(w.round(&recording("Sunday", 0, 3.0), at(60)).is_empty());
    assert_eq!(w.problems().len(), 1);
    let e = w.round(&recording("Sunday", 0, 0.0), at(90));
    assert_eq!((e[0].1, &e[0].3["over"]), ("ok", &json!(true)));
    assert!(w.problems().is_empty());
    // The desk's own limits: later a problem, and sooner over.
    let own = |lag_s: f64| Look {
        record_late_s: 5.0,
        record_late_clear: Duration::from_secs(10),
        ..recording("Sunday", 0, lag_s)
    };
    assert!(w.round(&own(5.0), at(100)).is_empty());
    assert_eq!(w.round(&own(5.1), at(101)).len(), 1);
    assert!(w.round(&own(0.0), at(110)).is_empty());
    assert_eq!(w.round(&own(0.0), at(111))[0].1, "ok");
}

/// The recording stopped, ended at an error or another one there: the problem is over at
/// once, and the next one's count is its own.
#[test]
fn a_recordings_end_ends_its_late_problem() {
    let now = Instant::now();
    let mut w = Watcher::default();
    assert_eq!(w.round(&recording("Sunday", 5, 4.0), now).len(), 1);
    let e = w.round(&Look::default(), now);
    assert_eq!((e[0].0, e[0].1), ("recorder_late", "ok"));
    assert_eq!(e[0].3["dropped_blocks"], 5);
    assert!(w.problems().is_empty());
    assert!(w.round(&Look::default(), now).is_empty());
    // Another recording, late at once: the first's over, then its own.
    assert_eq!(w.round(&recording("Sunday", 5, 4.0), now).len(), 1);
    let e = w.round(&recording("Monday", 7, 4.0), now);
    assert_eq!((e[0].1, e[1].1), ("ok", "warning"));
    assert_eq!(
        (&e[0].3["folder"], &e[1].3["folder"], &e[1].3["new"]),
        (&json!("Sunday"), &json!("Monday"), &json!(7))
    );
    // Ended at an error: that is the problem then, not the slow disk; its last numbers told.
    let mut l = recording("Monday", 9, 0.0);
    let r = l.record.as_mut().unwrap();
    (r.ended, r.error) = (true, Some("No space left on device".into()));
    let e = w.round(&l, now);
    assert_eq!(names(&e), ["recorder_failed", "recorder_late"]);
    assert_eq!((e[1].1, &e[1].3["dropped_blocks"]), ("ok", &json!(9)));
    assert_eq!(w.problems().len(), 1);
    assert!(w.round(&l, now).is_empty());
}

/// The event of a recording's end has its numbers at that end, not those of the last look at
/// it, whether nothing or another recording is there by then. One that ended before is not
/// taken for it.
#[test]
fn a_late_recordings_end_has_its_last_numbers() {
    let now = Instant::now();
    let with_ended = |mut l: Look, of: &[(&str, u64)]| {
        let ended = |(folder, dropped): &(&str, u64)| recording(folder, *dropped, 0.0).record;
        l.ended = of.iter().filter_map(ended).collect();
        l
    };
    for after in [Look::default(), recording("Monday", 0, 0.0)] {
        let mut w = Watcher::default();
        w.round(&recording("Sunday", 40, 0.0), now);
        w.round(&recording("Sunday", 3_455, 5.0), now);
        let l = with_ended(after, &[("Friday", 3), ("Sunday", 7_900)]);
        let e = w.round(&l, now);
        assert_eq!((names(&e), e[0].1), (vec!["recorder_late"], "ok"));
        assert_eq!(e[0].3["dropped_blocks"], 7_900);
        assert!(e[0].2.contains("7900 blocks were lost"), "{}", e[0].2);
        assert!(w.problems().is_empty());
    }
}

/// A recording stopped leaves the watch its own count, which it still has once the recorder is
/// gone.
#[test]
fn a_stopped_recording_leaves_its_numbers() {
    let folder = idn_common::testing::TempDir::new("mixer-ended-numbers");
    let c = console("Ended numbers test", |cfg| {
        cfg.recordings = Some(folder.to_path_buf());
    });
    for (k, name) in ["One", "Two"].into_iter().enumerate() {
        c.record_start(Some(vec![1]), Some(name)).unwrap();
        // (Lost, as the clock counts it.)
        let count = c
            .shared
            .recorder
            .lock_ok()
            .as_ref()
            .map(|r| r.dropped_count());
        count.expect("recording").fetch_add(7, Ordering::Relaxed);
        match k {
            0 => c.record_stop().unwrap(),
            _ => c.record_stop_later().unwrap(),
        };
        let l = look(&c.shared);
        assert!(l.record.is_none());
        let last = l.ended.last().expect("nothing left");
        assert_eq!((last.folder.as_str(), l.ended.len()), (name, k + 1));
        assert!(last.dropped >= 7, "{last:?}");
    }
}

/// A desk told to keep little of a recording in memory keeps fewer seconds than asked for,
/// and the answer of `record_start`, the state and the watch say how many.
#[test]
fn a_recordings_memory_is_bounded_and_said() {
    let folder = idn_common::testing::TempDir::new("mixer-buffer-mb");
    let c = console("Buffer memory test", |cfg| {
        cfg.recordings = Some(folder.to_path_buf());
        cfg.rate = Some(96_000);
    });
    c.desk(&json!({"record_buffer_s": 30, "record_buffer_mb": 16}))
        .unwrap();
    // 4 channels at 96 kHz are 1.46 MB a second: 10.9 s in 16 MB.
    let started = c
        .command_answer_as(
            &idn_web::Who::host("test"),
            "record_start",
            &json!({"channels": [1, 2, 3, 4]}),
        )
        .unwrap();
    let s = started["buffer_s"].as_f64().expect("not said");
    assert!((10.7..11.0).contains(&s), "{started}");
    let mb = started["buffer_mb"].as_f64().expect("not said");
    assert!((15.8..=16.0).contains(&mb), "{started}");
    let record = &c.state()["record"];
    assert_eq!(
        (&record["buffer_s"], &record["buffer_mb"]),
        (&started["buffer_s"], &started["buffer_mb"])
    );
    assert_eq!(look(&c.shared).record.expect("recording").buffer_s, s);
    c.record_stop().unwrap();
}

/// The watch waits for no disk: with the desk's files held up, as by a disk that hangs, what
/// goes wrong and what is over is told all the same.
#[test]
fn the_watch_goes_on_while_the_desks_files_hang() {
    use idn_common::testing::{TempDir, wait_for};
    let state = TempDir::new("mixer-watch-hangs");
    let c = console("Hanging disk test", |cfg| {
        cfg.state_dir = Some(state.to_path_buf());
    });
    c.command(
        "channel",
        &json!({"n": 1, "input_b": 2, "failover": true, "shown": true}),
    )
    .unwrap();
    let held = c.shared.saving.desk.lock_ok();
    // (More than one change: a watch on the saving's own thread told the first.)
    for (k, (live, level)) in [(false, "warning"), (true, "ok"), (false, "warning")]
        .into_iter()
        .enumerate()
    {
        c.shared
            .desk
            .lock_ok()
            .set_live(vec![live, true, true, true]);
        wait_for("the watch's event", Duration::from_secs(30), || {
            let (all, _) = c.failure_events().since(0);
            let mut told = all.iter().filter(|e| e["event"] == "failover");
            told.nth(k).is_some_and(|e| e["level"] == level)
        });
    }
    drop(held);
}

/// The desk's problems are told while a file that couldn't be read is being read again, its
/// disk hanging: with what was known before.
#[test]
fn the_problems_are_told_while_a_file_is_read() {
    let c = crate::engine::pretend::desk("Unread file test", 4, 128);
    let file = SNAPSHOTS_FILE;
    c.shared.unread.lock_ok().insert(file, "no disk".into());
    let told = || {
        let all = c.problems();
        all.iter()
            .any(|p| p["file"] == file && p["error"] == "no disk")
    };
    assert!(told());
    let held = c.shared.unread.lock_ok();
    assert!(told());
    drop(held);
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

/// A source whose numbers are `off_ms` old (less than 0: ahead) and not believed for it;
/// `None`: believed.
fn by_time(source: &str, off_ms: Option<f64>) -> NetState {
    NetState {
        source: source.into(),
        blocks: 1,
        delay_ms: 5.0,
        needs_ms: 5.0,
        net_ms: 0.0,
        net_learned_ms: 0.0,
        safety_ms: 0.0,
        room: FeedRoom::Desk,
        missing_samples: 0,
        rises: 0,
        slow_rises: 0,
        clock_off_ms: off_ms,
        clock_looks_right: false,
        clock: if off_ms.is_some() {
            "not_believed"
        } else {
            "measured"
        },
        way_or_clock_ms: None,
        late_least_ms: off_ms,
        clock_left_out: 0,
        clock_beside: 0,
        learned_from_kept_ms: None,
        dead_moments: 0,
        longest_dead_ms: 0.0,
        away: false,
    }
}

/// A source whose clock isn't believed is a problem, told once and its numbers followed,
/// until it is believed again; one no longer routed is forgotten.
#[test]
fn a_source_with_a_wrong_clock_is_a_problem() {
    let t0 = Instant::now();
    let mut w = Watcher::default();
    let mut l = Look {
        by_time: vec![by_time("BOOTH (Mic)", None), by_time("STAGE (Box)", None)],
        ..Default::default()
    };
    assert!(w.round(&l, t0).is_empty());
    l.by_time[0].clock_off_ms = Some(3000.4);
    l.by_time[1] = by_time("STAGE (Box)", Some(-250.0));
    // (Off by unlike amounts: each its own.)
    let e = w.round(&l, t0);
    assert_eq!(names(&e), ["source_clock_wrong", "source_clock_wrong"]);
    assert_eq!(e[0].1, "warning");
    assert_eq!(
        e[0].3,
        json!({"source": "BOOTH (Mic)", "label": "Mic", "off_ms": 3000.0, "way": "behind"})
    );
    assert_eq!(
        (&e[1].3["off_ms"], &e[1].3["way"]),
        (&json!(250.0), &json!("ahead"))
    );
    l.by_time[0].clock_off_ms = Some(3404.0);
    assert!(w.round(&l, t0).is_empty(), "told once");
    let p = w.problems();
    assert_eq!(p.len(), 2);
    assert_eq!(p[0]["problem"], "source_clock_wrong");
    assert_eq!(p[0]["off_ms"], json!(3400.0), "its numbers follow");
    // Believed again.
    l.by_time[0] = by_time("BOOTH (Mic)", None);
    let e = w.round(&l, t0);
    assert_eq!((names(&e), e[0].1), (vec!["source_clock_wrong"], "ok"));
    assert_eq!(e[0].3["source"], "BOOTH (Mic)");
    assert_eq!(e[0].3["over"], json!(true));
    // No longer routed.
    l.by_time.pop();
    assert!(w.round(&l, t0).is_empty());
    assert!(w.problems().is_empty());
}

/// A clock that was set right is not told as wrong by nothing: until it is believed the
/// problem says that it is watched, its own or this machine's.
#[test]
fn a_clock_that_looks_right_again_is_told_as_that() {
    let t0 = Instant::now();
    let mut w = Watcher::default();
    let mut l = Look {
        by_time: vec![by_time("BOOTH (Mic)", Some(1000.0))],
        ..Default::default()
    };
    assert_eq!(names(&w.round(&l, t0)), ["source_clock_wrong"]);
    assert!(w.problems()[0].get("looks_right").is_none());
    let watched = |s: &mut NetState| (s.clock_off_ms, s.clock_looks_right) = (Some(2.0), true);
    watched(&mut l.by_time[0]);
    assert!(w.round(&l, t0).is_empty(), "no event of its own");
    let p = w.problems();
    assert_eq!((p.len(), &p[0]["looks_right"]), (1, &json!(true)));
    assert_eq!(
        p[0]["text"],
        "Mic: its clock looks right again; it is watched for a while before it is believed, \
         and played by when its sound arrives until then"
    );
    // All of them: it was this machine's, and one that is still off says it still is.
    l.by_time.push(by_time("STAGE (Box)", Some(3.0)));
    w.round(&l, t0);
    assert!(w.problems()[0].get("looks_right").is_none());
    watched(&mut l.by_time[1]);
    w.round(&l, t0);
    let p = w.problems();
    assert_eq!(p[0]["problem"], "clock_here_wrong");
    assert_eq!(p[0]["looks_right"], json!(true));
    let text = p[0]["text"].as_str().expect("a text");
    assert!(
        text.starts_with("this machine's clock looks right again"),
        "{text}"
    );
}

/// What is told of a wrong clock can be read: a round figure that stands still while the
/// source's lateness moves by a few milliseconds from look to look, and moves with the clock.
#[test]
fn the_figure_of_a_wrong_clock_stands_still() {
    let t0 = Instant::now();
    let mut w = Watcher::default();
    let mut told = |off_ms: f64, or_way_ms: Option<f64>| {
        let mut source = by_time("BOOTH (Mic)", Some(off_ms));
        source.way_or_clock_ms = or_way_ms;
        let l = Look {
            by_time: vec![source],
            ..Default::default()
        };
        w.round(&l, t0);
        let p = w.problems().remove(0);
        (p["off_ms"].as_f64(), p["text"].as_str().map(str::to_owned))
    };
    let first = told(503.4, None);
    assert_eq!(first.0, Some(500.0));
    assert_eq!(
        first.1.as_deref(),
        Some(
            "Mic: its clock is wrong, 500 ms behind this machine's; it is played by when its \
             sound arrives"
        )
    );
    for off_ms in [505.0, 508.9, 499.1, 512.0, 545.0] {
        assert_eq!(told(off_ms, None), first, "{off_ms}");
    }
    assert_eq!(told(566.0, None).0, Some(570.0));
    // A little one: to the millisecond, and 5 ms count.
    assert_eq!(told(22.6, None).0, Some(23.0));
    assert_eq!(told(27.9, None).0, Some(23.0));
    assert_eq!(told(28.2, None).0, Some(28.0));
    // The other way.
    let ahead = told(-250.0, None).1.expect("a text");
    assert!(ahead.contains("250 ms ahead of this machine's"), "{ahead}");
    // Not known how long its way here takes: both that may be wrong are named.
    let either = told(96.0, Some(50.0)).1.expect("a text");
    assert!(either.contains("96 ms after its time"), "{either}");
    assert!(
        either.contains("its clock is wrong, or its way here"),
        "{either}"
    );
    assert!(either.contains("the 50 ms allowed"), "{either}");
}

/// All sources off by the same: this machine's clock is the problem, and no source's; a
/// source's told before is over with it.
#[test]
fn a_wrong_clock_here_is_told_as_that() {
    let t0 = Instant::now();
    let mut w = Watcher::default();
    let mut l = Look {
        by_time: vec![by_time("BOOTH (Mic)", Some(3000.0))],
        ..Default::default()
    };
    assert_eq!(names(&w.round(&l, t0)), ["source_clock_wrong"]);
    l.by_time.push(by_time("STAGE (Box)", Some(3004.0)));
    let e = w.round(&l, t0);
    assert_eq!(names(&e), ["clock_here_wrong", "source_clock_wrong"]);
    assert_eq!((e[0].1, e[1].1), ("warning", "ok"));
    // The sources look old: the clock here is ahead.
    assert_eq!(
        e[0].3,
        json!({"off_ms": 3000.0, "way": "ahead", "sources": 2})
    );
    assert_eq!(e[1].3["over"], json!(true));
    assert!(w.round(&l, t0).is_empty(), "told once");
    let p = w.problems();
    assert_eq!(p.len(), 1);
    assert_eq!(p[0]["problem"], "clock_here_wrong");
    // The clock here set right: the sources are believed again.
    l.by_time = vec![by_time("BOOTH (Mic)", None), by_time("STAGE (Box)", None)];
    let e = w.round(&l, t0);
    assert_eq!((names(&e), e[0].1), (vec!["clock_here_wrong"], "ok"));
    assert_eq!(e[0].3["over"], json!(true));
    assert!(w.problems().is_empty());
}

/// Real-time priority refused is a problem while it is, told once, with what to do; given
/// later it is over.
#[test]
fn real_time_priority_refused_is_a_problem() {
    let now = Instant::now();
    let mut w = Watcher::default();
    let refused = Look {
        realtime_refused: true,
        ..Default::default()
    };
    assert!(w.round(&Look::default(), now).is_empty());
    let e = w.round(&refused, now);
    assert_eq!((names(&e), e[0].1), (vec!["realtime_refused"], "warning"));
    assert!(e[0].2.contains("start the desk again"), "{}", e[0].2);
    assert!(w.round(&refused, now).is_empty(), "told once");
    let p = w.problems();
    assert_eq!(p.len(), 1);
    assert_eq!(
        (&p[0]["problem"], &p[0]["level"]),
        (&json!("realtime_refused"), &json!("warning"))
    );
    let e = w.round(&Look::default(), now);
    assert_eq!((e[0].1, &e[0].3["over"]), ("ok", &json!(true)));
    assert!(w.problems().is_empty());
}

/// A desk whose clock was refused real-time priority runs, and has the problem; once the
/// clock has it, one given up later (a desk behind its blocks) is no refusal.
#[test]
fn a_refused_desk_goes_live_and_says_so() {
    let c = console("Refused test", |_| {});
    // (The clock's thread writes what this machine answered as it starts: after that.)
    idn_common::testing::wait_for("the clock", Duration::from_secs(10), || {
        c.shared.clock_beat.started()
    });
    c.shared.realtime.store(false, Ordering::Relaxed);
    c.shared.realtime_refused.store(true, Ordering::Relaxed);
    assert!(look(&c.shared).realtime_refused);
    let before = c.shared.behind.samples_run();
    idn_common::testing::wait_for("more blocks", Duration::from_secs(10), || {
        c.shared.behind.samples_run() > before
    });
    c.shared.realtime.store(true, Ordering::Relaxed);
    assert!(!look(&c.shared).realtime_refused);
    c.shared.realtime.store(false, Ordering::Relaxed);
    assert!(!look(&c.shared).realtime_refused, "given up, not refused");
}

/// Each restart of the clock is an event with the counts; the problem stays for the set
/// time after the last one, not after the first.
#[test]
fn a_clock_started_again_is_told_each_time() {
    let t0 = Instant::now();
    let at = |s: u64| t0 + Duration::from_secs(s);
    let look = |n: u32| Look {
        clock_restarts: n,
        clock_restarted_keep: Duration::from_secs(600),
        ..Default::default()
    };
    let mut w = Watcher::default();
    assert!(w.round(&look(0), at(0)).is_empty());
    let e = w.round(&look(1), at(1));
    assert_eq!((names(&e), e[0].1), (vec!["clock_restarted"], "error"));
    assert_eq!(e[0].3, json!({"times": 1, "recent": 1, "count": 1}));
    assert!(w.round(&look(1), at(2)).is_empty());
    // Two between two looks: one event for both.
    let e = w.round(&look(3), at(300));
    assert_eq!(e[0].3, json!({"times": 2, "recent": 3, "count": 3}));
    assert!(e[0].2.contains("3 times"), "{}", e[0].2);
    assert!(w.round(&look(3), at(899)).is_empty());
    let p = w.problems();
    assert_eq!((p.len(), &p[0]["recent"]), (1, &json!(3)));
    let e = w.round(&look(3), at(900));
    assert_eq!(
        (e[0].1, &e[0].3),
        ("ok", &json!({"count": 3, "over": true}))
    );
    assert!(w.problems().is_empty());
    // A new one much later counts from 1 again.
    let e = w.round(&look(4), at(5000));
    assert_eq!(e[0].3, json!({"times": 1, "recent": 1, "count": 4}));
}

/// A look at one source with `count` missing so far.
fn missing(count: u64, away: bool) -> Look {
    let m = MissingLook {
        count,
        away,
        rate: 48_000,
        wait_too_short: None,
        own_room: false,
    };
    Look {
        missing: [("STAGE (Mics)".to_owned(), m)].into(),
        sound_missing_clear: Duration::from_secs(60),
        ..Default::default()
    }
}

/// Sound missing from a source that sends is a problem that says whose and how much, its
/// numbers following without another event, until a minute without more. What was missing
/// before the first look (the source's start) is none.
#[test]
fn sound_missing_from_a_source_is_a_problem_until_it_is_calm() {
    let t0 = Instant::now();
    let at = |s: u64| t0 + Duration::from_secs(s);
    let mut w = Watcher::default();
    assert!(w.round(&missing(960, false), at(0)).is_empty());
    // (Seen at this look, told at the next: the source may just have stopped.)
    assert!(w.round(&missing(1440, false), at(1)).is_empty());
    let e = w.round(&missing(1440, false), at(2));
    assert_eq!((names(&e), e[0].1), (vec!["sound_missing"], "warning"));
    assert_eq!(
        e[0].3,
        json!({"source": "STAGE (Mics)", "count": 1440, "new": 480,
               "counts": "samples", "missing_ms": 10.0})
    );
    assert!(e[0].2.contains("STAGE (Mics)") && e[0].2.contains("10.0 ms"));
    assert!(w.round(&missing(1920, false), at(30)).is_empty());
    assert!(w.round(&missing(1920, false), at(31)).is_empty());
    let p = w.problems();
    assert_eq!((p.len(), &p[0]["new"]), (1, &json!(960)));
    assert!(w.round(&missing(1920, false), at(90)).is_empty());
    let e = w.round(&missing(1920, false), at(91));
    assert_eq!((e[0].1, &e[0].3["over"]), ("ok", &json!(true)));
    assert!(w.problems().is_empty());
}

/// Where the wait for the network is set too short, the missing sound says so with both
/// figures; the wait it finds by itself, or a figure that is enough, is no reason. Nor does
/// the end of the problem give one.
#[test]
fn sound_missing_for_a_wait_set_too_short_says_so() {
    let source = |net_ms: f64| NetState {
        net_ms,
        net_learned_ms: 18.0,
        ..by_time("STAGE (Mics)", None)
    };
    let short = |net_ms: f64, wait: NetWait| {
        missing_in(&[source(net_ms)], 48_000, wait)["STAGE (Mics)"].wait_too_short
    };
    assert_eq!(short(5.0, NetWait::Fixed(5_000_000)), Some((5.0, 18.0)));
    assert_eq!(short(5.0, NetWait::Ceiling(5_000_000)), Some((5.0, 18.0)));
    assert_eq!(short(18.0, NetWait::Ceiling(30_000_000)), None);
    assert_eq!(short(5.0, NetWait::Auto), None);
    // A feed whose program fixed its room: that figure, whatever the desk's setting is.
    let feed = NetState {
        room: FeedRoom::Fixed(5),
        ..source(5.0)
    };
    let look = missing_in(&[feed], 48_000, NetWait::Auto)["STAGE (Mics)"].clone();
    assert_eq!(look.wait_too_short, Some((5.0, 18.0)));
    let (text, _) = missing_words("feed clip", &look, 480, false);
    assert!(
        text.contains("The room its program gives this feed is set to 5 ms"),
        "{text}"
    );
    let t0 = Instant::now();
    let at = |s: u64| t0 + Duration::from_secs(s);
    let look = |count: u64| {
        let mut l = missing(count, false);
        for m in l.missing.values_mut() {
            m.wait_too_short = Some((5.0, 18.0));
        }
        l
    };
    let mut w = Watcher::default();
    w.round(&look(0), at(0));
    w.round(&look(480), at(1));
    let e = w.round(&look(480), at(2));
    assert_eq!(names(&e), ["sound_missing"]);
    assert_eq!(
        e[0].3,
        json!({"source": "STAGE (Mics)", "count": 480, "new": 480, "counts": "samples",
               "missing_ms": 10.0, "wait_set_ms": 5.0, "wait_needs_ms": 18.0})
    );
    assert!(
        e[0].2.contains("is set to 5 ms, this source needs 18 ms"),
        "{}",
        e[0].2
    );
    let e = w.round(&look(480), at(62));
    assert_eq!((e[0].1, e[0].3.get("wait_set_ms")), ("ok", None));
}

/// A source that stops, stays away and comes back: what is counted next to its silence is
/// no missing sound.
#[test]
fn a_source_that_stops_has_no_sound_missing() {
    let t0 = Instant::now();
    let mut w = Watcher::default();
    let steps = [
        (0, false),
        // Counted just before it is known to be away, while it is, and as it returns.
        (4800, false),
        (52_800, true),
        (100_800, true),
        (120_000, false),
        (120_000, false),
        (120_000, false),
    ];
    for (i, (count, away)) in steps.into_iter().enumerate() {
        let now = t0 + Duration::from_secs(i as u64);
        let e = w.round(&missing(count, away), now);
        assert!(e.is_empty(), "{i}: {e:?}");
    }
    assert!(w.problems().is_empty());
}

/// A source gone while its missing sound is a problem: that still ends after the calm time.
#[test]
fn the_missing_sound_of_a_source_that_is_gone_is_over_in_its_time() {
    let t0 = Instant::now();
    let at = |s: u64| t0 + Duration::from_secs(s);
    let mut w = Watcher::default();
    w.round(&missing(96, false), at(0));
    w.round(&missing(240, false), at(1));
    let e = w.round(&missing(240, false), at(2));
    assert_eq!(
        (names(&e), &e[0].3["new"]),
        (vec!["sound_missing"], &json!(144))
    );
    let gone = Look {
        sound_missing_clear: Duration::from_secs(60),
        ..Default::default()
    };
    assert!(w.round(&gone, at(3)).is_empty());
    assert_eq!(w.problems().len(), 1);
    assert_eq!(names(&w.round(&gone, at(62))), ["sound_missing"]);
    assert!(w.problems().is_empty());
}

/// What the desk's sources count as missing is looked at by source, a program's own feed
/// under the name it has among them.
#[test]
fn the_missing_sound_is_looked_at_by_source() {
    let source = |name: &str, missing_samples: u64, away: bool| NetState {
        missing_samples,
        away,
        ..by_time(name, None)
    };
    let sources = [
        source("STAGE (Mics)", 480, false),
        source("feed clip", 0, true),
    ];
    let of = missing_in(&sources, 96_000, NetWait::Auto);
    let look = |count: u64, away: bool| MissingLook {
        count,
        away,
        rate: 96_000,
        wait_too_short: None,
        own_room: false,
    };
    assert_eq!(of.len(), 2);
    assert_eq!(of["STAGE (Mics)"], look(480, false));
    assert_eq!(of["feed clip"], look(0, true));
}
