//! One machine view (idn-site-manager.md §SM.7): every machine of the site, however it
//! reaches the Site Manager — the trust connection on the LAN (its Node's report,
//! idn-node.md §N.11.2), the link (its record, its `health/` and `node/…` values,
//! idn-node.md §N.47.1), or both — joined by its fingerprint. What the link knows comes
//! in as [`LinkSides`]; the list itself is `status::machine_list`, the same for
//! `GET /api/v1/machines`, the status's `machines` and `GET /api/machines`.

use idn_open_protocol::xml::Element;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

/// What the link knows of one machine.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LinkSide {
    /// Its record (`fingerprint`, `name`, `topic`, `tags`, `version`, `carrier`,
    /// `enrolled_ms`, `last_seen_ms`, `revoked`, `left`, and `online`: how it is connected
    /// on the link now, null when it isn't).
    pub record: Value,
    /// Connected on the link now.
    pub online: bool,
    /// Its IDN version as its hello said ("": none yet).
    pub version: String,
    /// Whether that version works with this Site Manager (`{"status", "machine",
    /// "engine", "min", "max", "reason"?}`, idn-site-manager-sidecar.md §SC.3.5).
    pub compat: Value,
    /// Its latest `health/` and `node/…` values, by name as a topic's levels
    /// (idn-site-manager.md §SM.6.6): `{"value", "time_ms", "quality"}`.
    pub values: BTreeMap<String, Value>,
    /// The `to/` items the Site Manager keeps for it until its link is back (the queue of
    /// `POST /api/machines/{fp}/to`, idn-site-manager.md §SM.6.4).
    pub down_waiting: usize,
}

/// What the link knows of each machine with a record there, by fingerprint.
pub type LinkSides = BTreeMap<String, LinkSide>;

/// Where the link's side of the machines is asked for: the link component's, once it runs
/// beside the API (none: no machine is on the link).
#[derive(Clone, Default)]
pub(crate) struct Linked(Arc<RwLock<Option<LinkedNow>>>);

/// The link's side of the machines now.
pub(crate) type LinkedNow = Arc<dyn Fn() -> LinkSides + Send + Sync>;

impl Linked {
    /// Where the link's side is asked for from now on.
    pub(crate) fn set(&self, f: LinkedNow) {
        *self.0.write().unwrap_or_else(|e| e.into_inner()) = Some(f);
    }

    /// The link's side of the machines now.
    pub(crate) fn now(&self) -> LinkSides {
        let f = self.0.read().unwrap_or_else(|e| e.into_inner()).clone();
        f.map(|f| f()).unwrap_or_default()
    }
}

/// A machine revoked by fingerprint, as `(fingerprint, by)`: `Ok(false)` for no such
/// machine. The link component's (`SiteManager::revoke_machine`) when it runs.
pub(crate) type Revoker = Arc<dyn Fn(&str, &str) -> std::io::Result<bool> + Send + Sync>;

/// A machine revoked on the site authority alone (no link component): the one rule the
/// link's revoke follows too (§SM.4.5). A machine the site CA ever enrolled (one that
/// left the site with its certificates withdrawn included), else no such machine
/// (`Ok(false)`): its certificate revoked if it holds one, and its fingerprint denied, so
/// no join by passphrase, code, approval or token lets it back in. The site CA's lists
/// are sent to the store's copy of the folder (`dir`) at once: a container replaced within
/// the sync must not trust it.
pub(crate) fn revoke_on_authority(
    a: &idn_open_protocol::trust::Authority,
    dir: &std::path::Path,
    fp: &str,
) -> std::io::Result<bool> {
    let known = a.devices().iter().any(|d| d.fingerprint == fp) || a.ever_enrolled(fp);
    if !known {
        return Ok(false);
    }
    match a.revoke(fp) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    a.deny_fingerprints(&[fp.to_owned()])?;
    crate::files::changed(dir);
    Ok(true)
}

/// The `health/` values a Node's report carries (idn-node.md §N.11.2:
/// `<health><value name value time_ms/>…</health>`, `value` JSON), by name as a topic's
/// levels, as the link's are kept.
pub(crate) fn report_values(report: &Element) -> BTreeMap<String, Value> {
    report
        .child("health")
        .into_iter()
        .flat_map(|h| h.children_named("value"))
        .filter_map(|v| {
            let name = crate::link::server::point_topic(v.attr("name")?)?;
            let value = v
                .attr("value")
                .and_then(|t| serde_json::from_str::<Value>(t).ok())
                .unwrap_or(Value::Null);
            let time_ms = v
                .attr("time_ms")
                .and_then(|t| t.parse::<i64>().ok())
                .unwrap_or(0);
            Some((
                name,
                json!({ "value": value, "time_ms": time_ms, "quality": "good" }),
            ))
        })
        .collect()
}

/// A machine's values from both ways it reports: its Node's report's and the link's, the
/// newer of each name (the link's when they are as old).
pub(crate) fn values_of(
    report: Option<&Element>,
    link: Option<&LinkSide>,
) -> BTreeMap<String, Value> {
    let mut out = report.map(report_values).unwrap_or_default();
    for (k, v) in link.map(|l| &l.values).into_iter().flatten() {
        let older = |x: &Value| x["time_ms"].as_i64().unwrap_or(0);
        match out.get(k) {
            Some(had) if older(had) > older(v) => {}
            _ => {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    out
}

/// The values of `values` under `prefix/`.
pub(crate) fn under(values: &BTreeMap<String, Value>, prefix: &str) -> BTreeMap<String, Value> {
    let p = format!("{prefix}/");
    values
        .iter()
        .filter(|(k, _)| k.starts_with(&p))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// How a machine is connected now: `trust` (the LAN trust connection), `link`.
pub(crate) fn connections(trust: bool, link: Option<&LinkSide>) -> Vec<String> {
    let mut out = Vec::new();
    if trust {
        out.push("trust".to_owned());
    }
    if link.is_some_and(|l| l.online) {
        out.push("link".to_owned());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A report's health values, and the newer of a name when the link has it too.
    #[test]
    fn health_values_from_the_report_and_the_link() {
        let r = idn_open_protocol::xml::parse(
            r#"<idn_node_report name="FOH"><health>
                 <value name="health/cpu_percent" value="12.5" time_ms="2000"/>
                 <value name="health/volume/C/free_bytes" value="1000" time_ms="1000"/>
                 <value name="health/process/a+b" value="true" time_ms="1000"/>
               </health></idn_node_report>"#,
        )
        .unwrap();
        let link = LinkSide {
            online: true,
            values: BTreeMap::from([
                (
                    "health/cpu_percent".to_owned(),
                    json!({"value": 40.0, "time_ms": 1000, "quality": "good"}),
                ),
                (
                    "health/volume/C/free_bytes".to_owned(),
                    json!({"value": 900, "time_ms": 3000, "quality": "good"}),
                ),
                (
                    "node/update".to_owned(),
                    json!({"value": {"state": "done"}, "time_ms": 3000, "quality": "good"}),
                ),
            ]),
            ..Default::default()
        };
        let v = values_of(Some(&r), Some(&link));
        assert_eq!(
            v["health/cpu_percent"]["value"], 12.5,
            "the report's is newer"
        );
        assert_eq!(
            v["health/volume/C/free_bytes"]["value"], 900,
            "the link's is newer"
        );
        // A name's levels as the link keeps them (§SM.6.6).
        assert_eq!(v["health/process/a%2Bb"]["value"], true);
        let h = under(&v, "health");
        assert_eq!(h.len(), 3);
        assert_eq!(under(&v, "node").len(), 1);
        // Only the report: its own.
        assert_eq!(values_of(Some(&r), None).len(), 3);
        assert_eq!(connections(true, Some(&link)), ["trust", "link"]);
        assert_eq!(connections(false, None), Vec::<String>::new());
    }
}
