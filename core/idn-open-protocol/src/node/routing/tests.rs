//! Tests of the route table and route changes.

use super::*;

#[test]
fn table_applies_saves_and_loads() {
    let mut t = RouteTable::default();
    let set = |ch, tx: &str, tx_ch| RouteChange {
        receiver: "Stage".into(),
        ch,
        to: Some((tx.into(), tx_ch)),
    };
    assert!(t.apply(&set(1, "FOH (Desk)", 13)));
    assert!(t.apply(&set(0, "FOH (Desk)", 12)));
    assert!(!t.apply(&set(0, "FOH (Desk)", 12)), "same route: no change");
    assert_eq!(
        t.routes("Stage")
            .iter()
            .map(|r| (r.ch, r.tx_ch))
            .collect::<Vec<_>>(),
        [(0, 12), (1, 13)]
    );
    let dir = idn_common::testing::TempDir::new("routes");
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join("routes.xml");
    t.save(&p).unwrap();
    assert_eq!(RouteTable::load(&p), t);
    // A latency (§A.12): kept with the routes, and for a receiver without any.
    assert!(t.set_latency("Stage", Some(3)));
    assert!(!t.set_latency("Stage", Some(3)), "same latency: no change");
    assert!(t.set_latency("Lobby", Some(20)));
    t.save(&p).unwrap();
    let back = RouteTable::load(&p);
    assert_eq!(back, t);
    assert_eq!(
        (back.latency("Stage"), back.latency("Lobby")),
        (Some(3), Some(20))
    );
    assert_eq!(back.receivers(), ["Lobby", "Stage"]);
    assert!(t.set_latency("Lobby", None));
    assert!(t.set_latency("Stage", None));
    assert_eq!(parse_latency(Some("0")), None);
    assert_eq!(parse_latency(Some("2")), Some(2));
    let clear = RouteChange {
        receiver: "Stage".into(),
        ch: 0,
        to: None,
    };
    assert!(t.apply(&clear));
    assert!(!t.apply(&clear));
    assert!(t.apply(&RouteChange {
        ch: 1,
        ..clear.clone()
    }));
    assert!(
        t.receivers().is_empty(),
        "a receiver without routes is forgotten"
    );
}

#[test]
fn changes_parse_and_refuse_bad_ones() {
    let c = RouteChange {
        receiver: "Stage".into(),
        ch: 3,
        to: Some(("A (B)".into(), 7)),
    };
    assert_eq!(RouteChange::parse(&c.to_element()).unwrap(), c);
    let clear = RouteChange {
        to: None,
        ..c.clone()
    };
    assert_eq!(RouteChange::parse(&clear.to_element()).unwrap(), clear);
    let bad = |xml: &str| RouteChange::parse(&crate::xml::parse(xml).unwrap()).is_err();
    assert!(bad(r#"<route ch="0" tx="A" tx_ch="0"/>"#));
    assert!(bad(r#"<route receiver="R" ch="256" tx="A" tx_ch="0"/>"#));
    assert!(bad(r#"<route receiver="R" ch="0" tx="A"/>"#));
    assert_eq!(
        labels_attr(&["Kick".into(), "Vox, lead".into()]),
        "Kick,Vox  lead"
    );
    assert_eq!(parse_labels(Some("a, b")), ["a", "b"]);
}

/// A route's lane lock goes to the Node as attributes and comes back the same, and its
/// JSON says it in words; a route without one, or with a bad one, has none.
#[test]
fn a_routes_lock_goes_as_attributes_and_reads_in_words() {
    use crate::audio::LaneLock;
    let route = || {
        Element::new("route")
            .with_attr("ch", "0")
            .with_attr("tx", "A (B)")
    };
    let locked = LaneLock {
        through: true,
        fixed_ms: 2.0,
        ppm: 0.0,
        ended: "jump",
        stopped: false,
    };
    assert_eq!(lock_from(&with_lock(route(), &locked)), Some(locked));
    let correcting = LaneLock {
        through: false,
        fixed_ms: 0.0,
        ppm: -23.5,
        ended: "",
        stopped: false,
    };
    let e = with_lock(route(), &correcting);
    assert_eq!(lock_from(&e), Some(correcting));
    assert_eq!(e.attr("lock_ended"), None);
    // A source that stopped: neither, said as "no sound".
    let stopped = LaneLock {
        stopped: true,
        ..correcting
    };
    let s = with_lock(route(), &stopped);
    assert_eq!(lock_from(&s), Some(stopped));
    assert_eq!(route_json(&s)["lock"]["state"], "no sound");
    let j = route_json(&with_lock(route(), &locked));
    assert_eq!(j["lock"]["state"], "locked");
    assert_eq!(
        j["lock"]["detail"],
        "passing through untouched; 2 ms adjusted"
    );
    assert_eq!(j["lock"]["why_stopped"], "a jump in time");
    assert_eq!(route_json(&e)["lock"]["state"], "correcting -24 ppm");
    assert!(route_json(&route())["lock"].is_null());
    assert_eq!(lock_from(&route().with_attr("lock", "yes")), None);
    let nan = route().with_attr("lock", "0").with_attr("lock_ppm", "NaN");
    assert_eq!(lock_from(&nan), None);
}

/// A route's lane cost goes to the Node as one attribute and comes back the same, and
/// its JSON is the desk's lanes' (`LaneCost::json`); a route without one, or with a bad
/// one, has none.
#[test]
fn a_routes_cost_goes_as_an_attribute_and_reads_as_the_desks() {
    use crate::audio::LaneCost;
    let route = || {
        Element::new("route")
            .with_attr("ch", "0")
            .with_attr("tx", "A (B)")
    };
    let cost = LaneCost {
        correcting_ns: 4_000_000,
        correcting_blocks: 400,
        correcting_sound_ns: 2_000_000_000,
        through_ns: 1_000_000,
        through_blocks: 100,
        through_sound_ns: 500_000_000,
        pull_ns: 3_000_000,
        pull_calls: 500,
        pull_sound_ns: 2_500_000_000,
        push_us_per_s: 1500.0,
        pull_us_per_s: 1200.5,
    };
    let e = with_cost(route(), &cost);
    assert_eq!(cost_from(&e), Some(cost));
    let j = route_json(&e);
    assert_eq!(j["cost"], cost.json());
    assert_eq!(j["cost"]["push_ns"], 5_000_000);
    assert_eq!(j["cost"]["pct"], 0.27);
    assert!(route_json(&route())["cost"].is_null());
    for bad in [
        "1,2,3",
        "1,2,3,4,5,6,7,8,9,10,NaN",
        "1,2,3,4,5,6,7,8,-9,10,11",
        "1,2,3,4,5,6,7,8,9,10,-1",
        "1,2,3,4,5,6,7,8,9,1e300,1",
    ] {
        assert_eq!(cost_from(&route().with_attr("cost", bad)), None, "{bad}");
    }
}

#[test]
fn metadata_is_passed_within_its_limits() {
    use std::time::{Duration, Instant};
    let mut l = super::router::MetadataLimit::default();
    let t0 = Instant::now();
    let x = "<idn_talkers><talker name=\"Alice\"/></idn_talkers>";
    for _ in 0..METADATA_PER_SECOND {
        assert!(l.pass(t0, x));
    }
    assert!(
        !l.pass(t0 + Duration::from_millis(500), x),
        "a fifth in the second"
    );
    assert!(
        l.pass(t0 + Duration::from_secs(1), x),
        "a second on: room again"
    );
    let long = format!("<a>{}</a>", "x".repeat(METADATA_MOST));
    assert!(!l.pass(t0 + Duration::from_secs(5), &long), "too long");
    let most = format!("<a>{}</a>", "x".repeat(METADATA_MOST - 7));
    assert_eq!(most.len(), METADATA_MOST);
    assert!(
        l.pass(t0 + Duration::from_secs(5), &most),
        "just long enough"
    );
}

/// Over the rate the latest of each element name is held back, not lost: passed on once
/// the second has room, an older one of its name superseded, oldest name first.
#[test]
fn metadata_over_the_rate_comes_once_there_is_room() {
    use std::time::{Duration, Instant};
    let mut l = super::router::MetadataLimit::default();
    let t0 = Instant::now();
    let tally = "<idn_tally_echo on_program=\"true\"/>";
    for _ in 0..METADATA_PER_SECOND {
        assert!(l.pass(t0, tally));
    }
    let alice = "<idn_talkers><talker name=\"Alice\"/></idn_talkers>";
    let nobody = "<idn_talkers/>";
    let t1 = t0 + Duration::from_millis(300);
    assert!(!l.pass(t1, alice));
    assert!(!l.pass(t1, tally));
    assert!(
        !l.pass(t1, nobody),
        "held: the latest talkers, in place of Alice"
    );
    assert_eq!(l.due(t1), None, "no room yet");
    let t2 = t0 + Duration::from_secs(1);
    // Superseded Alice's place (the oldest name held now: the tally echo).
    assert_eq!(l.due(t2).as_deref(), Some(tally));
    assert_eq!(
        l.due(t2).as_deref(),
        Some(nobody),
        "the last word on who talks"
    );
    assert_eq!(l.due(t2), None);
    // Those count: two more fit in this second, then held again.
    assert!(l.pass(t2, alice));
    assert!(l.pass(t2, alice));
    assert!(!l.pass(t2, alice));
    // One of the name passed meanwhile supersedes what was held.
    let t3 = t2 + Duration::from_secs(1);
    assert!(l.pass(t3, nobody));
    assert_eq!(l.due(t3), None);
}

/// A table whose file can't be read (a folder where it is) isn't changed or saved; once it
/// can be read, it is taken up.
#[test]
fn a_table_that_cant_be_read_is_not_saved_over() {
    use idn_common::code::{Code, code_of};
    let dir = idn_common::testing::TempDir::new("routes-unread");
    let p = dir.join("routes.xml");
    let mut kept = RouteTable::default();
    kept.set_latency("Lobby", Some(20));
    std::fs::create_dir(&p).unwrap();
    let mut t = RouteTable::load(&p);
    assert_eq!(t.read_again(&p).unwrap_err().code, Code::Busy);
    t.set_latency("Stage", Some(3));
    assert_eq!(code_of(&t.save(&p).unwrap_err()), Code::Busy);
    assert!(p.is_dir());
    std::fs::remove_dir(&p).unwrap();
    kept.save(&p).unwrap();
    assert_eq!(t.read_again(&p), Ok(true));
    assert_eq!(t, kept);
    assert_eq!(t.read_again(&p), Ok(false));
    t.save(&p).unwrap();
}

/// A machine's report with displays' sync groups: (name, need, floor held), "" for none.
fn groups_report(groups: &[(&str, &str, &str)]) -> Element {
    let mut r = Element::new("idn_node_report");
    for (name, need, floor) in groups {
        let mut g = Element::new("sync_group").with_attr("name", name);
        if !need.is_empty() {
            g = g.with_attr("need_ms", need);
        }
        if !floor.is_empty() {
            g = g.with_attr("floor_ms", floor);
        }
        r = r.with_child(g);
    }
    r
}

/// (machine, group, the floor it holds, the one it should hold).
type FloorRow = (String, String, Option<u32>, Option<u32>);

fn picture_rows(reports: &[(&str, &Element)]) -> Vec<FloorRow> {
    picture_group_floors(reports.iter().copied())
        .into_iter()
        .map(|p| (p.fingerprint, p.group, p.have, p.want))
        .collect()
}

fn floor_row(fp: &str, group: &str, have: Option<u32>, want: Option<u32>) -> FloorRow {
    (fp.to_owned(), group.to_owned(), have, want)
}

#[test]
fn picture_groups_on_several_machines_share_the_largest_need() {
    let a = groups_report(&[("stage", "42.5", ""), ("wall", "80", "90")]);
    let b = groups_report(&[("stage", "0", "50"), ("lobby", "", "30")]);
    // Its own displays gone, the site's floor still held.
    let c = groups_report(&[("stage", "", "43")]);
    assert_eq!(
        picture_rows(&[("A", &a), ("B", &b), ("C", &c)]),
        [
            floor_row("B", "lobby", Some(30), None),
            floor_row("A", "stage", None, Some(43)),
            floor_row("B", "stage", Some(50), Some(43)),
            floor_row("C", "stage", Some(43), Some(43)),
            floor_row("A", "wall", Some(90), None),
        ]
    );
    // One need left: no floor, for the machine still holding one either.
    assert_eq!(
        picture_rows(&[("A", &groups_report(&[("stage", "42.5", "43")])), ("C", &c)]),
        [
            floor_row("A", "stage", Some(43), None),
            floor_row("C", "stage", Some(43), None),
        ]
    );
}

#[test]
fn picture_groups_odd_reports() {
    // One machine on two connections isn't two: its later report counts.
    let old = groups_report(&[("stage", "90", "")]);
    let new = groups_report(&[("stage", "40", "")]);
    assert_eq!(
        picture_rows(&[("A", &old), ("A", &new)]),
        [floor_row("A", "stage", None, None)]
    );
    // Held to 10 s; what is no number, and a group with no name, left out.
    let far = groups_report(&[("stage", "99999", ""), ("", "5", ""), ("wall", "NaN", "x")]);
    assert_eq!(
        picture_rows(&[("A", &new), ("B", &far)]),
        [
            floor_row("A", "stage", None, Some(10_000)),
            floor_row("B", "stage", None, Some(10_000)),
        ]
    );
    // Nothing needed anywhere: no floor.
    let none = groups_report(&[("stage", "0", "")]);
    assert_eq!(
        picture_rows(&[("A", &none), ("B", &none)]),
        [
            floor_row("A", "stage", None, None),
            floor_row("B", "stage", None, None),
        ]
    );
}
