use super::*;

/// A version this Site Manager works with (the oldest it takes), another patch of
/// that series, and one too old.
fn ok_version() -> String {
    let (a, b, c) = crate::link::server::compat::MIN_MACHINE;
    format!("{a}.{b}.{c}")
}
fn ok_patch() -> String {
    let (a, b, c) = crate::link::server::compat::MIN_MACHINE;
    format!("{a}.{b}.{}", c + 7)
}
const TOO_OLD: &str = "0.0.1";

fn report(fp: &str, xml: &str) -> NodeReport {
    NodeReport {
        fingerprint: fp.into(),
        report: idn_open_protocol::xml::parse(xml).unwrap().into(),
        age: std::time::Duration::ZERO,
        address: None,
    }
}

fn device(fp: &str, name: &str, online: bool) -> EnrolledDevice {
    EnrolledDevice {
        fingerprint: fp.into(),
        name: name.into(),
        kind: "app".into(),
        revoked: false,
        online,
        relay: false,
    }
}

/// The roll-up: a machine on another version, one with a failed service and a rolled
/// back update and an unlocked clock, one offline, one well; the rollout's counts.
#[test]
fn machines_needing_attention_and_version_mismatch() {
    let own = (ok_version(), "Build abc123 (2026-11-18)".to_owned());
    let reports = vec![
        report(
            "aa",
            &format!(
                r#"<idn_node_report name="BOOTH" version="{TOO_OLD}" build="Build abc123 (2026-11-18)"/>"#
            ),
        ),
        report(
            "bb",
            &format!(
                r#"<idn_node_report name="STAGE" version="{}" build="Build def456 (2026-11-17)">
                     <service id="aes67" title="AES67" state="failed" line="no PTP"/>
                     <service id="listen" state="running"/>
                     <update state="rolled_back" version="0.2.1" error="didn't check in"/>
                     <clock state="slave" locked="false"/>
                     <problems><problem name="site_manager_unreachable" level="warning" text="x"/></problems>
                   </idn_node_report>"#,
                ok_patch()
            ),
        ),
        report(
            "dd",
            &format!(
                r#"<idn_node_report name="FOH" version="{}" build="Build abc123"><clock state="master"/></idn_node_report>"#,
                ok_version()
            ),
        ),
    ];
    let devices = vec![
        device("aa", "BOOTH", true),
        device("bb", "STAGE", true),
        device("cc", "LOBBY", false),
        device("dd", "FOH", true),
    ];
    let job = json!({"version": "0.2.1", "state": "rolling", "first": "bb",
                         "waiting": ["aa", "dd"],
                         "sent": [{"fingerprint": "bb", "ok": true}, {"fingerprint": "cc", "ok": false, "error": "offline"}]});
    let none = LinkSides::new();
    let v = rollup(&devices, &reports, &none, &own, &job);
    let att = v["attention"].as_array().unwrap();
    let names = |fp: &str| -> Vec<String> {
        att.iter()
            .find(|m| m["fingerprint"] == fp)
            .map(|m| {
                m["problems"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|p| p["problem"].as_str().unwrap().to_owned())
                    .collect()
            })
            .unwrap_or_default()
    };
    assert_eq!(names("aa"), ["version_mismatch"]);
    assert_eq!(
        names("bb"),
        [
            "service_failed",
            "update_rolled_back",
            "clock_unlocked",
            "site_manager_unreachable"
        ]
    );
    assert_eq!(names("cc"), ["offline"]);
    assert!(names("dd").is_empty(), "a version it works with");
    assert_eq!(v["versions"]["mismatched"][0]["fingerprint"], "aa");
    assert_eq!(v["versions"]["mismatched"].as_array().unwrap().len(), 1);
    assert_eq!(v["rollout"]["sent"], 2);
    assert_eq!(v["rollout"]["ok"], 1);
    assert_eq!(v["rollout"]["failed"], 1);
    assert_eq!(v["rollout"]["waiting"], 2);
    // No rollout: none.
    assert!(rollup(&devices, &reports, &none, &own, &Value::Null)["rollout"].is_null());
}

/// What the link knows of a machine connected there.
fn on_link(version: &str, update: Option<Value>) -> LinkSide {
    LinkSide {
        online: true,
        version: version.into(),
        values: update
            .map(|u| {
                std::collections::BTreeMap::from([(
                    crate::updates::UPDATE_VALUE.to_owned(),
                    json!({"value": u, "time_ms": 1, "quality": "good"}),
                )])
            })
            .unwrap_or_default(),
        ..Default::default()
    }
}

/// A machine connected on the link without a report yet (right after a token join)
/// isn't offline; one neither reporting nor connected is.
#[test]
fn a_machine_on_the_link_is_not_offline() {
    use crate::machines::Linked;
    use std::sync::Arc;
    let own = (ok_version(), "Build abc123".to_owned());
    let devices = vec![device("ee", "JOINED", false), device("ff", "GONE", false)];
    let linked = Linked::default();
    let offline = |linked: &Linked| -> Vec<String> {
        rollup(&devices, &[], &linked.now(), &own, &Value::Null)["attention"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["fingerprint"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(offline(&linked), ["ee", "ff"]);
    linked.set(Arc::new(|| {
        LinkSides::from([("ee".to_owned(), on_link(&ok_version(), None))])
    }));
    assert_eq!(offline(&linked), ["ff"]);
}

/// One roll-up for both kinds: a machine on another version with an update rolled
/// back has the same problems whether its Node reports on the trust connection or on
/// the link; a machine on both is judged once, by its report.
#[test]
fn the_same_rollup_for_the_trust_connection_and_the_link() {
    let own = (ok_version(), "Build abc123".to_owned());
    let devices = vec![
        device("tt", "TRUST", true),
        device("ll", "LINK", false),
        device("bb", "BOTH", true),
    ];
    let reports = vec![
        report(
            "tt",
            &format!(
                r#"<idn_node_report name="TRUST" version="{TOO_OLD}">
                     <update state="rolled_back" version="0.2.0" error="didn't check in"/>
                   </idn_node_report>"#
            ),
        ),
        report(
            "bb",
            &format!(r#"<idn_node_report name="BOTH" version="{}"/>"#, ok_patch()),
        ),
    ];
    let rolled = json!({"state": "rolled_back", "version": "0.2.0", "error": "didn't check in"});
    let linked = LinkSides::from([
        ("ll".to_owned(), on_link(TOO_OLD, Some(rolled))),
        // On both: its link says an older version, its report (newer) is what counts.
        ("bb".to_owned(), on_link(TOO_OLD, None)),
    ]);
    let v = rollup(&devices, &reports, &linked, &own, &Value::Null);
    let of = |fp: &str| -> Vec<(String, String)> {
        v["attention"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["fingerprint"] == fp)
            .flat_map(|m| m["problems"].as_array().unwrap().clone())
            .map(|p| {
                (
                    p["problem"].as_str().unwrap().to_owned(),
                    p["level"].as_str().unwrap().to_owned(),
                )
            })
            .collect()
    };
    let want = [
        ("version_mismatch".to_owned(), "warning".to_owned()),
        ("update_rolled_back".to_owned(), "error".to_owned()),
    ];
    assert_eq!(of("tt"), want);
    assert_eq!(of("ll"), want);
    assert!(of("bb").is_empty(), "{v}");
    let mismatched: Vec<&str> = v["versions"]["mismatched"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["fingerprint"].as_str().unwrap())
        .collect();
    assert_eq!(mismatched, ["tt", "ll"]);
}

/// A machine whose link to the Site Manager counts as slow has `site_link_slow`, with
/// the reasons, however it reports; one whose link doesn't, or that is offline, hasn't.
#[test]
fn a_slow_site_link_needs_attention() {
    let own = (ok_version(), "Build abc123".to_owned());
    let slow = |reasons: Value| LinkSide {
        record: json!({"online": {"bandwidth": {"slow": reasons}}}),
        ..on_link(&ok_version(), None)
    };
    let devices = vec![
        device("ss", "SLOW", false),
        device("ff", "FINE", false),
        device("rr", "REPORTS", true),
    ];
    let reports = vec![report(
        "rr",
        &format!(
            r#"<idn_node_report name="REPORTS" version="{}"/>"#,
            ok_patch()
        ),
    )];
    let linked = LinkSides::from([
        ("ss".to_owned(), slow(json!(["rtt", "test_up"]))),
        ("ff".to_owned(), slow(json!([]))),
        ("rr".to_owned(), slow(json!(["loss"]))),
    ]);
    let v = rollup(&devices, &reports, &linked, &own, &Value::Null);
    let of = |fp: &str| -> Vec<Value> {
        v["attention"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["fingerprint"] == fp)
            .flat_map(|m| m["problems"].as_array().unwrap().clone())
            .collect()
    };
    let s = of("ss");
    assert_eq!(s.len(), 1, "{s:?}");
    assert_eq!(s[0]["problem"], "site_link_slow");
    assert_eq!(s[0]["level"], "warning");
    assert_eq!(s[0]["reasons"], json!(["rtt", "test_up"]));
    assert!(of("ff").is_empty());
    assert_eq!(
        of("rr")[0]["problem"],
        "site_link_slow",
        "with a report too"
    );
    let mut gone = slow(json!(["rtt"]));
    gone.online = false;
    assert_eq!(
        site_link_problem("SLOW", &gone),
        None,
        "offline: no link to judge"
    );
}

/// Services that crashed lately, each by itself with how often, and the faults its programs
/// report, counted; a service that only restarted, and no faults, are nothing.
#[test]
fn crashes_and_programs_faults_need_attention() {
    let own = (ok_version(), "Build abc123".to_owned());
    let problems = |inside: &str| {
        let xml = format!(
            r#"<idn_node_report name="FOH" version="{}">{inside}</idn_node_report>"#,
            ok_version()
        );
        machine_problems("FOH", &report("aa", &xml), &own)
    };
    let p = problems(
        r#"<service id="mixer" title="IDN Mixer" state="running" restarts_in_window="3"
             crashes_in_window="2" window_s="3600" last_exit="signal 11"/>
           <service id="listen" state="running" crashes_in_window="1" window_s="600"/>
           <service id="x32" state="running" restarts_in_window="9" crashes_in_window="0"
             window_s="3600"/>
           <faults errors="1" warnings="2"/>"#,
    );
    let names: Vec<_> = p.iter().map(|p| p["problem"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        ["service_crashed", "service_crashed", "program_faults"]
    );
    assert_eq!(p[0]["service"], "mixer");
    assert_eq!(p[0]["crashes"], 2);
    assert_eq!(p[0]["last_exit"], "signal 11");
    assert_eq!(
        p[0]["text"],
        "FOH: IDN Mixer crashed 2 times in the last 60 min"
    );
    assert_eq!(p[1]["text"], "FOH: listen crashed once in the last 10 min");
    assert_eq!(p[2]["level"], "error");
    assert_eq!(
        p[2]["text"],
        "FOH: its programs report 1 error and 2 warnings"
    );
    let p = problems(r#"<faults errors="0" warnings="1"/>"#);
    assert_eq!(p[0]["level"], "warning");
    assert!(problems(r#"<faults errors="0" warnings="0"/>"#).is_empty());
}
