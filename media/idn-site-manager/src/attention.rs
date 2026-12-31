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
use crate::watch::clock_unlocked;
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

/// The limits a machine is over (what one machine may take of the Site Manager), each as a
/// problem of its own name.
fn limit_problems<'a>(machine: &'a str, l: &'a LinkSide) -> impl Iterator<Item = Value> + 'a {
    l.over_limits.iter().map(move |event| {
        let text = crate::link::server::limit_text(event);
        problem(event, "warning", &format!("{machine}: {text}"), json!({}))
    })
}

/// The problems of `machine` from its report (none: it isn't reporting, see `offline`).
pub(crate) fn machine_problems(
    machine: &str,
    r: &NodeReport,
    own: &(String, String),
) -> Vec<Value> {
    let e = &r.report;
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
    // Services that crashed lately (§N.14.4): they run again, or are about to.
    for s in e.children_named("service") {
        let n = |k: &str| s.attr(k).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
        let crashes = n("crashes_in_window");
        if crashes == 0 {
            continue;
        }
        let id = s.attr("id").unwrap_or("");
        let times = match crashes {
            1 => "once".to_owned(),
            n => format!("{n} times"),
        };
        out.push(problem(
            "service_crashed",
            "warning",
            &format!(
                "{machine}: {} crashed {times} in the last {} min",
                s.attr("title").filter(|t| !t.is_empty()).unwrap_or(id),
                n("window_s").div_ceil(60)
            ),
            json!({"service": id, "crashes": crashes, "restarts": n("restarts_in_window"),
                   "window_s": n("window_s"), "last_exit": s.attr("last_exit")}),
        ));
    }
    // What its programs say is wrong now (§N.41.3), counted: each is in the Node's own
    // `faults`.
    if let Some(f) = e.child("faults") {
        let n = |k: &str| f.attr(k).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
        let (errors, warnings) = (n("errors"), n("warnings"));
        if errors + warnings > 0 {
            let words = |n: u64, one: &str| match n {
                1 => format!("1 {one}"),
                n => format!("{n} {one}s"),
            };
            out.push(problem(
                "program_faults",
                if errors > 0 { "error" } else { "warning" },
                &format!(
                    "{machine}: its programs report {} and {}",
                    words(errors, "error"),
                    words(warnings, "warning")
                ),
                json!({"errors": errors, "warnings": warnings}),
            ));
        }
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
        && clock_unlocked(c)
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
            r.and_then(|r| crate::machines::reported_name(&r.report)),
            record.and_then(|l| l.record["name"].as_str()),
            &d.name,
        )
        .to_owned();
        let mut problems = match (r, link) {
            (Some(r), _) => machine_problems(&machine, r, own),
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
            problems.extend(limit_problems(&machine, l));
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
mod tests;
