//! The Node's services and name as values on the link (`node/services`, `node/name`,
//! idn-node.md §N.11.2): what the trust connection's report carries of them, for a Site
//! Manager that reaches this machine on the link alone. Sent when they change, and at
//! least every 10 minutes.

use crate::link::client::{LinkClient, Value};
use idn_open_protocol::xml::Element;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

/// How often the services are looked at.
const LOOK_EVERY: Duration = Duration::from_secs(5);
/// Sent again unchanged after this long.
const FORCE_EVERY: Duration = Duration::from_secs(600);

/// The services value's name.
pub const NAME: &str = "node/services";
/// The name value's name: the machine's name as its report says it (a rename on its
/// panel, by `Handle::set_name` or over the link shows at the Site Manager at once).
pub const NAME_VALUE: &str = "node/name";

/// The services of a Node's report: `[{"id", "title", "state"}]`, the ones with an id.
pub fn of_report(r: &Element) -> serde_json::Value {
    r.children_named("service")
        .filter(|s| s.attr("id").is_some_and(|i| !i.is_empty()))
        .map(|s| {
            serde_json::json!({
                "id": s.attr("id").unwrap_or(""),
                "title": s.attr("title").unwrap_or(""),
                "state": s.attr("state").unwrap_or(""),
            })
        })
        .collect()
}

/// Sends `node`'s services on a thread of its own until the node stops or `stop` is set
/// (new settings). Nothing where no Node holds the machine's services.
pub fn start(node: LinkClient, stop: Arc<AtomicBool>) {
    let _ = std::thread::Builder::new()
        .name("idn-node-services".into())
        .spawn(move || run(node, stop));
}

fn run(node: LinkClient, stop: Arc<AtomicBool>) {
    let sites = node.sites();
    let mut last: Option<((serde_json::Value, String), Instant)> = None;
    let mut first = true;
    loop {
        let wait = if first { Duration::ZERO } else { LOOK_EVERY };
        if crate::link::modules::wait_or_stop(&stop, wait) || node.stopped() {
            return;
        }
        first = false;
        let Some(r) = sites.node_report() else {
            return;
        };
        // (A default name isn't sent: the machine keeps the one it has at the site.)
        let name = r
            .attr("name")
            .filter(|_| r.attr("name_default") != Some("true"));
        let now = (of_report(&r), name.unwrap_or("").to_owned());
        let due = last
            .as_ref()
            .is_none_or(|(v, at)| *v != now || at.elapsed() >= FORCE_EVERY);
        if !due {
            continue;
        }
        let value = |name: &str, value: serde_json::Value| Value {
            name: name.into(),
            value,
            time_ms: 0,
            quality: "good".into(),
        };
        let mut vals = vec![value(NAME, now.0.clone())];
        if !now.1.is_empty() {
            vals.push(value(NAME_VALUE, now.1.clone().into()));
        }
        let sent = node.send_values(&vals);
        match sent {
            Ok(_) => last = Some((now, Instant::now())),
            Err(e) => idn_open_protocol::log::log(&format!("link: the services: {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The report's services as the value carries them: those with an id, each its id,
    /// title and state.
    #[test]
    fn a_reports_services_as_the_value() {
        let svc = |id: &str, title: &str, state: &str| {
            Element::new("service")
                .with_attr("id", id)
                .with_attr("title", title)
                .with_attr("state", state)
                .with_attr("for_s", "12")
        };
        let r = Element::new("idn_node_report")
            .with_child(svc("display", "Display", "running"))
            .with_child(svc("", "No id", "running"))
            .with_child(Element::new("audio"));
        assert_eq!(
            of_report(&r),
            serde_json::json!([{"id": "display", "title": "Display", "state": "running"}])
        );
    }
}
