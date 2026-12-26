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
    /// The limits it is over now, by their problems' names (`requests_limit`, `audit_limit`,
    /// `values_limit`, `files_limit`).
    pub over_limits: Vec<&'static str>,
}

/// What the link knows of each machine with a record there, by fingerprint.
pub type LinkSides = BTreeMap<String, LinkSide>;

/// The tags of the machines on the LAN only that were given some (no link record to keep
/// them on, idn-site-manager.md §SM.4.5), by fingerprint.
pub type LanTags = BTreeMap<String, BTreeMap<String, String>>;

/// The tags of each machine on the LAN only (the link's table `lan_tags`), from the
/// site's store; none when it can't be read (said, after `log_name` when there is one).
pub(crate) fn lan_tags(store: &idn_store::Store, log_name: Option<&str>) -> LanTags {
    let mut out = LanTags::new();
    let read = store.read(|r| {
        r.scan(crate::link::server::LAN_TAGS, .., false, |fp, b| {
            if let Ok(t) = serde_json::from_slice::<BTreeMap<String, String>>(&b) {
                out.insert(fp, t);
            }
            Ok(true)
        })
    });
    if let Err(e) = read {
        crate::link::server::log_as(
            log_name,
            &format!("site manager: the LAN machines' tags: {e}"),
        );
    }
    out
}

/// The name a Node's report gives its machine, when it was set on purpose: `None` for the
/// host name a Node goes by for want of one (`name_default`), which never takes the place
/// of the name the machine has here.
pub(crate) fn reported_name(report: &Element) -> Option<&str> {
    report
        .attr("name")
        .filter(|n| !n.is_empty() && report.attr("name_default") != Some("true"))
}

/// A machine's name now, the one rule every list and event about a machine names it by
/// (§SM.7): its Node's as its last report says (a rename on its panel shows there first;
/// [`reported_name`]), else its link record's (its last hello's, or its last report's: the record follows a
/// rename, `SiteManager::follow_name`), else as enrolled. Empty ones are passed over. (One machine's events said "machine r" and "R".)
pub(crate) fn name_now<'a>(
    report: Option<&'a str>,
    record: Option<&'a str>,
    enrolled: &'a str,
) -> &'a str {
    report
        .filter(|n| !n.is_empty())
        .or(record.filter(|n| !n.is_empty()))
        .unwrap_or(enrolled)
}

/// [`name_now`] of the machine `fp`, looked up on the site authority `a` (its report, its
/// enrolment); `record`: its link record's name. Empty: not known.
pub(crate) fn name_on_site(a: &idn_authority::Authority, fp: &str, record: Option<&str>) -> String {
    let reported = a
        .node_reports()
        .into_iter()
        .find(|r| r.fingerprint == fp)
        .and_then(|r| reported_name(&r.report).map(str::to_owned));
    let enrolled = a
        .devices()
        .into_iter()
        .find(|d| d.fingerprint == fp)
        .map(|d| d.name)
        .unwrap_or_default();
    name_now(reported.as_deref(), record, &enrolled).to_owned()
}

/// [`name_now`] of the machine whose report `r` is (`linked`: what the link knows).
pub(crate) fn name_of_report(
    a: &idn_authority::Authority,
    r: &idn_authority::NodeReport,
    linked: &LinkSides,
) -> String {
    reported_name(&r.report)
        .map(str::to_owned)
        .unwrap_or_else(|| {
            let record = linked
                .get(&r.fingerprint)
                .and_then(|l| l.record["name"].as_str());
            name_on_site(a, &r.fingerprint, record)
        })
}

/// The `reports`, each under its machine's name in this site ([`name_now`]) where it gives
/// only a default (`linked`: what the link knows): what shows a report's own `name` (the
/// routing matrix, its presets, the network's devices, the metrics) names a machine as the
/// machine list does. (An enrolled `front-pc` was `FRONT-PC` there, a second machine to
/// look at.)
pub(crate) fn named(
    a: &idn_authority::Authority,
    linked: &LinkSides,
    mut reports: Vec<idn_authority::NodeReport>,
) -> Vec<idn_authority::NodeReport> {
    let mut enrolled: Option<BTreeMap<String, String>> = None;
    for r in &mut reports {
        if reported_name(&r.report).is_some() {
            continue;
        }
        let enrolled = enrolled.get_or_insert_with(|| {
            a.devices()
                .into_iter()
                .map(|d| (d.fingerprint, d.name))
                .collect()
        });
        let record = linked
            .get(&r.fingerprint)
            .and_then(|l| l.record["name"].as_str());
        let known = enrolled.get(&r.fingerprint).map_or("", String::as_str);
        let name = name_now(None, record, known).to_owned();
        // (Known by no name: as reported.)
        if name.is_empty() {
            continue;
        }
        if r.report.attr("name") == Some(name.as_str()) {
            continue;
        }
        // (The one copy: the authority's report stays as it came.)
        let report = std::sync::Arc::make_mut(&mut r.report);
        report.attrs.retain(|(k, _)| k != "name");
        report.attrs.push(("name".to_owned(), name));
    }
    reports
}

/// A machine's tags (§SM.4.5): its link record's when it has one (`link`), else those it
/// was given on the LAN (`lan`).
pub(crate) fn tags_of(
    fp: &str,
    link: Option<&LinkSide>,
    lan: &LanTags,
) -> BTreeMap<String, String> {
    match link {
        Some(l) => serde_json::from_value(l.record["tags"].clone()).unwrap_or_default(),
        None => lan.get(fp).cloned().unwrap_or_default(),
    }
}

/// Where the link's side of the machines is asked for: the link component's, once it runs
/// beside the API (none: no machine is on the link, and none is tagged).
#[derive(Clone, Default)]
pub(crate) struct Linked {
    sides: Arc<RwLock<Option<LinkedNow>>>,
    tags: Arc<RwLock<Option<LanTagsNow>>>,
}

/// The link's side of the machines now.
pub(crate) type LinkedNow = Arc<dyn Fn() -> LinkSides + Send + Sync>;

/// The tags of the machines on the LAN only now.
pub(crate) type LanTagsNow = Arc<dyn Fn() -> LanTags + Send + Sync>;

impl Linked {
    /// Where the link's side is asked for from now on.
    pub(crate) fn set(&self, f: LinkedNow) {
        *self.sides.write().unwrap_or_else(|e| e.into_inner()) = Some(f);
    }

    /// Where the LAN machines' tags are asked for from now on (the link component keeps
    /// them, with the records).
    pub(crate) fn set_lan_tags(&self, f: LanTagsNow) {
        *self.tags.write().unwrap_or_else(|e| e.into_inner()) = Some(f);
    }

    /// The link's side of the machines now.
    pub(crate) fn now(&self) -> LinkSides {
        let f = self.sides.read().unwrap_or_else(|e| e.into_inner()).clone();
        f.map(|f| f()).unwrap_or_default()
    }

    /// The LAN machines' tags now.
    pub(crate) fn lan_tags(&self) -> LanTags {
        let f = self.tags.read().unwrap_or_else(|e| e.into_inner()).clone();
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
/// no join by passphrase, code, approval or token lets it back in; with a new key of its
/// own it needs a code, a token or approval, as the site's passphrase alone lets nobody in
/// from then on (`Authority::passphrase_joins`). The site CA's lists
/// are sent to the store's copy of the folder (`dir`) at once: a container replaced within
/// the sync must not trust it.
pub(crate) fn revoke_on_authority(
    a: &idn_authority::Authority,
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
    idn_open_protocol::node::report::health_values(report)
        .into_iter()
        .filter_map(|v| {
            let name = crate::link::server::point_topic(&v.name)?;
            Some((
                name,
                json!({ "value": v.value, "time_ms": v.time_ms, "quality": "good" }),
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

    /// A machine is connected by the LAN's trust connection, by its link, or by both; one
    /// on the link only is online too (a metric said it wasn't).
    #[test]
    fn a_machine_on_the_link_only_is_connected() {
        let link = |online| LinkSide {
            online,
            ..Default::default()
        };
        assert!(connections(false, None).is_empty());
        assert!(connections(false, Some(&link(false))).is_empty());
        assert_eq!(connections(false, Some(&link(true))), ["link"]);
        assert_eq!(connections(true, Some(&link(false))), ["trust"]);
        assert_eq!(connections(true, Some(&link(true))), ["trust", "link"]);
    }

    /// A report's health values, and the newer of a name when the link has it too.
    #[test]
    fn health_values_from_the_report_and_the_link() {
        let r = idn_open_protocol::xml::parse(
            r#"<idn_node_report name="FOH"><health>
                 <value name="health/cpu/percent" value="12.5" time_ms="2000"/>
                 <value name="health/disk/C/free_bytes" value="1000" time_ms="1000"/>
                 <value name="health/process/a+b" value="true" time_ms="1000"/>
               </health></idn_node_report>"#,
        )
        .unwrap();
        let link = LinkSide {
            online: true,
            values: BTreeMap::from([
                (
                    "health/cpu/percent".to_owned(),
                    json!({"value": 40.0, "time_ms": 1000, "quality": "good"}),
                ),
                (
                    "health/disk/C/free_bytes".to_owned(),
                    json!({"value": 900, "time_ms": 3000, "quality": "good"}),
                ),
                (
                    crate::updates::UPDATE_VALUE.to_owned(),
                    json!({"value": {"state": "done"}, "time_ms": 3000, "quality": "good"}),
                ),
            ]),
            ..Default::default()
        };
        let v = values_of(Some(&r), Some(&link));
        assert_eq!(
            v["health/cpu/percent"]["value"], 12.5,
            "the report's is newer"
        );
        assert_eq!(
            v["health/disk/C/free_bytes"]["value"], 900,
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

    /// One rule names a machine: its Node's report, else its link record, else as enrolled.
    #[test]
    fn one_name_for_a_machine() {
        assert_eq!(name_now(Some("R"), Some("machine r"), "machine r"), "R");
        assert_eq!(name_now(None, Some("R"), "machine r"), "R");
        assert_eq!(name_now(Some(""), Some(""), "machine r"), "machine r");
        assert_eq!(name_now(None, None, "machine r"), "machine r");
    }

    /// A Node's host name, said to be only a default, isn't taken for the machine's name.
    #[test]
    fn a_default_name_doesnt_rename_a_machine() {
        let report = |default: &str| {
            Element::new("idn_node_report")
                .with_attr("name", "HOST")
                .with_attr("name_default", default)
        };
        let (set, default) = (report("false"), report("true"));
        assert_eq!(name_now(reported_name(&set), Some("Stage"), "x"), "HOST");
        assert_eq!(
            name_now(reported_name(&default), Some("Stage"), "x"),
            "Stage"
        );
        assert_eq!(name_now(reported_name(&default), None, "x"), "x");
    }

    /// The matrix, the presets and the network's devices name a machine as the list does: a
    /// report's default name gives way to the record's, else the enrolled one; a set one
    /// stays.
    #[test]
    fn reports_go_by_the_machines_name_in_the_site() {
        let dir = idn_common::testing::TempDir::new("idn-sm-named-reports");
        let a = idn_authority::Authority::open(idn_authority::AuthorityConfig {
            state_dir: dir.join("authority"),
            passphrase: None,
        })
        .unwrap();
        let key = idn_open_protocol::trust::pki::KeyFile::generate().unwrap();
        a.enrol_approved(&key.spki(), "front-pc", "app").unwrap();
        let fp = a.devices()[0].fingerprint.clone();
        let report = |fp: &str, name: &str, default: &str| idn_authority::NodeReport {
            fingerprint: fp.into(),
            report: Element::new("idn_node_report")
                .with_attr("name", name)
                .with_attr("name_default", default)
                .with_child(Element::new("audio_tx").with_attr("name", "Mic"))
                .with_child(Element::new("audio_rx").with_attr("name", "Desk"))
                .with_child(Element::new("netaudio").with_attr("read_only", "true"))
                .with_child(Element::new("network_devices"))
                .into(),
            age: std::time::Duration::ZERO,
            address: None,
        };
        let names = |linked: &LinkSides, default: &str| {
            let reports = named(&a, linked, vec![report(&fp, "FRONT-PC", default)]);
            let audio = crate::status::audio_json(&reports, &[]);
            let net = crate::netaudio::devices_json(&reports);
            let all = [
                audio["transmitters"][0]["machine"].clone(),
                audio["receivers"][0]["machine"].clone(),
                net["machines"][0]["name"].clone(),
                net["read_only"][0].clone(),
                crate::presets::snapshot(&reports)[0]["machine"].clone(),
            ];
            assert!(all.iter().all(|n| *n == all[0]), "{all:?}");
            all[0].as_str().unwrap().to_owned()
        };
        assert_eq!(names(&LinkSides::new(), "true"), "front-pc");
        assert_eq!(names(&LinkSides::new(), "false"), "FRONT-PC");
        let side = LinkSide {
            record: json!({"name": "Stage"}),
            ..Default::default()
        };
        let linked = LinkSides::from([(fp.clone(), side)]);
        assert_eq!(names(&linked, "true"), "Stage");
        // A machine the site has no name for: as it reports.
        let r = named(&a, &linked, vec![report("ff", "PC", "true")]);
        assert_eq!(r[0].report.attr("name"), Some("PC"));
        // Only a report whose name differs is copied, and the one it came from stays.
        let same = |name: &str, default: &str| {
            let one = report(&fp, name, default);
            let r = named(&a, &LinkSides::new(), vec![one.clone()]);
            assert_eq!(one.report.attr("name"), Some(name));
            std::sync::Arc::ptr_eq(&r[0].report, &one.report)
        };
        assert!(same("Stage", "false") && same("front-pc", "true"));
        assert!(!same("FRONT-PC", "true"));
    }

    /// A machine's tags: its record's when it has one, else those it was given on the LAN.
    #[test]
    fn tags_from_the_record_else_the_lan() {
        let lan = LanTags::from([(
            "aa".to_owned(),
            BTreeMap::from([("plant".to_owned(), "PD".to_owned())]),
        )]);
        assert_eq!(tags_of("aa", None, &lan)["plant"], "PD");
        assert!(tags_of("bb", None, &lan).is_empty());
        let side = LinkSide {
            record: json!({"tags": {"role": "desk"}}),
            ..Default::default()
        };
        let t = tags_of("aa", Some(&side), &lan);
        assert_eq!((t.len(), t["role"].as_str()), (1, "desk"), "the record's");
    }
}
