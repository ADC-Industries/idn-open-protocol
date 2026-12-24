//! The Site Manager told how this machine's part of the cloud backup does as a try begins and
//! as it ends ([`idn_cloud::LINK_CLOUD_TOLD`]), not only when it asks, minutes apart.

use crate::cloud::CloudCopy;
use crate::link::client::LinkClient;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// How often the copies are looked at here: news goes at most this often.
const LOOK: Duration = Duration::from_secs(2);
/// How long the Site Manager's answer is waited for.
const ANSWER: Duration = Duration::from_secs(10);

/// What is news in a report ([`CloudCopy::told_site`]): not how far a copy is, which changes
/// all the while it runs, nor when the location last worked.
fn news(report: &Value) -> Value {
    const OF_JOB: [&str; 9] = [
        "name",
        "folder",
        "running",
        "held",
        "last_ok",
        "last_error",
        "failed_at",
        "retry_at",
        "warning",
    ];
    let jobs = report["backup"]["jobs"].as_array().into_iter().flatten();
    let jobs: Vec<Value> = jobs
        .map(|j| OF_JOB.iter().map(|k| j[*k].clone()).collect())
        .collect();
    let h = &report["health"];
    json!([
        report["backup"]["location"],
        jobs,
        h["state"],
        h["next_retry"],
        h["error"]
    ])
}

/// The copies of `cloud` looked at every [`LOOK`] until `stop`, and the Site Manager told what
/// is new; tried again while the link is down.
pub(super) fn watch(node: LinkClient, cloud: Arc<CloudCopy>, stop: Arc<AtomicBool>) {
    let begun = std::thread::Builder::new()
        .name("idn-cloud-told".into())
        .spawn(move || {
            let mut said = Value::Null;
            while !stop.load(Ordering::Relaxed) && !node.stopped() {
                if let Some(report) = cloud.told_site() {
                    let new = news(&report);
                    let kind = idn_cloud::LINK_CLOUD_TOLD;
                    if new != said
                        && node
                            .request(kind, report.to_string().into_bytes(), ANSWER)
                            .is_ok()
                    {
                        said = new;
                    }
                }
                if crate::link::modules::wait_or_stop(&stop, LOOK) {
                    return;
                }
            }
        });
    if let Err(e) = begun {
        // (The Site Manager still asks.)
        idn_open_protocol::log::log(&format!("cloud backup: its news isn't told: {e}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_try_that_begins_or_ends_is_news_and_its_progress_is_not() {
        let report = |job: Value, next: Value| {
            json!({"backup": {"location": "loc-a", "machine": "box", "jobs": [job]},
                "health": {"state": "failing", "next_retry": next, "error": "gone",
                    "last_ok": 5}})
        };
        let waits = json!({"name": "library", "running": false, "failed_at": 7,
            "retry_at": 90, "bytes": 0});
        let runs = json!({"name": "library", "running": true, "failed_at": 7,
            "retry_at": 0, "bytes": 0});
        let mut further = runs.clone();
        further["bytes"] = json!(4096);
        let waiting = news(&report(waits.clone(), json!(90)));
        let running = news(&report(runs, Value::Null));
        assert_ne!(waiting, running);
        assert_eq!(running, news(&report(further, Value::Null)));
        // The location's next try alone is news too.
        assert_ne!(waiting, news(&report(waits, Value::Null)));
    }
}
