//! What needs attention on the site (idn-site-manager.md §SM.7.4): one roll-up of every machine's
//! problems, whichever way it reports — from its Node's report on the trust connection, or
//! from the link (its version and its `node/update` value) — offline, a failed service, an
//! update failed or rolled back, a version this Site Manager doesn't work with (its
//! compatibility rule, `link::server::compat`: the same as the machine record's), the site clock
//! not locked, and what the Node itself says is wrong — with the staged rollout's counts.
//! In `GET /api/v1/status` (`attention`, `versions`, `rollout`) and each machine's
//! `attention` in the machine list (status.rs); a problem starting or ending is a typed
//! event (watch.rs).

use crate::machines::{LinkSide, LinkSides};
use idn_authority::{EnrolledDevice, NodeReport};
use idn_web::problems::problem;
use serde_json::{Value, json};

/// This Site Manager's version and build, as the machines' are compared with.
pub(crate) fn own_version() -> (String, String) {
    (
        env!("CARGO_PKG_VERSION").to_owned(),
        idn_open_protocol::build_line(),
    )
}

/// A machine's version as a problem (`version_mismatch`) when this Site Manager doesn't
/// work with it: too old, too new or no version of the form major.minor.patch, as the
/// machine record's `compat` says (`link::server::compat`). Another patch of a series it
/// works with, or another build, is none: the record says `ok` and so does this.
fn version_problem(
    machine: &str,
    version: &str,
    build: &str,
    own: &(String, String),
) -> Option<Value> {
    if version.is_empty() {
        return None;
    }
    let compat = crate::link::server::compat_json(version);
    if compat["status"] == "ok" {
        return None;
    }
    Some(problem(
        "version_mismatch",
        "warning",
        &format!(
            "{machine}: {}",
            compat["reason"]
                .as_str()
                .unwrap_or("a version this Site Manager doesn't work with")
        ),
        json!({"version": version, "build": build, "compat": compat["status"],
               "site_manager": {"version": own.0, "build": own.1}}),
    ))
}

/// An update that failed (`failed`) or was put back (`rolled_back`) as a problem; none
/// for any other state.
fn update_problem(machine: &str, state: &str, version: &str, why: &str) -> Option<Value> {
    let (p, words) = match state {
        "failed" => ("update_failed", "the update to"),
        "rolled_back" => ("update_rolled_back", "rolled back the update to"),
        _ => return None,
    };
    Some(problem(
        p,
        "error",
        &format!(
            "{machine}: {words} {version}{}",
            if why.is_empty() {
                String::new()
            } else {
                format!(": {why}")
            }
        ),
        json!({"version": version, "error": why}),
    ))
}

/// One machine's problems from the link alone (connected there, no report on the trust
/// connection): a version this Site Manager doesn't work with (its hello's), and its
/// update as its `node/update` value says.
pub(crate) fn link_problems(machine: &str, l: &LinkSide, own: &(String, String)) -> Vec<Value> {
    let mut out = Vec::new();
    out.extend(version_problem(machine, &l.version, "", own));
    if let Some(u) = l.values.get(crate::updates::UPDATE_VALUE) {
        let u = &u["value"];
        let s = |k: &str| u[k].as_str().unwrap_or("");
        out.extend(update_problem(
            machine,
            s("state"),
            s("version"),
            s("error"),
        ));
    }
    out
}

/// A machine's link to the Site Manager as a problem (`site_link_slow`) while it counts as
/// slow (idn-link.md §L.4.9: its `online.bandwidth.slow`), with the reasons.
pub(crate) fn site_link_problem(machine: &str, l: &LinkSide) -> Option<Value> {
    if !l.online {
        return None;
    }
    let reasons = l.record["online"]["bandwidth"]["slow"]
        .as_array()
        .filter(|r| !r.is_empty())?;
    Some(problem(
        "site_link_slow",
        "warning",
        &format!("{machine}: the link to the Site Manager is slow"),
        json!({"reasons": reasons}),
    ))
}

/// One machine's problems from its report (none: it isn't reporting, see `offline`).
pub(crate) fn machine_problems(r: &NodeReport, own: &(String, String)) -> Vec<Value> {
    let e = &r.report;
    let machine = e.attr("name").unwrap_or("");
    let mut out = Vec::new();
    // A version this Site Manager doesn't work with.
    out.extend(version_problem(
        machine,
        e.attr("version").unwrap_or(""),
        e.attr("build").unwrap_or(""),
        own,
    ));
    // Services that failed (§N.14.4: it said it can't run here and isn't started again).
    for s in e
        .children_named("service")
        .filter(|s| s.attr("state") == Some("failed"))
    {
        let id = s.attr("id").unwrap_or("");
        out.push(problem(
            "service_failed",
            "error",
            &format!(
                "{machine}: {} failed{}",
                s.attr("title").filter(|t| !t.is_empty()).unwrap_or(id),
                s.attr("line").map(|l| format!(": {l}")).unwrap_or_default()
            ),
            json!({"service": id, "line": s.attr("line")}),
        ));
    }
    // An update that failed or was put back (idn-site-manager.md §SM.9).
    if let Some(u) = e.child("update") {
        out.extend(update_problem(
            machine,
            u.attr("state").unwrap_or(""),
            u.attr("version").unwrap_or(""),
            u.attr("error").unwrap_or(""),
        ));
    }
    // The site clock running and not locked.
    if let Some(c) = e.child("clock")
        && !matches!(
            c.attr("state"),
            Some("off" | "error" | "machine" | "master") | None
        )
        && c.attr("locked") != Some("true")
    {
        out.push(problem(
            "clock_unlocked",
            "warning",
            &format!("{machine}: the site clock isn't locked"),
            json!({"state": c.attr("state")}),
        ));
    }
    // What the Node says itself (§N.41.3).
    for p in e
        .child("problems")
        .into_iter()
        .flat_map(|p| p.children_named("problem"))
    {
        let name = p.attr("name").unwrap_or("");
        if name.is_empty() || out.iter().any(|o| o["problem"] == name) {
            continue;
        }
        out.push(problem(
            name,
            p.attr("level").unwrap_or("warning"),
            &format!("{machine}: {}", p.attr("text").unwrap_or(name)),
            json!({}),
        ));
    }
    out
}

/// The roll-up: each machine with problems (`{"fingerprint", "machine", "problems"}`),
/// the version check (`versions`) and the rollout's counts (`rollout`, from the updates'
/// state `job`). `linked`: what the link knows of the machines (one connected there is
/// never `offline`). The same for every machine, however it is connected: its report's
/// problems when its Node reports on the trust connection, else the link's.
pub(crate) fn rollup(
    devices: &[EnrolledDevice],
    reports: &[NodeReport],
    linked: &LinkSides,
    own: &(String, String),
    job: &Value,
) -> Value {
    let mut attention = Vec::new();
    let mut mismatched = Vec::new();
    for d in devices.iter().filter(|d| !d.revoked) {
        let r = reports.iter().find(|r| r.fingerprint == d.fingerprint);
        let record = linked.get(&d.fingerprint);
        let link = record.filter(|l| l.online);
        // The machine list's name (one rule, `crate::machines::name_now`): offline, its
        // link record's rather than the one it was enrolled by.
        let machine = crate::machines::name_now(
            r.and_then(|r| r.report.attr("name")),
            record.and_then(|l| l.record["name"].as_str()),
            &d.name,
        )
        .to_owned();
        let mut problems = match (r, link) {
            (Some(r), _) => machine_problems(r, own),
            // A machine connected on the link (a token join, or its LAN gone) reports
            // there: its version and its update.
            (None, Some(l)) => link_problems(&machine, l, own),
            // A device that isn't a machine with a Node (an app enrolled by itself) has no
            // report: offline only when it isn't connected either.
            (None, None) if d.online => continue,
            (None, None) => vec![problem(
                "offline",
                "error",
                &format!("{machine} isn't reporting to the Site Manager"),
                json!({}),
            )],
        };
        // Its link to the Site Manager slow, however it reports.
        if let Some(l) = link {
            problems.extend(site_link_problem(&machine, l));
        }
        if let Some(p) = problems.iter().find(|p| p["problem"] == "version_mismatch") {
            mismatched.push(json!({
                "fingerprint": d.fingerprint, "machine": machine,
                "version": p["version"], "build": p["build"],
            }));
        }
        if !problems.is_empty() {
            attention.push(json!({
                "fingerprint": d.fingerprint,
                "machine": machine,
                "problems": problems,
            }));
        }
    }
    // A staged rollout's counts: sent, taken, refused, still to go.
    let rollout = job.as_object().map(|_| {
        let sent = job["sent"].as_array().map_or(&[][..], Vec::as_slice);
        let ok = sent.iter().filter(|s| s["ok"] == true).count();
        json!({
            "version": job["version"],
            "state": job["state"],
            "sent": sent.len(),
            "ok": ok,
            "failed": sent.len() - ok,
            "waiting": job["waiting"].as_array().map_or(0, Vec::len)
                + job["first"].as_str().is_some_and(|f| !sent.iter().any(|s| s["fingerprint"] == f)) as usize,
        })
    });
    json!({
        "attention": attention,
        "versions": {
            "site_manager": own.0,
            "build": own.1,
            "mismatched": mismatched,
        },
        "rollout": rollout,
    })
}

#[cfg(test)]
mod tests {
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
            report: idn_open_protocol::xml::parse(xml).unwrap(),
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
        let rolled =
            json!({"state": "rolled_back", "version": "0.2.0", "error": "didn't check in"});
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
}
