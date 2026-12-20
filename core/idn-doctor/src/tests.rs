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

/// The off-site group: skipped without the Site Manager's status, saying how to give it;
/// with it, a check for each part and the facts.
#[test]
fn off_site_reads_the_site_manager_s_status() {
    let mut opts = Options {
        use_node: false,
        groups: Some(vec![Group::OffSite]),
        ..Options::default()
    };
    let r = run(&opts);
    let c = r.check(ids::OFFSITE_STATUS, None).unwrap();
    assert_eq!(c.status, Status::Skipped);
    assert!(c.fix.is_some());
    // (QUIC off: no probe.)
    opts.site = Some(SiteSource::Status(serde_json::json!({
        "reach": {"quic": false, "public": ["site.example:29206", "10.8.0.1:29206"],
                  "services": {"voice": "yes"}},
        "ddns": null, "tunnel": null
    })));
    let r = run(&opts);
    assert!(r.check(ids::OFFSITE_STATUS, None).is_none());
    assert_eq!(r.check(ids::OFFSITE_PORT, None).unwrap().status, Status::Ok);
    assert_eq!(
        r.check(ids::OFFSITE_DOOR, None).unwrap().status,
        Status::Skipped
    );
    assert_eq!(
        r.check(ids::OFFSITE_SERVICE, Some("voice")).unwrap().status,
        Status::Ok
    );
    let f = r.facts.off_site.unwrap();
    assert_eq!(f.forwarded, ["site.example:29206", "10.8.0.1:29206"]);
    assert_eq!(f.door_answers, None);
    // Not the Site Manager's status at all.
    opts.site = Some(SiteSource::Status(serde_json::json!({"reach": 5})));
    let r = run(&opts);
    assert_eq!(
        r.check(ids::OFFSITE_STATUS, None).unwrap().status,
        Status::Failed
    );
}

/// A media test of all sources whose source list can't be had says why, not "none found".
#[test]
fn a_failed_source_list_is_said_by_the_media_test() {
    // A port nothing listens on: refused at once.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let opts = Options {
        use_node: false,
        groups: Some(vec![Group::Media]),
        test_all: true,
        discovery_server: Some(format!("127.0.0.1:{port}")),
        discovery_time: std::time::Duration::from_secs(2),
        ..Options::default()
    };
    let r = run(&opts);
    let c = r.check(ids::MEDIA_RECEIVE, None).unwrap();
    assert_eq!(c.status, Status::Failed, "{c:?}");
    assert!(
        c.explanation.contains("could not list the sources"),
        "{c:?}"
    );
}
