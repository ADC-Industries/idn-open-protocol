//! Site monitoring (N5, idn-site-manager.md §SM.7.2): the machines' clocks and network links from
//! their reports, every stream from the site's own Discovery Server (the monitoring
//! channel, idn-extensions.md §E.5.1), an event in the site's journal (`crate::journal`)
//! when something goes wrong and again when it is right, one when a machine's version starts
//! or stops working with this Site Manager (`compat_changed`), and the same as metrics for a
//! Prometheus-style collector on the site's network (`GET /metrics`, with a token).

use crate::journal::CLOCK_UNLOCKED;
use crate::link::server::compat::RANGE;
use idn_authority::{Authority, NodeReport};
use idn_common::sync::LockOk as _;
use idn_open_protocol::discovery::{Device, DeviceKind, Monitor};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A clock this far off the site's time is alerted (1 ms: a frame is 16–40).
pub const OFFSET_ALERT_NS: f64 = 1_000_000.0;
/// A clock not locked for this long is alerted.
pub const UNLOCKED_ALERT: Duration = Duration::from_secs(30);
/// After a start, the roll-up's problems become events only after this long (the machines
/// reconnect first).
pub const SETTLE: Duration = Duration::from_secs(30);
/// A stream losing more than this share of its pictures over the last minute is alerted.
pub const LOSS_ALERT: f64 = 0.01;

/// Links remembered as seen up at most, a machine: past it, those its report no longer has
/// are let go of.
const MOST_LINKS: usize = 256;

/// What is wrong now, by what it is about (so each is alerted once as it starts and
/// once as it ends).
type Conditions = BTreeMap<String, Wrong>;

/// One thing wrong.
#[derive(Debug, Clone, Default)]
struct Wrong {
    /// The machine it is on, by fingerprint, and its name (both empty for a stream's).
    fp: String,
    name: String,
    text: String,
    /// The clock's state, for a clock not locked.
    state: Option<String>,
}

/// The watcher: the monitoring channel's devices, each stream's recent counters, and
/// what was last alerted.
pub struct Watch {
    monitor: Option<Monitor>,
    /// When it started: the roll-up's events wait [`SETTLE`] (the machines reconnect
    /// after a restart; none is "offline" for that).
    started: Instant,
    state: Mutex<WatchState>,
    /// The site's one event log (`crate::journal`).
    pub events: crate::journal::Journal,
    /// What the link knows of the machines (the roll-up's and the machine list's: one
    /// connected there is never `offline`).
    pub(crate) linked: crate::machines::Linked,
}

#[derive(Default)]
struct WatchState {
    /// Receivers' (received, lost) samples, the last minute's, by device id.
    samples: BTreeMap<String, VecDeque<(Instant, u64, u64)>>,
    /// Since when each machine's clock has been unlocked, by fingerprint.
    unlocked_since: BTreeMap<String, Instant>,
    /// The network cards' links seen up since this Site Manager started, by fingerprint: only
    /// these are told as down (a spare port never in use isn't wrong). In memory only: after a
    /// restart a link must be seen up once before its going down is told.
    links_up: BTreeMap<String, BTreeSet<String>>,
    /// What was alerted as wrong and not yet as right, by key.
    alerted: Conditions,
    /// The roll-up's problems last round (idn-site-manager.md §SM.7.4), as
    /// `fingerprint/problem`, with the machine's name and since when: its ending says both.
    attention: BTreeMap<String, (Value, Instant)>,
    /// The join codes waiting last round, by id; and those used or burned since (§E.10.10):
    /// one gone otherwise expired.
    codes: BTreeSet<u64>,
    pub(crate) codes_ended: BTreeSet<u64>,
}

impl Watch {
    /// Watches the Discovery Server at `ds_port` on this machine (the Site Manager's own);
    /// what it tells goes into `events`, the site's journal. A monitor that can't start is
    /// said, after `log_name` when there is one (the link server's `Config::log_name`).
    pub fn start(
        ds_port: u16,
        events: crate::journal::Journal,
        log_name: Option<&str>,
    ) -> Arc<Watch> {
        let monitor = match Monitor::start(&format!("127.0.0.1:{ds_port}")) {
            Ok(m) => Some(m),
            Err(e) => {
                crate::link::server::log_as(log_name, &format!("site monitoring: {e}"));
                None
            }
        };
        Arc::new(Watch {
            monitor,
            started: Instant::now(),
            state: Mutex::default(),
            events,
            linked: Default::default(),
        })
    }

    /// Every device on the monitoring channel now.
    pub fn devices(&self) -> Vec<Device> {
        self.monitor
            .as_ref()
            .map(|m| m.devices())
            .unwrap_or_default()
    }

    /// One round (every few seconds): samples the streams, and tells what changed.
    /// `topic_of`: a machine's level as an MQTT topic, for one with no link record.
    pub fn tick(&self, a: &Authority, topic_of: &dyn Fn(&str) -> Option<String>) {
        let reports = a.node_reports();
        let devices = self.devices();
        let linked = self.linked.now();
        let now = Instant::now();
        let mut st = self.state.lock_ok();
        for d in devices.iter().filter(|d| d.kind == DeviceKind::Receiver) {
            if let (Some(rx), Some(lost)) = (
                counter(d, "x-idn-frames-received"),
                counter(d, "x-idn-frames-lost"),
            ) {
                let q = st.samples.entry(d.id.clone()).or_default();
                q.push_back((now, rx, lost));
                while q
                    .front()
                    .is_some_and(|(t, _, _)| now.duration_since(*t) > Duration::from_secs(60))
                {
                    q.pop_front();
                }
            }
        }
        let ids: BTreeSet<&str> = devices.iter().map(|d| d.id.as_str()).collect();
        st.samples.retain(|k, _| ids.contains(k.as_str()));
        let mut now_wrong = Conditions::new();
        for r in &reports {
            let machine = crate::machines::name_of_report(a, r, &linked);
            if let Some(c) = r.report.child("clock") {
                let unlocked = clock_unlocked(c);
                if unlocked {
                    st.unlocked_since
                        .entry(r.fingerprint.clone())
                        .or_insert(now);
                } else {
                    st.unlocked_since.remove(&r.fingerprint);
                }
                let long = st
                    .unlocked_since
                    .get(&r.fingerprint)
                    .is_some_and(|t| now.duration_since(*t) >= UNLOCKED_ALERT);
                for (k, text) in clock_conditions(&machine, c, long) {
                    now_wrong.insert(
                        format!("{}/{k}", r.fingerprint),
                        Wrong {
                            fp: r.fingerprint.clone(),
                            name: machine.clone(),
                            text,
                            state: c
                                .attr("state")
                                .filter(|_| k == "clock-unlocked")
                                .map(str::to_owned),
                        },
                    );
                }
            }
            let up = st.links_up.entry(r.fingerprint.clone()).or_default();
            see_links_up(up, &r.report);
            for (k, text) in link_conditions(&machine, &r.report, up) {
                now_wrong.insert(
                    format!("{}/{k}", r.fingerprint),
                    Wrong {
                        fp: r.fingerprint.clone(),
                        name: machine.clone(),
                        text,
                        state: None,
                    },
                );
            }
        }
        for d in devices.iter().filter(|d| d.kind == DeviceKind::Receiver) {
            if let Some(share) = st
                .samples
                .get(&d.id)
                .and_then(loss_share)
                .filter(|s| *s > LOSS_ALERT)
            {
                now_wrong.insert(
                    format!("stream/{}", d.name),
                    Wrong {
                        text: format!(
                            "{} loses {:.1}% of its pictures from {} (the last minute)",
                            d.name,
                            share * 100.0,
                            d.receiving_from().unwrap_or("its source")
                        ),
                        ..Default::default()
                    },
                );
            }
        }
        // A machine not reporting now (switched off, its cable out) hasn't put anything
        // right: what was wrong with it stays so, not "right again". One the site no
        // longer has (revoked, removed) is let go quietly.
        let reporting: BTreeSet<&str> = reports.iter().map(|r| r.fingerprint.as_str()).collect();
        let members: BTreeSet<String> = a
            .devices()
            .into_iter()
            .filter(|d| !d.revoked)
            .map(|d| d.fingerprint)
            .collect();
        st.links_up
            .retain(|fp, _| members.contains(fp) || reporting.contains(fp.as_str()));
        let held: Vec<(String, Wrong)> = st
            .alerted
            .iter()
            .filter(|(_, w)| !w.fp.is_empty() && !reporting.contains(w.fp.as_str()))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for (k, v) in held {
            if members.contains(&v.fp) {
                now_wrong.entry(k).or_insert(v);
            } else {
                st.alerted.remove(&k);
            }
        }
        // Nor has a stream not measured now: held while its receiver is still listed (its
        // counters still, too few pictures), let go quietly once it has left the channel
        // (its machine off). Only one measured below the line is right again (
        // a lossy stream whose machine went off was told "right again").
        let streams: Vec<(String, Wrong)> = st
            .alerted
            .iter()
            .filter(|(k, w)| w.fp.is_empty() && k.starts_with("stream/"))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for (k, v) in streams {
            let name = &k["stream/".len()..];
            let receiver = devices
                .iter()
                .find(|d| d.kind == DeviceKind::Receiver && d.name == name);
            match receiver {
                None => {
                    st.alerted.remove(&k);
                }
                Some(d) if st.samples.get(&d.id).and_then(loss_share).is_none() => {
                    now_wrong.entry(k).or_insert(v);
                }
                Some(_) => {}
            }
        }
        // Started: told as warnings; ended: as ok, with what it was. The clock's is told by
        // the machine's Node too: one entry for both (`Journal::outage`).
        for (k, w) in &now_wrong {
            if !st.alerted.contains_key(k) {
                self.condition(k, w, false);
            }
        }
        for (k, w) in &st.alerted {
            if !now_wrong.contains_key(k) {
                self.condition(k, w, true);
            }
        }
        st.alerted = now_wrong;
        self.clocks_right_again(a, &st, &reports, &linked);
        self.attention_events(&mut st, a, &reports);
        self.version_events(a, &reports, topic_of);
        self.code_events(&mut st, a);
    }

    /// The condition `w` (`key`: [`condition_event`]) starting, or ending (`over`).
    fn condition(&self, key: &str, w: &Wrong, over: bool) {
        let ev = condition_event(key, w, over);
        if ev["event"] == CLOCK_UNLOCKED {
            self.events.outage(ev);
        } else {
            self.events.put(ev);
        }
    }

    /// A clock's outage told by its machine whose end never came (the Node stopped before
    /// it was right again), over by what the machine reports now.
    fn clocks_right_again(
        &self,
        a: &Authority,
        st: &WatchState,
        reports: &[NodeReport],
        linked: &crate::machines::LinkSides,
    ) {
        for fp in self
            .events
            .out_for(CLOCK_UNLOCKED, UNLOCKED_ALERT.as_secs())
        {
            let key = format!("{fp}/clock-unlocked");
            let Some(r) = reports.iter().find(|r| r.fingerprint == fp) else {
                continue;
            };
            let Some(c) = r.report.child("clock") else {
                continue;
            };
            if clock_unlocked(c) || st.alerted.contains_key(&key) {
                continue;
            }
            let name = crate::machines::name_of_report(a, r, linked);
            let w = Wrong {
                text: format!("{name}: the site clock isn't locked"),
                name,
                state: None,
                fp,
            };
            self.condition(&key, &w, true);
        }
    }

    /// The machines whose version started or stopped working with this Site Manager
    /// (`compat_changed`): each version looked at once, as the machine's report says it, or
    /// its link's hello while it is connected there. At the first round after this Site
    /// Manager was updated to work with other versions, every machine's last known one is
    /// looked at again. (Only a machine's own update was told.)
    fn version_events(
        &self,
        a: &Authority,
        reports: &[NodeReport],
        topic_of: &dyn Fn(&str) -> Option<String>,
    ) {
        let sides = self.linked.now();
        let before = self.events.range_before(&RANGE);
        for d in a.devices().into_iter().filter(|d| !d.revoked) {
            let fp = d.fingerprint.as_str();
            let known = before.and_then(|_| self.events.version_of(fp));
            let report = reports
                .iter()
                .find(|r| r.fingerprint == fp)
                .map(|r| &*r.report);
            let side = sides.get(fp);
            let Some(version) = report
                .and_then(|r| r.attr("version"))
                .filter(|v| !v.is_empty())
                .or_else(|| {
                    side.filter(|s| s.online && !s.version.is_empty())
                        .map(|s| s.version.as_str())
                })
                .or(known.as_deref())
            else {
                continue;
            };
            let was = match self.events.machine_version(fp, version) {
                Some(was) => was,
                None if before.is_some() => version.to_owned(),
                None => continue,
            };
            let name = crate::machines::name_now(
                report.and_then(crate::machines::reported_name),
                side.and_then(|s| s.record["name"].as_str()),
                &d.name,
            );
            let topic = side
                .and_then(|s| s.record["topic"].as_str())
                .filter(|t| !t.is_empty())
                .map(str::to_owned)
                .or_else(|| topic_of(fp))
                .or_else(|| idn_mqtt::topic::machine_level(name));
            let changed = crate::link::server::Versioned {
                fingerprint: fp,
                topic: topic.as_deref(),
                name,
                tags: &crate::machines::tags_of(fp, side, &self.linked.lan_tags()),
                was: &was,
                version,
            }
            .event(&before.unwrap_or(RANGE));
            if let Some(ev) = changed {
                self.events.put(ev);
            }
        }
        self.events.range_seen(&RANGE);
    }

    /// The roll-up's problems starting and ending (idn-site-manager.md §SM.7.4) as typed events, but the
    /// clock's (the conditions above say it), the Node's own (its Node sent them), a version
    /// that doesn't work here ([`Self::version_events`] tells it as it changes) and
    /// `offline`: a machine's going and coming back are its `offline` and `online`
    /// ([`Journal::connected`](crate::journal::Journal::connected)). Those problems stay in
    /// the roll-up, for the status.
    fn attention_events(&self, st: &mut WatchState, a: &Authority, reports: &[NodeReport]) {
        if self.started.elapsed() < SETTLE {
            return;
        }
        let roll = crate::attention::rollup(
            &a.devices(),
            reports,
            &self.linked.now(),
            &crate::attention::own_version(),
            &Value::Null,
        );
        let mut now = BTreeMap::new();
        let mut first = BTreeMap::new();
        for m in roll["attention"].as_array().into_iter().flatten() {
            let fp = m["fingerprint"].as_str().unwrap_or("");
            for p in m["problems"].as_array().into_iter().flatten() {
                let name = p["problem"].as_str().unwrap_or("");
                if !matches!(
                    name,
                    "service_failed" | "update_failed" | "update_rolled_back"
                ) {
                    continue;
                }
                let key = format!("{fp}/{name}");
                let since = match st.attention.get(&key) {
                    Some((_, since)) => *since,
                    None => {
                        first.insert(
                            key.clone(),
                            (fp.to_owned(), m["machine"].clone(), p.clone()),
                        );
                        Instant::now()
                    }
                };
                now.insert(key, (m["machine"].clone(), since));
            }
        }
        for (_, (fp, machine, p)) in first {
            let mut f = p.clone();
            if let Some(o) = f.as_object_mut() {
                for k in ["problem", "level", "text"] {
                    o.remove(k);
                }
            }
            f["fingerprint"] = json!(fp);
            f["name"] = machine.clone();
            f["machine"] = machine;
            self.events.emit(
                p["problem"].as_str().unwrap_or(""),
                p["level"].as_str().unwrap_or("warning"),
                p["text"].as_str().unwrap_or(""),
                f,
            );
        }
        // Ended: with the machine, as its start was (it read "offline: over", no machine).
        for (key, (machine, since)) in &st.attention {
            if now.contains_key(key) {
                continue;
            }
            let (fp, name) = key.split_once('/').unwrap_or(("", key));
            let who = machine.as_str().filter(|m| !m.is_empty()).unwrap_or(fp);
            self.events.emit(
                name,
                "ok",
                &problem_over_text(name, who, since.elapsed().as_secs()),
                json!({"fingerprint": fp, "machine": machine, "name": machine, "over": true}),
            );
        }
        st.attention = now;
    }

    /// A join code that left the list neither used nor burned expired (§E.10.10).
    fn code_events(&self, st: &mut WatchState, a: &Authority) {
        let now: BTreeSet<u64> = a.join_codes().iter().map(|c| c.id).collect();
        for id in st.codes.difference(&now) {
            if !st.codes_ended.contains(id) {
                self.events.emit(
                    "join_code_expired",
                    "info",
                    &format!("join code {id} expired unused"),
                    json!({"id": id}),
                );
            }
        }
        st.codes_ended.retain(|id| now.contains(id));
        st.codes = now;
    }

    /// A join code used or burned (the authority's event): not "expired" when it leaves.
    pub fn code_ended(&self, id: u64) {
        self.state.lock_ok().codes_ended.insert(id);
    }

    /// The streams as the panel shows them: each receiver (an input somewhere) and each
    /// source with its live values.
    pub fn streams_json(&self) -> Value {
        let st = self.state.lock_ok();
        let mut rx = Vec::new();
        let mut tx = Vec::new();
        for d in self.devices() {
            match d.kind {
                DeviceKind::Receiver => rx.push(json!({
                    "name": d.name,
                    "source": d.receiving_from(),
                    "connected": d.connected(),
                    "fps": d.fps(),
                    "received": counter(&d, "x-idn-frames-received"),
                    "lost": counter(&d, "x-idn-frames-lost"),
                    "dropped": counter(&d, "x-idn-frames-dropped"),
                    "loss_pct": st.samples.get(&d.id).and_then(loss_share).map(|s| (s * 1000.0).round() / 10.0),
                    "rtt_ms": d.rtt_ms(),
                    "transport": d.get("x-idn-transport"),
                    "encrypted": d.encrypted(),
                })),
                DeviceKind::Source => tx.push(json!({
                    "name": d.name,
                    "fps": d.fps(),
                    "receivers": counter(&d, "connected-receivers"),
                    "skipped": counter(&d, "x-idn-frames-skipped"),
                })),
            }
        }
        json!({"reachable": self.monitor.is_some(), "receivers": rx, "sources": tx})
    }

    /// The site as metrics (Prometheus text format, version 0.0.4).
    pub fn metrics(&self, a: &Authority) -> String {
        // (One name for a machine in every series, the machine list's.)
        let linked = self.linked.now();
        let reports = crate::machines::named(a, &linked, a.node_reports());
        let st = self.state.lock_ok();
        let mut m = Metrics::default();
        for d in a.devices() {
            let r = reports.iter().find(|r| r.fingerprint == d.fingerprint);
            let machine = crate::machines::name_now(
                r.and_then(|r| r.report.attr("name")),
                linked
                    .get(&d.fingerprint)
                    .and_then(|l| l.record["name"].as_str()),
                &d.name,
            );
            // (As the machine list's `online`: over the LAN's trust connection or the link.
            // It went by the report alone, and said 0 for every machine on the link only.)
            let link = linked.get(&d.fingerprint);
            let online = !crate::machines::connections(r.is_some(), link).is_empty();
            m.put(
                "idn_machine_online",
                "Whether the machine is connected to the Site Manager (on the LAN or by its link)",
                &[("machine", machine), ("fingerprint", &d.fingerprint)],
                online as u8 as f64,
            );
        }
        for r in &reports {
            put_machine(&mut m, r);
        }
        for d in self.devices() {
            put_stream(&mut m, &d, st.samples.get(&d.id).and_then(loss_share));
        }
        m.text()
    }
}

/// A site-monitoring condition as a typed event: its key's kind (`clock-unlocked` →
/// `clock_unlocked`, `link-down/eth0` → `link_down` with `link`, `stream/NAME` →
/// `stream_loss` with `stream`). A warning as it starts, `ok` as it ends (`over`).
fn condition_event(key: &str, w: &Wrong, over: bool) -> Value {
    let rest = key.strip_prefix(&format!("{}/", w.fp)).unwrap_or(key);
    let (kind, what) = rest.split_once('/').unwrap_or((rest, ""));
    let (name, field) = match kind {
        "stream" => ("stream_loss", "stream"),
        k => (k, "link"),
    };
    let mut f = json!({"fingerprint": w.fp});
    if !w.name.is_empty() {
        f["name"] = json!(w.name);
    }
    if let Some(s) = w.state.as_ref().filter(|_| !over) {
        f["state"] = json!(s);
    }
    if !what.is_empty() {
        f[field] = json!(what);
    }
    let (level, text) = if over {
        f["over"] = json!(true);
        ("ok", format!("right again: {}", w.text))
    } else {
        ("warning", w.text.clone())
    };
    idn_web::problems::event(&name.replace('-', "_"), level, &text, f)
}

/// The text of a roll-up problem `name` of machine `who` ending after `secs` seconds:
/// "Lobby: the failed update cleared after 3 min".
fn problem_over_text(name: &str, who: &str, secs: u64) -> String {
    let after = if secs < 120 {
        format!("{secs} s")
    } else if secs < 2 * 3600 {
        format!("{} min", secs / 60)
    } else {
        format!("{} h", secs / 3600)
    };
    let what = match name {
        "service_failed" => "the failed service",
        "update_failed" => "the failed update",
        "update_rolled_back" => "the rolled-back update",
        other => other,
    };
    format!("{who}: {what} cleared after {after}")
}

/// A device's whole-number property.
fn counter(d: &Device, k: &str) -> Option<u64> {
    d.get(k).and_then(|v| v.trim().parse().ok())
}

/// The share of pictures lost over the samples (lost / (received + lost)), once they span
/// some pictures.
fn loss_share(q: &VecDeque<(Instant, u64, u64)>) -> Option<f64> {
    let (first, last) = (q.front()?, q.back()?);
    let rx = last.1.saturating_sub(first.1);
    let lost = last.2.saturating_sub(first.2);
    (rx + lost >= 30).then(|| lost as f64 / (rx + lost) as f64)
}

/// Whether the clock of a `<clock>` element runs without its lock.
pub(crate) fn clock_unlocked(c: &idn_open_protocol::xml::Element) -> bool {
    let locked = c.attr("locked") == Some("true");
    idn_open_protocol::node::clock::runs_unlocked(c.attr("state").unwrap_or(""), locked)
}

/// A machine's clock's wrong conditions: not locked for long, or too far off.
pub fn clock_conditions(
    machine: &str,
    c: &idn_open_protocol::xml::Element,
    unlocked_long: bool,
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if unlocked_long {
        out.push((
            "clock-unlocked".into(),
            format!("{machine}: the site clock isn't locked"),
        ));
    }
    if c.attr("locked") == Some("true")
        && let Some(o) = c.attr("offset_ns").and_then(|o| o.parse::<f64>().ok())
        && o.abs() > OFFSET_ALERT_NS
    {
        out.push((
            "clock-offset".into(),
            format!("{machine}: the site clock is {:.2} ms off", o / 1e6),
        ));
    }
    out
}

/// The links of a machine's report that are watched: network cards only. Container bridges
/// and tunnels are often down by design (11 Docker bridges alerted on the lab host).
fn cards(
    report: &idn_open_protocol::xml::Element,
) -> impl Iterator<Item = (&str, &idn_open_protocol::xml::Element)> {
    report
        .child("links")
        .into_iter()
        .flat_map(|e| e.children_named("link"))
        .filter(|l| l.attr("physical") == Some("true"))
        .map(|l| (l.attr("name").unwrap_or(""), l))
}

/// Puts the links a machine's report has as up into `seen`, those of it seen up so far.
fn see_links_up(seen: &mut BTreeSet<String>, report: &idn_open_protocol::xml::Element) {
    for (name, l) in cards(report) {
        if l.attr("up") == Some("true") && !seen.contains(name) {
            if seen.len() >= MOST_LINKS {
                seen.retain(|s| cards(report).any(|(n, _)| n == s));
            }
            if seen.len() < MOST_LINKS {
                seen.insert(name.to_owned());
            }
        }
    }
}

/// A machine's links' wrong conditions: down (one of `seen_up`, the links seen up since the
/// Site Manager started: one never up is a port not in use), or under a gigabit where the
/// system says its speed (a cable or switch port fallen back).
pub fn link_conditions(
    machine: &str,
    report: &idn_open_protocol::xml::Element,
    seen_up: &BTreeSet<String>,
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (name, l) in cards(report) {
        if l.attr("up") == Some("false") {
            if seen_up.contains(name) {
                out.push((
                    format!("link-down/{name}"),
                    format!("{machine}: network link {name} is down"),
                ));
            }
        } else if let Some(s) = l.attr("speed_mbps").and_then(|s| s.parse::<u64>().ok())
            && s < 1000
        {
            out.push((
                format!("link-slow/{name}"),
                format!("{machine}: network link {name} runs at {s} Mbit/s (under a gigabit)"),
            ));
        }
    }
    out
}

/// A stream's end as metrics: a receiver's counters (`loss`: its share of pictures lost
/// over the last minute) or a source's.
fn put_stream(m: &mut Metrics, d: &Device, loss: Option<f64>) {
    match d.kind {
        DeviceKind::Receiver => {
            let l = [
                ("receiver", d.name.as_str()),
                ("source", d.receiving_from().unwrap_or("")),
            ];
            m.put(
                "idn_stream_connected",
                "Whether the input is connected to its source",
                &l,
                d.connected() as u8 as f64,
            );
            if let Some(v) = d.fps() {
                m.put("idn_stream_fps", "Pictures a second received", &l, v);
            }
            if let Some(v) = counter(d, "x-idn-frames-received") {
                m.put(
                    "idn_stream_frames_received_total",
                    "Pictures received",
                    &l,
                    v as f64,
                );
            }
            if let Some(v) = counter(d, "x-idn-frames-lost") {
                m.put(
                    "idn_stream_frames_lost_total",
                    "Pictures lost on the way after repair (UDP, multicast), and NDI|HX pictures held back for it",
                    &l,
                    v as f64,
                );
            }
            if let Some(v) = counter(d, "x-idn-frames-dropped") {
                m.put(
                    "idn_stream_frames_dropped_total",
                    "Pictures dropped by a slow receiving program",
                    &l,
                    v as f64,
                );
            }
            if let Some(v) = d.rtt_ms() {
                m.put("idn_stream_rtt_ms", "Round-trip time to the source", &l, v);
            }
            if let Some(s) = loss {
                m.put(
                    "idn_stream_loss_ratio_1m",
                    "Share of pictures lost over the last minute",
                    &l,
                    s,
                );
            }
        }
        DeviceKind::Source => {
            let l = [("source", d.name.as_str())];
            if let Some(v) = d.fps() {
                m.put("idn_source_fps", "Pictures a second sent", &l, v);
            }
            if let Some(v) = counter(d, "connected-receivers") {
                m.put("idn_source_receivers", "Receivers connected", &l, v as f64);
            }
            if let Some(v) = counter(d, "x-idn-frames-skipped") {
                m.put(
                    "idn_source_frames_skipped_total",
                    "Pictures the source did not send, or gave up sending, to receivers that were behind",
                    &l,
                    v as f64,
                );
            }
        }
    }
}

/// One machine's clock and links as metrics (`r` under its machine's name in the site).
fn put_machine(m: &mut Metrics, r: &NodeReport) {
    let machine = r.report.attr("name").unwrap_or("");
    let base = [
        ("machine", machine),
        ("fingerprint", r.fingerprint.as_str()),
    ];
    if let Some(c) = r.report.child("clock")
        && !matches!(c.attr("state"), Some("off") | None)
    {
        m.put(
            "idn_clock_locked",
            "Whether the site clock is locked",
            &base,
            (c.attr("locked") == Some("true")) as u8 as f64,
        );
        for (k, name, help) in [
            (
                "offset_ns",
                "idn_clock_offset_ns",
                "The clock's offset from the site's time",
            ),
            (
                "delay_ns",
                "idn_clock_delay_ns",
                "The path delay to the clock's leader",
            ),
            (
                "jitter_ns",
                "idn_clock_jitter_ns",
                "The offset's standard deviation over the last minute",
            ),
        ] {
            if let Some(v) = c.attr(k).and_then(|v| v.parse::<f64>().ok()) {
                m.put(name, help, &base, v);
            }
        }
    }
    for l in r
        .report
        .child("links")
        .into_iter()
        .flat_map(|e| e.children_named("link"))
    {
        let lab = [
            ("machine", machine),
            ("fingerprint", r.fingerprint.as_str()),
            ("link", l.attr("name").unwrap_or("")),
        ];
        m.put(
            "idn_link_up",
            "Whether the network link is up",
            &lab,
            (l.attr("up") == Some("true")) as u8 as f64,
        );
        if let Some(v) = l.attr("speed_mbps").and_then(|v| v.parse::<f64>().ok()) {
            m.put("idn_link_speed_mbps", "The network link's speed", &lab, v);
        }
    }
}

/// Metrics gathered by name, written in the Prometheus text format.
#[derive(Default)]
struct Metrics {
    by_name: BTreeMap<&'static str, (&'static str, Vec<String>)>,
}

impl Metrics {
    fn put(&mut self, name: &'static str, help: &'static str, labels: &[(&str, &str)], v: f64) {
        let esc = |s: &str| {
            s.replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('\n', "\\n")
        };
        let l: Vec<String> = labels
            .iter()
            .map(|(k, v)| format!("{k}=\"{}\"", esc(v)))
            .collect();
        self.by_name
            .entry(name)
            .or_insert((help, Vec::new()))
            .1
            .push(format!("{name}{{{}}} {v}", l.join(",")));
    }

    fn text(&self) -> String {
        let mut out = String::new();
        for (name, (help, lines)) in &self.by_name {
            out += &format!("# HELP {name} {help}\n# TYPE {name} gauge\n");
            for l in lines {
                out += l;
                out.push('\n');
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_open_protocol::xml::Element;

    /// A roll-up problem's ending names the machine and reads plainly (it read
    /// "offline: over", no machine).
    #[test]
    fn a_problem_ending_names_the_machine() {
        assert_eq!(
            problem_over_text("update_rolled_back", "Lobby", 12),
            "Lobby: the rolled-back update cleared after 12 s"
        );
        assert_eq!(
            problem_over_text("update_failed", "Lobby", 180),
            "Lobby: the failed update cleared after 3 min"
        );
        assert_eq!(
            problem_over_text("service_failed", "ab12", 3 * 3600),
            "ab12: the failed service cleared after 3 h"
        );
    }

    /// A condition's event: the machine's fingerprint and name, the clock's state, and at
    /// its end what it was; a stream's has no machine.
    #[test]
    fn a_conditions_event_names_the_machine() {
        let w = Wrong {
            fp: "ab".into(),
            name: "Lobby".into(),
            text: "Lobby: the site clock isn't locked".into(),
            state: Some("listening".into()),
        };
        let e = condition_event("ab/clock-unlocked", &w, false);
        assert_eq!(
            (&e["event"], &e["level"]),
            (&json!("clock_unlocked"), &json!("warning"))
        );
        assert_eq!(
            (&e["fingerprint"], &e["name"]),
            (&json!("ab"), &json!("Lobby"))
        );
        assert_eq!(e["state"], "listening");
        assert!(e.get("over").is_none());
        let e = condition_event("ab/clock-unlocked", &w, true);
        assert!(e.get("state").is_none(), "{e}");
        let e = condition_event("ab/link-down/eth0", &Wrong { state: None, ..w }, true);
        assert_eq!(
            (&e["event"], &e["link"]),
            (&json!("link_down"), &json!("eth0"))
        );
        assert_eq!((&e["level"], &e["over"]), (&json!("ok"), &json!(true)));
        assert!(e["text"].as_str().unwrap().starts_with("right again: "));
        let stream = Wrong {
            text: "t".into(),
            ..Default::default()
        };
        let e = condition_event("stream/Cam 1", &stream, false);
        assert_eq!(
            (&e["event"], &e["stream"]),
            (&json!("stream_loss"), &json!("Cam 1"))
        );
        assert!(e.get("name").is_none());
    }

    #[test]
    fn a_clock_far_off_or_long_unlocked_is_wrong() {
        let ok = Element::new("clock")
            .with_attr("state", "slave")
            .with_attr("locked", "true")
            .with_attr("offset_ns", "2500");
        assert!(clock_conditions("BOOTH", &ok, false).is_empty());
        let off = Element::new("clock")
            .with_attr("state", "slave")
            .with_attr("locked", "true")
            .with_attr("offset_ns", "-1500000");
        let c = clock_conditions("BOOTH", &off, false);
        assert_eq!(c.len(), 1);
        assert!(c[0].1.contains("1.50 ms off"), "{c:?}");
        let unlocked = Element::new("clock")
            .with_attr("state", "listening")
            .with_attr("locked", "false");
        assert!(clock_unlocked(&unlocked));
        assert_eq!(
            clock_conditions("BOOTH", &unlocked, true)[0].0,
            "clock-unlocked"
        );
        assert!(!clock_unlocked(
            &Element::new("clock").with_attr("state", "off")
        ));
    }

    #[test]
    fn a_link_down_or_slow_is_wrong() {
        let r = Element::new("report").with_child(
            Element::new("links")
                .with_child(
                    Element::new("link")
                        .with_attr("name", "eth0")
                        .with_attr("physical", "true")
                        .with_attr("up", "true")
                        .with_attr("speed_mbps", "1000"),
                )
                .with_child(
                    Element::new("link")
                        .with_attr("name", "eth1")
                        .with_attr("physical", "true")
                        .with_attr("up", "true")
                        .with_attr("speed_mbps", "100"),
                )
                .with_child(
                    Element::new("link")
                        .with_attr("name", "wlan0")
                        .with_attr("physical", "true")
                        .with_attr("up", "false"),
                )
                // Virtual links aren't watched.
                .with_child(
                    Element::new("link")
                        .with_attr("name", "vpn0")
                        .with_attr("up", "false")
                        .with_attr("physical", "false"),
                )
                .with_child(
                    Element::new("link")
                        .with_attr("name", "docker0")
                        .with_attr("up", "false")
                        .with_attr("physical", "false"),
                ),
        );
        let c = link_conditions("BOOTH", &r, &["wlan0".to_owned()].into());
        let keys: Vec<&str> = c.iter().map(|x| x.0.as_str()).collect();
        assert_eq!(keys, ["link-slow/eth1", "link-down/wlan0"]);
    }

    /// A report with these network cards' links, each up or down.
    fn links(l: &[(&str, bool)]) -> Element {
        let mut e = Element::new("links");
        for (name, up) in l {
            e = e.with_child(
                Element::new("link")
                    .with_attr("name", name)
                    .with_attr("physical", "true")
                    .with_attr("up", if *up { "true" } else { "false" }),
            );
        }
        Element::new("report").with_child(e)
    }

    /// The links told as down after each of a machine's reports, one after the other.
    fn told_down(seen: &mut BTreeSet<String>, reports: &[Element]) -> Vec<Vec<String>> {
        reports
            .iter()
            .map(|r| {
                see_links_up(seen, r);
                link_conditions("BOOTH", r, seen)
                    .into_iter()
                    .map(|(k, _)| k)
                    .collect()
            })
            .collect()
    }

    #[test]
    fn a_link_never_seen_up_is_not_told_as_down() {
        let spare = links(&[("eth0", true), ("wlan0", false)]);
        let told = told_down(&mut BTreeSet::new(), &[spare.clone(), spare]);
        assert!(told.iter().all(Vec::is_empty), "{told:?}");
    }

    #[test]
    fn a_link_seen_up_is_told_as_down() {
        let (up, down) = (links(&[("eth0", true)]), links(&[("eth0", false)]));
        let told = told_down(&mut BTreeSet::new(), &[up.clone(), down.clone()]);
        assert_eq!(told, [vec![], vec!["link-down/eth0".to_owned()]]);
        // Down at first: from its first time up on.
        let told = told_down(&mut BTreeSet::new(), &[down.clone(), up, down]);
        assert_eq!(told, [vec![], vec![], vec!["link-down/eth0".to_owned()]]);
    }

    /// A link seen up on one machine says nothing of another machine's of that name.
    #[test]
    fn links_of_one_name_are_told_apart_by_machine() {
        let (up, down) = (links(&[("eth0", true)]), links(&[("eth0", false)]));
        let mut st = WatchState::default();
        let mut round = |fp: &str, r: &Element| {
            told_down(
                st.links_up.entry(fp.to_owned()).or_default(),
                std::slice::from_ref(r),
            )
            .concat()
        };
        assert!(round("ab", &up).is_empty());
        assert!(round("cd", &down).is_empty());
        assert_eq!(round("ab", &down), ["link-down/eth0"]);
        assert!(round("cd", &down).is_empty());
    }

    /// The links remembered are bounded; those the machine still has are the ones kept.
    #[test]
    fn the_links_seen_up_are_bounded() {
        let mut seen = BTreeSet::new();
        for n in 0..MOST_LINKS + 10 {
            see_links_up(
                &mut seen,
                &links(&[("eth0", true), (format!("usb{n}").as_str(), true)]),
            );
            assert!(seen.len() <= MOST_LINKS);
        }
        assert!(seen.contains("eth0"));
        assert!(seen.contains(&format!("usb{}", MOST_LINKS + 9)));
    }

    #[test]
    fn loss_is_a_share_of_the_last_minutes_pictures() {
        let t = Instant::now();
        let q: VecDeque<_> = [(t, 1000, 0), (t, 1990, 10)].into();
        assert_eq!(loss_share(&q), Some(0.01));
        let few: VecDeque<_> = [(t, 0, 0), (t, 10, 1)].into();
        assert_eq!(loss_share(&few), None, "too few pictures to tell");
    }

    #[test]
    fn metrics_are_prometheus_text_with_labels_escaped() {
        let mut m = Metrics::default();
        m.put("idn_x", "Help", &[("machine", "A \"B\"")], 1.5);
        m.put("idn_x", "Help", &[("machine", "C")], 2.0);
        assert_eq!(
            m.text(),
            "# HELP idn_x Help\n# TYPE idn_x gauge\nidn_x{machine=\"A \\\"B\\\"\"} 1.5\nidn_x{machine=\"C\"} 2\n"
        );
    }

    /// What was lost on the way, what a slow program dropped and what the source skipped are
    /// each a count of their own (the dropped one had the lost ones in it, and the skipped
    /// ones were nowhere).
    #[test]
    fn lost_dropped_and_skipped_pictures_are_told_apart() {
        let device = |kind, name: &str, p: &[(&str, &str)]| {
            let mut d = Device::new(kind, name);
            d.properties = p
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect();
            d
        };
        let mut m = Metrics::default();
        put_stream(
            &mut m,
            &device(
                DeviceKind::Receiver,
                "LOBBY (In)",
                &[
                    ("source-name", "BOOTH (Cam)"),
                    ("x-idn-frames-received", "952"),
                    ("x-idn-frames-lost", "4"),
                    ("x-idn-frames-dropped", "2"),
                ],
            ),
            Some(0.25),
        );
        put_stream(
            &mut m,
            &device(
                DeviceKind::Source,
                "BOOTH (Cam)",
                &[("x-idn-frames-skipped", "1298")],
            ),
            None,
        );
        let t = m.text();
        for line in [
            "idn_stream_frames_received_total{receiver=\"LOBBY (In)\",source=\"BOOTH (Cam)\"} 952\n",
            "idn_stream_frames_lost_total{receiver=\"LOBBY (In)\",source=\"BOOTH (Cam)\"} 4\n",
            "idn_stream_frames_dropped_total{receiver=\"LOBBY (In)\",source=\"BOOTH (Cam)\"} 2\n",
            "idn_source_frames_skipped_total{source=\"BOOTH (Cam)\"} 1298\n",
        ] {
            assert!(t.contains(line), "{line}{t}");
        }
    }
}
