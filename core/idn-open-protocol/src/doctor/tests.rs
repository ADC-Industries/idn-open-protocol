use super::*;

#[test]
fn media_runs_only_when_a_source_is_named_unless_asked_for() {
    let mut o = Options::default();
    assert!(o.runs(Group::Network) && !o.runs(Group::Media));
    o.test.push("HOST (cam)".into());
    assert!(o.runs(Group::Media));
    o.groups = Some(vec![Group::Clock]);
    assert!(o.runs(Group::Clock) && !o.runs(Group::Media) && !o.runs(Group::Network));
}

#[test]
fn the_report_is_as_bad_as_its_worst_check_skipped_ones_aside() {
    let mut r = Report {
        schema: SCHEMA,
        started_unix_ms: 0,
        duration_ms: 0,
        checks: vec![Check::new(
            Group::Node,
            ids::NODE_RUNNING,
            "IDN Node",
            Status::Skipped,
            "none",
        )],
        facts: Facts::default(),
    };
    assert_eq!(r.status(), Status::Ok);
    r.checks.push(
        Check::new(
            Group::Network,
            ids::NETWORK_INTERFACE,
            "Network interface",
            Status::Warning,
            "wifi",
        )
        .subject("wlan0")
        .fix("use a cable"),
    );
    assert_eq!(
        (r.status(), r.warnings(), r.problems()),
        (Status::Warning, 1, 0)
    );
    assert!(r.check(ids::NETWORK_INTERFACE, Some("wlan0")).is_some());
    assert!(r.check(ids::NETWORK_INTERFACE, Some("eth0")).is_none());
}

#[test]
fn a_report_goes_to_json_and_back() {
    let opts = Options {
        use_node: false,
        groups: Some(vec![
            Group::Network,
            Group::Node,
            Group::Clock,
            Group::Firewall,
        ]),
        ..Options::default()
    };
    let mut groups = Vec::new();
    let mut seen = 0;
    let r = run_with(&opts, |p| match p {
        Progress::Group { group, .. } => groups.push(group),
        Progress::Check(_) => seen += 1,
    });
    assert_eq!(
        groups,
        [Group::Network, Group::Node, Group::Clock, Group::Firewall]
    );
    assert_eq!(seen, r.checks.len());
    // Without the Node, its check and the clock's are skipped.
    assert_eq!(
        r.check(ids::NODE_RUNNING, None).unwrap().status,
        Status::Skipped
    );
    assert_eq!(
        r.check(ids::CLOCK_SITE, None).unwrap().status,
        Status::Skipped
    );
    assert!(r.check(ids::FIREWALL_STATUS, None).is_some());
    let json = serde_json::to_string(&r).unwrap();
    assert!(
        json.contains("\"id\":\"node.running\"") && json.contains("\"status\":\"skipped\""),
        "{json}"
    );
    let back: Report = serde_json::from_str(&json).unwrap();
    assert_eq!(back, r);
}

#[test]
fn a_report_from_another_version_reads() {
    // Fields missing (older) or unknown (newer): defaults, ignored.
    let r: Report = serde_json::from_str(
        r#"{"schema":1,"started_unix_ms":0,"duration_ms":5,"later":true,
            "facts":{"host":"pc","clock":{"state":"slave","jitter_ns":3.0},
                     "node":{"running":true},"media":[{"name":"PC (A)"}]}}"#,
    )
    .unwrap();
    assert!(r.checks.is_empty());
    let clock = r.facts.clock.unwrap();
    assert_eq!((clock.state.as_str(), clock.offset_ns), ("slave", 0.0));
    assert!(r.facts.node.unwrap().running);
    assert_eq!(r.facts.media[0].frames_per_s, 0.0);
    assert!(r.facts.interfaces.is_empty());
}
