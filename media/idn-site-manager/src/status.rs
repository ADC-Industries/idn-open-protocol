//! What the panel shows: the site's status, and the routing matrix's data
//! (idn-routing.md §A.6) with the Discovery Server's sources.

use super::*;
use std::collections::BTreeMap;

/// The site's status (`GET /api/v1/status`), typed: its schema is
/// `GET /api/v1/status_schema` (refactor 4).
#[derive(serde::Serialize, schemars::JsonSchema)]
pub struct SiteStatus {
    /// Moves when anything in the status changes (`GET /api/v1/state?after=VERSION`).
    pub version: u64,
    /// Who asked, and what their role lets them change (a UI offers only those).
    pub me: Me,
    /// The site's MQTT broker's settings (idn-site-manager.md §SM.6; null: none).
    pub mqtt: serde_json::Value,
    pub site: SiteInfo,
    pub machines: Vec<MachineStatus>,
    /// Join requests waiting.
    pub pending: Vec<Pending>,
    pub options: OptionsView,
    /// The routing matrix's data (idn-routing.md §A.6).
    pub audio: serde_json::Value,
    pub templates: serde_json::Value,
    pub routing_presets: Vec<PresetSummary>,
    /// Site monitoring's streams (N5).
    pub streams: serde_json::Value,
    pub metrics: Metrics,
    /// Releases and their rollout (idn-site-manager.md §SM.9).
    pub updates: serde_json::Value,
    /// What needs attention, the versions, the rollout (idn-site-manager.md §SM.7.4).
    pub attention: serde_json::Value,
    pub versions: serde_json::Value,
    pub rollout: serde_json::Value,
    /// Scheduled backups (§N.42; never the passphrase).
    pub backups: serde_json::Value,
    /// Backup to the cloud (§SM.8.2).
    pub cloud: serde_json::Value,
    /// The storage locations, how they do and who uses them (never a sign-in).
    pub storage: serde_json::Value,
    /// The panel's log, newest last.
    pub log: Vec<String>,
}

/// The caller.
#[derive(serde::Serialize, schemars::JsonSchema)]
pub struct Me {
    /// Their user name ("": not logged in).
    pub user: String,
    /// `viewer`, `operator` or `admin` ("": none).
    pub role: String,
    /// The commands their role may run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<Vec<&'static str>>,
    /// The commands they may run only in part (by the body), and which parts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capabilities_limited: Option<serde_json::Value>,
}

/// The site itself.
#[derive(serde::Serialize, schemars::JsonSchema)]
pub struct SiteInfo {
    /// This machine's host name.
    pub host: String,
    /// The site CA's fingerprint.
    pub ca: String,
    /// The Discovery Server's port.
    pub port: u16,
    pub pairing_open: bool,
    /// `approval`, `code_or_approval` or `code_and_approval` (§E.10.10).
    pub join_mode: String,
    /// Joining by the site's passphrase alone, nobody asked: `none` (the site has no
    /// passphrase), `on` (not in `code_and_approval`), `stopped` (a machine that may know
    /// it was removed: not until it is changed).
    pub passphrase_join: String,
    /// The join codes waiting: their expiry and tries, never the codes.
    pub join_codes: Vec<JoinCodeView>,
    pub build: String,
}

/// A join code waiting (never the code itself).
#[derive(serde::Serialize, schemars::JsonSchema)]
pub struct JoinCodeView {
    pub id: u64,
    pub expires: u64,
    pub tries_left: u32,
    pub issuer: String,
}

/// A machine of the site, however it is connected (idn-site-manager.md §SM.7): on the
/// LAN's trust connection, on the link, or both (one entry, joined by its fingerprint).
/// The status's `machines`, `GET /api/v1/machines` and `GET /api/machines`.
#[derive(serde::Serialize, schemars::JsonSchema)]
pub struct MachineStatus {
    pub fingerprint: String,
    /// Its name now (its Node's, else the link's record's, else as enrolled).
    pub name: String,
    pub enrolled_as: String,
    pub kind: String,
    pub revoked: bool,
    /// Its tags (idn-site-manager.md §SM.4.5): its link record's, else those it was given
    /// on the LAN; empty: none.
    pub tags: BTreeMap<String, String>,
    /// Connected now, one way or the other.
    pub online: bool,
    /// How it is connected now: `trust` (the LAN trust connection), `link`; empty:
    /// offline.
    pub connections: Vec<String>,
    /// Its IDN version (its Node's report's, else its link hello's; "": not known).
    pub version: String,
    /// Whether that version works with this Site Manager, as the link judges it
    /// (idn-site-manager-sidecar.md §SC.3.5); null without a record on the link.
    pub compat: serde_json::Value,
    /// Its Node's last report on the trust connection; null without one.
    pub node: Option<NodeView>,
    /// Its record on the link (`topic`, `tags`, `version`, `carrier`, `enrolled_ms`,
    /// `last_seen_ms`, `left`, and `online`: its transport, address, since, clock offset,
    /// QUIC's way; null when not connected there); null without one.
    pub link: Option<serde_json::Value>,
    /// Its `health/` values (idn-node.md §N.47.1), from the link and from its Node's
    /// report alike (the newer of each), by name: `{"value", "time_ms", "quality"}`.
    pub health: BTreeMap<String, serde_json::Value>,
    /// Its `node/…` values from the link (`node/update`, `node/carrier`,
    /// `node/restart_needed`), as `health`.
    pub node_values: BTreeMap<String, serde_json::Value>,
    /// Its SQL module's queries as it last reported them over the link (idn-node.md
    /// §N.47.6.4), by query: `{"state", "error", "last_run_ms", "last_ok_ms", "rows",
    /// "time_ms"}` (`time_ms`: when the newest of these was reported; the figures follow a
    /// change of state at once and are otherwise sent at most once a minute unless the
    /// machine's settings say another time). Empty without the module.
    pub sql: BTreeMap<String, serde_json::Value>,
    /// The `to/` items the Site Manager keeps for it until its link is back
    /// (`POST /api/machines/{fp}/to`, idn-site-manager.md §SM.6.4); 0 without a link record.
    pub down_waiting: usize,
    /// What needs attention on it (empty: nothing): its part of the site's roll-up
    /// (idn-site-manager.md §SM.7.4), each `{"problem", "level", "text", …}`.
    pub attention: Vec<serde_json::Value>,
}

/// Every machine of the site, one entry each (idn-site-manager.md §SM.7): the site
/// authority's devices, their Nodes' reports and what the link knows (`link`), joined by
/// fingerprint; a record only the link has (a machine recovered after a restore) too.
/// `lan_tags`: the tags of the machines with no record (on the LAN only). `attention`: the
/// roll-up's (its `attention`). By name.
pub(crate) fn machine_list(
    devices: &[idn_authority::EnrolledDevice],
    reports: &[idn_authority::NodeReport],
    link: &crate::machines::LinkSides,
    lan_tags: &crate::machines::LanTags,
    attention: &serde_json::Value,
) -> Vec<MachineStatus> {
    use crate::machines::{connections, tags_of, under, values_of};
    let problems = |fp: &str| -> Vec<serde_json::Value> {
        attention
            .as_array()
            .into_iter()
            .flatten()
            .filter(|m| m["fingerprint"] == fp)
            .flat_map(|m| m["problems"].as_array().cloned().unwrap_or_default())
            .collect()
    };
    let silent = crate::reach::node_silent_limit();
    let entry = |fp: &str, enrolled_as: &str, kind: &str, revoked: bool, trust: bool| {
        let report = reports.iter().find(|r| r.fingerprint == fp);
        // Its trust connection counts as one only while its Node reports there (as the Site
        // Manager reaches it, `crate::reach::node_reporting`): a session cut off stayed
        // listed for minutes, `last_seen_s` growing (a lab check: 198 s).
        let quiet = reports
            .iter()
            .filter(|r| r.fingerprint == fp)
            .map(|r| r.age)
            .min()
            .is_some_and(|age| age > silent);
        let trust = trust && !quiet;
        let side = link.get(fp);
        let values = values_of(report.map(|r| &*r.report), side);
        let link_name = side.and_then(|l| l.record["name"].as_str());
        let version = report
            .and_then(|r| r.report.attr("version"))
            .filter(|v| !v.is_empty())
            .or(side.map(|l| l.version.as_str()))
            .unwrap_or("")
            .to_owned();
        MachineStatus {
            fingerprint: fp.to_owned(),
            // The Node's current name when it reports one (a rename from the panel
            // doesn't change the enrolment record): the one rule events name it by too.
            name: crate::machines::name_now(
                report.and_then(|n| crate::machines::reported_name(&n.report)),
                link_name,
                enrolled_as,
            )
            .to_owned(),
            enrolled_as: enrolled_as.to_owned(),
            kind: kind.to_owned(),
            revoked,
            tags: tags_of(fp, side, lan_tags),
            online: trust || side.is_some_and(|l| l.online),
            connections: connections(trust, side),
            // The version shown judged, whichever way it came (a machine updated while
            // its link was down reports the new one on the trust connection).
            compat: match side {
                Some(_) => crate::link::server::compat_json(&version),
                None => serde_json::Value::Null,
            },
            version,
            node: report.map(node_view),
            link: side.map(|l| l.record.clone()),
            health: under(&values, "health"),
            node_values: under(&values, "node"),
            sql: sql_queries(&values),
            down_waiting: side.map_or(0, |l| l.down_waiting),
            attention: problems(fp),
        }
    };
    let mut out: Vec<MachineStatus> = devices
        .iter()
        .map(|d| entry(&d.fingerprint, &d.name, &d.kind, d.revoked, d.online))
        .collect();
    for (fp, l) in link {
        if devices.iter().any(|d| &d.fingerprint == fp) {
            continue;
        }
        // A machine that left the site (its enrolment withdrawn) isn't one of its
        // machines any longer; one only the link knows (recovered after a restore) is.
        if l.record["left"] == true {
            continue;
        }
        let name = l.record["name"].as_str().unwrap_or("");
        let revoked = l.record["revoked"] == true;
        out.push(entry(fp, name, "app", revoked, false));
    }
    out.sort_by(|a, b| (&a.name, &a.fingerprint).cmp(&(&b.name, &b.fingerprint)));
    out
}

/// A machine's Node as its last report says.
#[derive(serde::Serialize, schemars::JsonSchema)]
pub struct NodeView {
    pub build: String,
    pub uptime_s: Option<u64>,
    pub cpu_percent: Option<f64>,
    /// The machine's GPU busy, % (where its driver says).
    pub gpu_percent: Option<f64>,
    /// Seconds since its last report.
    pub last_seen_s: u64,
    pub name: String,
    pub interface: String,
    pub require: bool,
    pub lan_panel: bool,
    pub lan_port: u16,
    pub state: String,
    pub address: String,
    pub video: VideoView,
    pub clock: ClockView,
    /// Its network links (N5, idn-site-manager.md §SM.7.2).
    pub links: Vec<LinkView>,
    /// The machine's own rate (empty: the site's), and the one in use (§N.40).
    pub audio_rate: String,
    pub rate: RateView,
    pub settings: serde_json::Value,
    pub programs: Vec<ProgramView>,
    /// Its update (idn-site-manager.md §SM.9, §N.42): `state`, `version`, `progress`, `error` while one runs,
    /// the site's newest release for it when it asked (`available`, `checked_at`), and the
    /// application carrying it, whose releases it takes (`managed_by`, with
    /// `managed_by_source` `host` (a Node embedded in that application) or `carrier`
    /// (registered with `idn-node update carrier`); absent: none).
    pub update: serde_json::Value,
}

/// A Node's video settings, as reported (text).
#[derive(serde::Serialize, schemars::JsonSchema)]
pub struct VideoView {
    pub threads: String,
    pub parallel_decode: String,
    pub encoding: String,
    pub decoding: String,
    pub ndi: String,
    pub precision: String,
    pub processor: String,
    pub format: String,
}

/// A Node's site clock, as reported (text).
#[derive(serde::Serialize, schemars::JsonSchema)]
pub struct ClockView {
    pub state: String,
    pub locked: String,
    pub gm: String,
    pub offset_ns: String,
    pub delay_ns: String,
    pub jitter_ns: String,
    pub domain: String,
    pub protocol: String,
    pub enabled: String,
    pub ports: String,
    pub error: String,
}

/// A network link of a machine.
#[derive(serde::Serialize, schemars::JsonSchema)]
pub struct LinkView {
    pub name: String,
    pub addr: String,
    pub up: bool,
    pub physical: bool,
    pub speed_mbps: Option<u64>,
}

/// The audio rate in use and where it comes from.
#[derive(serde::Serialize, schemars::JsonSchema)]
pub struct RateView {
    pub hz: Option<u32>,
    pub from: String,
}

/// A program on a machine and its registrations.
#[derive(serde::Serialize, schemars::JsonSchema)]
pub struct ProgramView {
    pub app: String,
    pub registrations: Vec<RegView>,
}

/// One of a program's registrations.
#[derive(serde::Serialize, schemars::JsonSchema)]
pub struct RegView {
    pub kind: String,
    pub name: String,
    pub status: String,
}

/// A join request waiting.
#[derive(serde::Serialize, schemars::JsonSchema)]
pub struct Pending {
    pub id: u64,
    pub name: String,
    pub kind: String,
    pub code: String,
    pub fingerprint: String,
    pub address: String,
    pub by_code: bool,
    /// When it asked (seconds since 1970).
    pub asked_at: u64,
}

/// The site's options.
#[derive(serde::Serialize, schemars::JsonSchema)]
pub struct OptionsView {
    pub version: u64,
    pub entries: Vec<OptionEntry>,
}

/// One option: its scope (`site`, `device`, `output`, `input`), target, key and value.
#[derive(serde::Serialize, schemars::JsonSchema)]
pub struct OptionEntry {
    pub scope: String,
    pub target: String,
    pub key: String,
    pub value: String,
}

/// A saved routing preset, summed up.
#[derive(serde::Serialize, schemars::JsonSchema)]
pub struct PresetSummary {
    pub name: serde_json::Value,
    pub saved: serde_json::Value,
    pub receivers: usize,
}

/// Site metrics' endpoint.
#[derive(serde::Serialize, schemars::JsonSchema)]
pub struct Metrics {
    pub on: bool,
}

/// A copy of `v` with who asks (`me`).
fn with_me(v: &serde_json::Value, user: &str, role: Option<users::Role>) -> serde_json::Value {
    let mut v = v.clone();
    // The broker's logins are the administrators' (§SM.6.1).
    if role < Some(users::Role::Admin)
        && let Some(m) = v.get_mut("mqtt").and_then(|m| m.as_object_mut())
    {
        m.remove("users");
    }
    let (all, limited) = role.map(users::capabilities).unzip();
    v["me"] = serde_json::to_value(Me {
        user: user.to_owned(),
        role: role.map_or("", users::Role::as_str).to_owned(),
        capabilities: all,
        capabilities_limited: limited,
    })
    .unwrap_or_default();
    v
}

/// [`SiteStatus`]'s JSON schema.
pub fn status_schema() -> serde_json::Value {
    schemars::schema_for!(SiteStatus).to_value()
}

/// The status's numbers that move at every read with nothing having happened: each
/// machine's `uptime_s`, `cpu_percent`, `gpu_percent`, `last_seen_s` and memory free, its
/// clock's `offset_ns`, `delay_ns` and `jitter_ns`, a service's `for_s`, its link
/// record's `last_seen_ms` and its `health` values, a route's lane `lock` (its drift moves
/// all the time) and `cost`. Left out of the hash the status's version follows, with those of
/// [`RUNNING_AT`] (they still go in the status).
const RUNNING_NUMBERS: &[&str] = &[
    "uptime_s",
    "cpu_percent",
    "gpu_percent",
    "last_seen_s",
    "last_seen_ms",
    "health",
    "mem_free",
    "offset_ns",
    "delay_ns",
    "jitter_ns",
    "for_s",
    "lock",
    "cost",
];

/// More running numbers, by the place they are at (elsewhere these names say something that
/// is a change): the streams' counters and rates, and a machine's link's measured figures.
/// (They counted as changes: with one receiver playing, the whole status was sent to every
/// page once a second or more.) A stream coming or going, what it is connected to, what it
/// lost, and a link found slow or tested stay changes.
const RUNNING_AT: &[(web::status::Place<'_>, &[&str])] = &[
    (
        ("streams", "receivers"),
        &["received", "fps", "rtt_ms", "loss_pct", "dropped"],
    ),
    (("streams", "sources"), &["fps", "skipped"]),
    (("link", "online"), &["rtt_ms"]),
    (
        ("online", "bandwidth"),
        &[
            "up_kbps",
            "down_kbps",
            "up_loss_pct",
            "down_loss_pct",
            "sample_ms",
            "at_ms",
        ],
    ),
];

/// What of the status its version doesn't follow: the running numbers, and who asks (`me`).
pub(crate) const RUNNING: web::status::Running = web::status::Running {
    numbers: RUNNING_NUMBERS,
    at: RUNNING_AT,
    apart: &["me"],
};

/// The hash of one machine's entry (a [`MachineStatus`] as JSON) without its running
/// numbers: the same while nothing but those moved.
pub(crate) fn machine_hash(m: &serde_json::Value) -> u64 {
    RUNNING.part_hash(m)
}

impl State {
    /// The status for `user` (with `role`), as JSON: the site's part
    /// ([`State::site_part`]) with who asks.
    pub(super) fn status_for(&self, user: &str, role: Option<users::Role>) -> serde_json::Value {
        with_me(&self.site_part().0, user, role)
    }

    /// [`State::status_for`] as it was when the version last moved (each machine's running
    /// numbers as they were then): what the push channel compares and sends, so that
    /// uptimes and ages ticking send nothing until
    /// [`LIVE_EVERY`](web::status::LIVE_EVERY) passed; a push carries the numbers of its
    /// change.
    pub(super) fn pushed_status_for(
        &self,
        user: &str,
        role: Option<users::Role>,
    ) -> serde_json::Value {
        // (Made first: the version may move with it.)
        self.site_part();
        with_me(&self.status_cache.as_moved(), user, role)
    }

    /// The machine list (`GET /api/v1/machines`): the status's `machines`, as made at
    /// most [`FRESH`](web::status::FRESH) ago.
    pub(super) fn machines_json(&self) -> serde_json::Value {
        self.site_part().0["machines"].clone()
    }

    /// The machine list as `machines_json` gives it, made now and by itself: for the site's
    /// MQTT broker, which needs it whether or not anybody looks at the status.
    pub(super) fn machines_now(&self) -> serde_json::Value {
        let linked = &self.watch.linked;
        let list = crate::site_api::machines(
            &self.authority,
            &linked.now(),
            &linked.lan_tags(),
            &self.updates.job(),
        );
        serde_json::to_value(list).unwrap_or_default()
    }

    /// The status's version now.
    pub(super) fn status_version_now(&self) -> u64 {
        self.site_part().1
    }

    /// The site's part of the status (`me` empty) and its version (moved on when anything
    /// in it but its running numbers changed since the last look): made again at most
    /// every [`FRESH`](web::status::FRESH) (every push channel and long poll asks; building
    /// it reads every machine's report), and after any change ([`State::status_changed`]).
    /// Making it holds nothing: a command's answer never waits for it.
    fn site_part(&self) -> (web::status::Shared, u64) {
        self.status_cache
            .get(|| serde_json::to_value(self.site_status()).unwrap_or_default())
    }

    /// Something changed: the next status is made afresh.
    pub(super) fn status_changed(&self) {
        self.status_cache.changed();
    }

    /// The status, typed (its `version` 0 and `me` empty: [`State::status_for`] sets them).
    pub(super) fn site_status(&self) -> SiteStatus {
        let a = &self.authority;
        let reports = a.node_reports();
        let devices = a.devices();
        let linked = self.watch.linked.now();
        let lan_tags = self.watch.linked.lan_tags();
        // What needs attention (idn-site-manager.md §SM.7.4): the machines' problems, the
        // versions, the rollout; each machine's own in the list too.
        // (One list for both APIs: `crate::site_api::machines`.)
        let (machines, attention) = crate::site_api::machines_with_rollup(
            &devices,
            &reports,
            &linked,
            &lan_tags,
            &self.updates.job(),
        );
        let pending = a
            .pending()
            .into_iter()
            .map(|p| Pending {
                id: p.id,
                name: p.name.clone(),
                kind: p.kind.clone(),
                code: p.code.clone(),
                fingerprint: p.fingerprint.clone(),
                address: p.address.map(|x| x.to_string()).unwrap_or_default(),
                by_code: p.by_code,
                asked_at: p.asked_at,
            })
            .collect();
        let o = a.options();
        let entries = o
            .entries()
            .into_iter()
            .map(|(scope, key, value)| {
                let (sc, target) = match scope {
                    OptionScope::Site => ("site", String::new()),
                    OptionScope::Device(fp) => ("device", fp),
                    OptionScope::Output(n) => ("output", n),
                    OptionScope::Input(n) => ("input", n),
                };
                OptionEntry {
                    scope: sc.into(),
                    target,
                    key,
                    value,
                }
            })
            .collect();
        // (Taken before: a guard in the literal below lives to its end, and every line logged
        // waited while the broker's store was read there.)
        let log = self.log.lock_ok().iter().cloned().collect();
        SiteStatus {
            site: SiteInfo {
                host: idn_open_protocol::discovery::hostname(),
                ca: a.ca_fingerprint(),
                port: self.ds_port,
                pairing_open: a.pairing_open(),
                join_mode: a.join_mode().as_str().to_owned(),
                passphrase_join: a.passphrase_joins().as_str().to_owned(),
                join_codes: a
                    .join_codes()
                    .iter()
                    .map(|c| JoinCodeView {
                        id: c.id,
                        expires: c.expires,
                        tries_left: c.tries_left,
                        issuer: c.issuer.clone(),
                    })
                    .collect(),
                build: idn_open_protocol::build_line(),
            },
            machines,
            pending,
            options: OptionsView {
                version: o.version,
                entries,
            },
            audio: self.audio_value(&crate::machines::named(a, &linked, reports)),
            // (A template's PIN as "pin_set", never its hash: the status is any role's,
            // and a short PIN's hash falls to an offline search.)
            templates: serde_json::Value::Array(
                self.templates()
                    .into_iter()
                    .map(|mut t| {
                        if let Some(o) = t["settings"].as_object_mut()
                            && let Some(h) = o.remove("panel_pin")
                        {
                            o.insert(
                                "pin_set".into(),
                                serde_json::Value::Bool(h.as_str().is_some_and(|h| !h.is_empty())),
                            );
                        }
                        t
                    })
                    .collect(),
            ),
            routing_presets: self
                .presets()
                .iter()
                .map(|p| PresetSummary {
                    name: p["name"].clone(),
                    saved: p["saved"].clone(),
                    receivers: p["receivers"].as_array().map_or(0, Vec::len),
                })
                .collect(),
            streams: self.watch.streams_json(),
            metrics: Metrics {
                on: crate::files::says(&self.dir, METRICS_TOKEN),
            },
            updates: self.updates.state(),
            attention: attention["attention"].clone(),
            versions: attention["versions"].clone(),
            rollout: attention["rollout"].clone(),
            backups: self.backups_state(),
            cloud: self.cloud_state(),
            storage: self.storage_state(),
            log,
            version: 0,
            me: Me {
                user: String::new(),
                role: String::new(),
                capabilities: None,
                capabilities_limited: None,
            },
            mqtt: self
                .mqtt
                .as_ref()
                .map_or(serde_json::Value::Null, |m| m.settings()),
        }
    }

    /// The machines' reports now, each under its machine's name in this site
    /// ([`crate::machines::named`]).
    pub(super) fn named_reports(&self) -> Vec<idn_authority::NodeReport> {
        let a = &self.authority;
        crate::machines::named(a, &self.watch.linked.now(), a.node_reports())
    }

    /// The routing matrix's data (idn-routing.md §A.6): [`audio_json`] with the Discovery
    /// Server's sources.
    pub(super) fn audio_value(&self, reports: &[idn_authority::NodeReport]) -> serde_json::Value {
        audio_json(reports, &self.ds_sources())
    }

    /// The Discovery Server's sources, asked for at most every 5 s. Once older than that,
    /// they are given as they were while a thread of its own asks again: the status is
    /// made under its lock, and every push channel and long poll waited on the query (up
    /// to 0.5 s). Only the first ask is waited for, and one after nobody asked for
    /// [`SOURCES_OLD`]: names from hours ago aren't given.
    pub(super) fn ds_sources(&self) -> Vec<String> {
        let old = {
            let c = self.sources.names.lock_ok();
            match c.as_ref() {
                Some((at, v)) if at.elapsed() < SOURCES_FRESH => return v.clone(),
                Some((at, v)) if at.elapsed() < SOURCES_OLD => Some(v.clone()),
                _ => None,
            }
        };
        if let Some(v) = old {
            if !self.sources.asking.swap(true, Ordering::Relaxed) {
                let (sources, port) = (self.sources.clone(), self.ds_port);
                let spawned = std::thread::Builder::new()
                    .name("idn-site-ds-sources".into())
                    .spawn(move || {
                        let v = query_ds_sources(port);
                        *sources.names.lock_ok() = Some((std::time::Instant::now(), v));
                        sources.asking.store(false, Ordering::Relaxed);
                    });
                if spawned.is_err() {
                    self.sources.asking.store(false, Ordering::Relaxed);
                }
            }
            return v;
        }
        // (Held while asking: another caller meanwhile takes the same answer.)
        let mut c = self.sources.names.lock_ok();
        if let Some((at, v)) = c.as_ref()
            && at.elapsed() < SOURCES_OLD
        {
            return v.clone();
        }
        let v = query_ds_sources(self.ds_port);
        *c = Some((std::time::Instant::now(), v.clone()));
        v
    }
}

/// How long the Discovery Server's sources are taken as they are ([`State::ds_sources`]).
const SOURCES_FRESH: Duration = Duration::from_secs(5);

/// How old they may be to be given while they are asked for again.
const SOURCES_OLD: Duration = Duration::from_secs(15);

/// The Discovery Server's source names, when they were asked for, and whether a thread is
/// asking again now ([`State::ds_sources`]).
#[derive(Default)]
pub(crate) struct DsSources {
    names: Mutex<Option<(std::time::Instant, Vec<String>)>>,
    asking: AtomicBool,
}

/// The source names of the Discovery Server on this machine's `port` (none when it
/// doesn't answer in 0.5 s).
fn query_ds_sources(port: u16) -> Vec<String> {
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    idn_open_protocol::discovery::ds::query_sources(addr, Duration::from_millis(500))
        .map(|l| l.into_iter().map(|s| s.name).collect())
        .unwrap_or_default()
}

/// The routing matrix's data (idn-routing.md §A.6): transmitters (from the Nodes'
/// `reports`, under the names [`crate::machines::named`] gave them, then the Discovery
/// Server's other `sources` as 2-channel guesses) and receivers with their routes.
pub(super) fn audio_json(
    reports: &[idn_authority::NodeReport],
    sources: &[String],
) -> serde_json::Value {
    use serde_json::{Value, json};
    let labels = |e: &idn_open_protocol::xml::Element| -> Vec<String> {
        idn_open_protocol::node::routing::parse_labels(e.attr("labels"))
    };
    let machine = |r: &idn_authority::NodeReport| r.report.attr("name").unwrap_or("").to_owned();
    let mut txs: Vec<Value> = Vec::new();
    let mut known: std::collections::BTreeSet<String> = Default::default();
    let mut rxs: Vec<Value> = Vec::new();
    for r in reports {
        for t in r.report.children_named("audio_tx") {
            let name = t.attr("name").unwrap_or("").to_owned();
            known.insert(name.clone());
            txs.push(json!({
                "name": name,
                "channels": t.attr("channels").and_then(|c| c.parse::<u16>().ok()).unwrap_or(2),
                "labels": labels(t),
                "machine": machine(r),
                "known": true,
                // Where its sound comes from, as its program said (§A.16).
                "origin": idn_open_protocol::node::routing::AudioOrigin::from_element(t)
                    .map(|o| o.to_json()),
            }));
        }
        for x in r.report.children_named("audio_rx") {
            // With how each route's sound arrives (`via`, §A.16).
            let routes: Vec<Value> = x
                .children_named("route")
                .map(idn_open_protocol::node::routing::route_json)
                .collect();
            rxs.push(json!({
                "fingerprint": r.fingerprint,
                "machine": machine(r),
                "name": x.attr("name").unwrap_or(""),
                "channels": x.attr("channels").and_then(|c| c.parse::<u16>().ok()).unwrap_or(0),
                "labels": labels(x),
                "app": x.attr("app").unwrap_or(""),
                // What it is (§A.16): program, sound_card, … ("other" when not said).
                "rx_kind": idn_open_protocol::node::routing::ReceiverKind::parse(x.attr("kind").unwrap_or("")).name(),
                "latency_ms": idn_open_protocol::node::routing::parse_latency(x.attr("latency_ms")),
                "routes": routes,
            }));
        }
    }
    for name in sources {
        if known.insert(name.clone()) {
            txs.push(
                json!({ "name": name, "channels": 2, "labels": [], "machine": "", "known": false }),
            );
        }
    }
    txs.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    rxs.sort_by(|a, b| {
        (a["machine"].as_str(), a["name"].as_str())
            .cmp(&(b["machine"].as_str(), b["name"].as_str()))
    });
    json!({ "transmitters": txs, "receivers": rxs })
}

/// A machine's Node as its report says.
fn node_view(n: &idn_authority::NodeReport) -> NodeView {
    let e = &n.report;
    // The parts every reporter shares, read as written (idn_open_protocol::node::report).
    let head = idn_open_protocol::node::report::Head::read(e).unwrap_or_default();
    let at = |k: &str| e.attr(k).unwrap_or("").to_owned();
    let child = |c: &str, k: &str| e.child(c).and_then(|v| v.attr(k)).unwrap_or("").to_owned();
    let video = |k: &str| child("video", k);
    let clock = |k: &str| child("clock", k);
    NodeView {
        build: head.build,
        uptime_s: e.attr("uptime_s").map(|_| head.uptime_s),
        cpu_percent: head.cpu_percent,
        gpu_percent: head.gpu_percent,
        last_seen_s: n.age.as_secs(),
        name: head.name,
        interface: at("interface"),
        require: e.attr("require") == Some("true"),
        lan_panel: e.attr("lan_panel") == Some("true"),
        lan_port: Some(head.lan_port).filter(|&p| p != 0).unwrap_or(29201),
        state: head.state,
        address: n.address.map(|x| x.to_string()).unwrap_or_default(),
        video: VideoView {
            threads: video("threads"),
            parallel_decode: video("parallel_decode"),
            encoding: video("encoding"),
            decoding: video("decoding"),
            ndi: video("ndi"),
            precision: video("precision"),
            processor: video("processor"),
            format: video("format"),
        },
        clock: ClockView {
            state: clock("state"),
            locked: clock("locked"),
            gm: clock("gm"),
            offset_ns: clock("offset_ns"),
            delay_ns: clock("delay_ns"),
            jitter_ns: clock("jitter_ns"),
            domain: clock("domain"),
            protocol: clock("protocol"),
            enabled: clock("enabled"),
            ports: clock("ports"),
            error: clock("error"),
        },
        links: e
            .child("links")
            .into_iter()
            .flat_map(|l| l.children_named("link"))
            .map(|l| LinkView {
                name: l.attr("name").unwrap_or("").to_owned(),
                addr: l.attr("addr").unwrap_or("").to_owned(),
                up: l.attr("up") == Some("true"),
                physical: l.attr("physical") != Some("false"),
                speed_mbps: l.attr("speed_mbps").and_then(|v| v.parse().ok()),
            })
            .collect(),
        audio_rate: at("audio_rate"),
        rate: RateView {
            hz: e
                .child("audio_rate")
                .and_then(|r| r.attr("hz"))
                .and_then(|v| v.parse().ok()),
            from: child("audio_rate", "from"),
        },
        settings: settings_json(e),
        update: e.child("update").map_or(serde_json::Value::Null, |u| {
            serde_json::Value::Object(
                u.attrs
                    .iter()
                    .map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone())))
                    .collect(),
            )
        }),
        programs: e
            .children_named("program")
            .map(|p| ProgramView {
                app: p.attr("app").unwrap_or("").to_owned(),
                registrations: p
                    .children_named("reg")
                    .map(|r| RegView {
                        kind: r.attr("kind").unwrap_or("").to_owned(),
                        name: r.attr("name").unwrap_or("").to_owned(),
                        status: r.attr("status").unwrap_or("").to_owned(),
                    })
                    .collect(),
            })
            .collect(),
    }
}

/// A machine's SQL queries from its `sql/<query>/state`, `/error` and `/run` values, by
/// query (a query's name may hold slashes: the last part says which value it is).
fn sql_queries(
    values: &BTreeMap<String, serde_json::Value>,
) -> BTreeMap<String, serde_json::Value> {
    let mut out: BTreeMap<String, serde_json::Value> = BTreeMap::new();
    for (k, v) in values {
        let Some((query, part)) = k.strip_prefix("sql/").and_then(|r| r.rsplit_once('/')) else {
            continue;
        };
        if !matches!(part, "state" | "error" | "run") {
            continue;
        }
        let q = out.entry(query.to_owned()).or_insert_with(|| {
            serde_json::json!({"state": null, "error": null, "last_run_ms": 0,
                "last_ok_ms": 0, "rows": 0, "time_ms": 0})
        });
        match part {
            "run" => {
                for f in ["last_run_ms", "last_ok_ms", "rows"] {
                    q[f] = v["value"][f].clone();
                }
            }
            _ => q[part] = v["value"].clone(),
        }
        let at = v["time_ms"].as_i64().unwrap_or(0);
        if at > q["time_ms"].as_i64().unwrap_or(0) {
            q["time_ms"] = at.into();
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use crate::machines::{LinkSide, LinkSides};
    use idn_authority::{EnrolledDevice, NodeReport};
    use serde_json::json;
    use std::sync::Arc;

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

    fn report(fp: &str, xml: &str) -> NodeReport {
        NodeReport {
            fingerprint: fp.into(),
            report: Arc::new(idn_open_protocol::xml::parse(xml).unwrap()),
            age: std::time::Duration::ZERO,
            address: None,
        }
    }

    fn side(name: &str, online: bool, values: serde_json::Value) -> LinkSide {
        LinkSide {
            record: json!({"name": name, "topic": name.to_lowercase(), "tags": {},
                           "revoked": false, "online": online.then(|| json!({"transport": "quic"}))}),
            online,
            version: env!("CARGO_PKG_VERSION").into(),
            compat: json!({"status": "ok"}),
            values: serde_json::from_value(values).unwrap(),
            down_waiting: if name == "LINK" { 2 } else { 0 },
            over_limits: Vec::new(),
        }
    }

    /// One list of every machine (§SM.7): one on the trust connection alone (its Node's
    /// health values from its report), one on the link alone, one on both (once, with
    /// both sides), one only the link has a record of; each with its part of the one
    /// roll-up.
    #[test]
    fn one_list_of_the_trust_connections_and_the_links_machines() {
        let v = env!("CARGO_PKG_VERSION");
        let devices = vec![
            device("tt", "TRUST", true),
            device("bb", "BOTH", true),
            device("ll", "LINK", false),
            device("oo", "GONE", false),
        ];
        let reports = vec![
            report(
                "tt",
                &format!(
                    r#"<idn_node_report name="TRUST" version="{v}"><health>
                         <value name="health/cpu/percent" value="12.5" time_ms="1000"/>
                         <value name="health/memory/available_bytes" value="8000000000" time_ms="1000"/>
                       </health></idn_node_report>"#
                ),
            ),
            report(
                "bb",
                &format!(r#"<idn_node_report name="BOTH" version="{v}"/>"#),
            ),
        ];
        let link = LinkSides::from([
            ("bb".to_owned(), side("BOTH", true, json!({}))),
            (
                "ll".to_owned(),
                side(
                    "LINK",
                    true,
                    json!({
                        "health/cpu/percent": {"value": 3.0, "time_ms": 5, "quality": "good"},
                        "node/restart_needed": {"value": [], "time_ms": 5, "quality": "good"},
                    }),
                ),
            ),
            ("rr".to_owned(), side("RECOVERED", false, json!({}))),
        ]);
        let roll = crate::attention::rollup(
            &devices,
            &reports,
            &link,
            &crate::attention::own_version(),
            &serde_json::Value::Null,
        );
        // TRUST, on the LAN only, was given tags there; BOTH's are its record's.
        let lan_tags = crate::machines::LanTags::from([(
            "tt".to_owned(),
            std::collections::BTreeMap::from([("plant".to_owned(), "PD".to_owned())]),
        )]);
        let list = super::machine_list(&devices, &reports, &link, &lan_tags, &roll["attention"]);
        let fps: Vec<&str> = list.iter().map(|m| m.fingerprint.as_str()).collect();
        // By name, each once.
        assert_eq!(fps, ["bb", "oo", "ll", "rr", "tt"]);
        let m = |fp: &str| list.iter().find(|m| m.fingerprint == fp).unwrap();
        // On both: once, with both sides.
        let both = m("bb");
        assert_eq!(both.connections, ["trust", "link"]);
        assert!(both.online && both.node.is_some() && both.link.is_some());
        assert_eq!(both.compat["status"], "ok");
        // The trust connection alone: its Node's health values from its report.
        let trust = m("tt");
        assert_eq!(trust.connections, ["trust"]);
        assert!(trust.link.is_none() && trust.compat.is_null());
        assert_eq!(trust.health["health/cpu/percent"]["value"], 12.5);
        assert_eq!(trust.health.len(), 2);
        assert_eq!(trust.version, v);
        // Tags: on the LAN only, those given it there; with a record, the record's.
        assert_eq!(trust.tags["plant"], "PD");
        assert!(both.tags.is_empty());
        // The link alone: its values, no report.
        let linked = m("ll");
        assert_eq!(linked.connections, ["link"]);
        assert!(linked.online && linked.node.is_none());
        assert_eq!(linked.health["health/cpu/percent"]["value"], 3.0);
        assert_eq!(linked.node_values.len(), 1);
        assert_eq!(linked.down_waiting, 2);
        assert_eq!(m("tt").down_waiting, 0, "no link: none waiting");
        assert!(linked.attention.is_empty(), "connected, same version");
        // Neither: offline, from the same roll-up.
        let gone = m("oo");
        assert!(!gone.online && gone.connections.is_empty());
        assert_eq!(gone.attention[0]["problem"], "offline");
        // Only the link's record: listed, not enrolled in the site CA.
        assert_eq!(m("rr").name, "RECOVERED");
        assert!(!m("rr").online);
    }

    /// A Node silent on its trust connection for long isn't listed as reached there (a lab
    /// check: `["trust", "link"]` with its last report 198 s old), its report still shown.
    #[test]
    fn a_silent_trust_connection_isnt_listed() {
        let devices = vec![device("ss", "SILENT", true)];
        let mut r = report("ss", r#"<idn_node_report name="SILENT"/>"#);
        r.age = std::time::Duration::from_secs(198);
        let link = LinkSides::from([("ss".to_owned(), side("SILENT", true, json!({})))]);
        let list = super::machine_list(&devices, &[r], &link, &Default::default(), &json!([]));
        assert_eq!(list[0].connections, ["link"]);
        assert!(list[0].online, "on its link");
        assert_eq!(list[0].node.as_ref().unwrap().last_seen_s, 198);
    }

    /// A machine's uptime, age and clock offset moving don't move the status's version;
    /// a machine going offline does.
    #[test]
    fn the_version_ignores_the_running_numbers() {
        let a = serde_json::json!({
            "version": 7,
            "me": {"user": "admin"},
            "machines": [{"name": "BOOTH", "online": true, "node": {
                "uptime_s": 61, "cpu_percent": 3.5, "last_seen_s": 4,
                "clock": {"state": "slave", "offset_ns": "120", "jitter_ns": "310"},
            }}],
        });
        let mut b = a.clone();
        b["version"] = 8.into();
        b["me"]["user"] = "operator".into();
        let n = &mut b["machines"][0]["node"];
        n["uptime_s"] = 91.into();
        n["cpu_percent"] = 4.0.into();
        n["last_seen_s"] = 1.into();
        n["clock"]["offset_ns"] = "-85".into();
        n["clock"]["jitter_ns"] = "296".into();
        assert_eq!(
            super::RUNNING.version_hash(&a),
            super::RUNNING.version_hash(&b)
        );
        b["machines"][0]["online"] = false.into();
        assert_ne!(
            super::RUNNING.version_hash(&a),
            super::RUNNING.version_hash(&b)
        );
    }

    /// The streams' counters and the links' measured figures are running numbers, where
    /// they are; what a stream or a link is doing isn't, nor the same names elsewhere.
    #[test]
    fn stream_counters_and_link_figures_are_no_change() {
        let a = json!({
            "machines": [{"name": "BOOTH", "version": "1", "link": {"online": {
                "transport": "quic", "rtt_ms": 12.5,
                "bandwidth": {"up_kbps": 100, "down_kbps": 20, "up_loss_pct": 0.1,
                    "down_loss_pct": null, "sample_ms": 10_000, "at_ms": 1, "slow": [],
                    "test": {"up": {"kbps": 5}, "at_ms": 1}},
            }}}],
            "streams": {"reachable": true,
                "receivers": [{"name": "Stage", "source": "CAM 1", "connected": true,
                    "fps": 59.9, "received": 100, "lost": 0, "dropped": 0, "loss_pct": 0.0,
                    "rtt_ms": 0.4}],
                "sources": [{"name": "CAM 1", "fps": 60.0, "receivers": 1, "skipped": 0}]},
            "cloud": {"at_ms": 1, "received": 1},
        });
        let hash = super::RUNNING.version_hash(&a);
        let with = |at: &str, v: serde_json::Value| {
            let mut b = a.clone();
            *b.pointer_mut(at).unwrap() = v;
            b
        };
        let (rx, tx) = ("/streams/receivers/0", "/streams/sources/0");
        let (on, bw) = (
            "/machines/0/link/online",
            "/machines/0/link/online/bandwidth",
        );
        for (at, key) in [
            (rx, "fps"),
            (rx, "received"),
            (rx, "dropped"),
            (rx, "loss_pct"),
            (rx, "rtt_ms"),
            (tx, "fps"),
            (tx, "skipped"),
            (on, "rtt_ms"),
            (bw, "up_kbps"),
            (bw, "down_kbps"),
            (bw, "up_loss_pct"),
            (bw, "down_loss_pct"),
            (bw, "sample_ms"),
            (bw, "at_ms"),
        ] {
            let b = with(&format!("{at}/{key}"), json!(77));
            assert_eq!(super::RUNNING.version_hash(&b), hash, "{at}/{key}");
        }
        for (at, v) in [
            ("/streams/receivers", json!([])),
            ("/streams/receivers/0/source", json!("CAM 2")),
            ("/streams/receivers/0/connected", json!(false)),
            ("/streams/receivers/0/lost", json!(3)),
            ("/streams/sources/0/receivers", json!(2)),
            ("/machines/0/version", json!("2")),
            ("/machines/0/link/online", json!(null)),
            ("/machines/0/link/online/transport", json!("ws")),
            ("/machines/0/link/online/bandwidth/slow", json!(["rtt"])),
            ("/machines/0/link/online/bandwidth/test/at_ms", json!(2)),
            ("/cloud/at_ms", json!(2)),
            ("/cloud/received", json!(2)),
        ] {
            assert_ne!(super::RUNNING.version_hash(&with(at, v)), hash, "{at}");
        }
        // One machine's entry by itself (its report on the broker): the same rule, its
        // version a change.
        let one = |v: &serde_json::Value| super::machine_hash(&v["machines"][0]);
        assert_eq!(one(&with(&format!("{on}/rtt_ms"), json!(77))), one(&a));
        assert_ne!(one(&with("/machines/0/version", json!("2"))), one(&a));
    }

    #[test]
    fn a_machines_sql_queries_are_gathered_by_query() {
        use super::sql_queries;
        use std::collections::BTreeMap;
        let val = |value: serde_json::Value, t: i64| serde_json::json!({"value": value, "time_ms": t, "quality": "good"});
        let values = BTreeMap::from([
            ("sql/orders/state".to_owned(), val("ok".into(), 10)),
            (
                "sql/orders/error".to_owned(),
                val(serde_json::Value::Null, 10),
            ),
            (
                "sql/orders/run".to_owned(),
                val(
                    serde_json::json!({"last_run_ms": 40, "last_ok_ms": 40, "rows": 14}),
                    41,
                ),
            ),
            ("sql/plant/a/state".to_owned(), val("timeout".into(), 7)),
            ("sql/plant/a/error".to_owned(), val("no answer".into(), 7)),
            ("sql/other".to_owned(), val(1.into(), 1)),
            ("health/disk".to_owned(), val(1.into(), 1)),
        ]);
        let q = sql_queries(&values);
        assert_eq!(q.len(), 2);
        assert_eq!(
            q["orders"],
            serde_json::json!({"state": "ok", "error": null, "last_run_ms": 40,
                "last_ok_ms": 40, "rows": 14, "time_ms": 41})
        );
        assert_eq!(q["plant/a"]["state"], "timeout");
        assert_eq!(q["plant/a"]["error"], "no answer");
        assert_eq!(q["plant/a"]["rows"], 0);
    }
}
