//! The site's MQTT broker (idn-site-manager.md §SM.6): where the site's state and outside
//! systems (Companion, Home Assistant, Node-RED, a lighting or building controller, a
//! plant's application) meet. IDN's own programs are driven through their API, never from
//! here: what an outside system reads here it acts on with a call. Off until turned on
//! (its settings, `mqtt.json`); a login for each client from another machine, programs on
//! this machine without one (loopback). One broker per site: the link component's when it
//! runs (`with_broker`). What the Site Manager publishes here (§SM.6.2):
//!
//! - `idn/site/machines` (retained): `[{"name", "topic", "fingerprint", "kind", "online"}]`;
//! - `idn/<machine>/report` (retained): one machine as the machine list shows it (§SM.7:
//!   how it is connected, its Node's report — programs, clock, links, video — its link
//!   record, its health values and what needs attention), `<machine>` its topic (the
//!   link's record's when it has one, §SM.4.5);
//! - `idn/site/events`: the site's events in one schema (`{"event", "time_ms", "id",
//!   "machine", "fingerprint", "name", …}`): here a machine on the trust connection
//!   `online` / `offline` (`transport: "trust"`) and `left`; `joined` from the Site
//!   Manager's join events. They go through the site's journal (`crate::journal`), which
//!   publishes every event it keeps here.
//!
//! `idn/site/…` and what machines send are the Site Manager's own; every other topic is
//! open to logged-in clients (an outside system's own topics, by convention under a name
//! of its choosing).

use idn_common::sync::LockOk as _;
use idn_mqtt::{Broker, Msg, Role};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The broker's runtime's worker threads (it waits on the network).
const MQTT_WORKERS: usize = 2;

/// The broker's settings (`mqtt.json` in the Site Manager's folder).
fn settings_path(dir: &Path) -> PathBuf {
    dir.join("mqtt.json")
}

/// The broker's address `mqtt.json` in `dir` keeps it on at, if it does (the layer under
/// `IDN_MQTT`, [`crate::config`]). A missing or damaged file: off (the file left as it
/// is: the broker sets a damaged one aside and says so when it opens).
pub fn saved_listen(dir: &Path) -> Option<SocketAddr> {
    let v = idn_common::fsutil::load_json_readonly::<Value>(&settings_path(dir)).ok()??;
    if v["on"].as_bool() != Some(true) {
        return None;
    }
    v["listen"].as_str().unwrap_or(DEFAULT_LISTEN).parse().ok()
}

/// The broker's TCP address when its settings name none.
const DEFAULT_LISTEN: &str = "0.0.0.0:1883";

struct Running {
    listen: SocketAddr,
    accept: tokio::task::JoinHandle<()>,
}

/// The site's broker: off, or listening.
pub struct SiteMqtt {
    dir: PathBuf,
    /// (Shut down safely wherever the Site Manager's last reference goes.)
    rt: idn_common::runtime::OwnedRuntime,
    broker: Broker,
    running: Mutex<Option<Running>>,
    /// The machines as last published (topic → JSON), to publish only what changed.
    said: Mutex<BTreeMap<String, String>>,
    /// The machines' reports the broker kept from before this start read back into `said`
    /// (at the first publish): a machine removed or renamed while the Site Manager was
    /// down has its old report cleared too (it stayed for good).
    read_back: std::sync::atomic::AtomicBool,
    online: Mutex<BTreeMap<String, bool>>,
    /// The topic level each machine has, by fingerprint and the name it had: a machine
    /// keeps its level while the Site Manager runs, so another one joining never takes
    /// it (its retained topic would change hands without a word). Renamed, it takes the
    /// level its new name gives.
    levels: Mutex<BTreeMap<String, (String, String)>>,
    /// The link component's view, when it runs: each machine's topic from its record.
    link: Mutex<Option<LinkHooks>>,
    /// The site's journal (the one event log, which publishes on `idn/site/events`);
    /// `None` (a broker on its own): events published straight.
    journal: Mutex<Option<crate::journal::Journal>>,
}

/// A machine's topic by fingerprint, from the link component's record.
pub(crate) type TopicOf = std::sync::Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

#[derive(Clone)]
struct LinkHooks {
    topic_of: TopicOf,
}

impl SiteMqtt {
    /// Opens the broker's store; listens if the settings say so.
    pub fn new(dir: &Path) -> io::Result<SiteMqtt> {
        Self::with_broker(dir, None)
    }

    /// [`new`](Self::new), on `broker` when given: the one the Site Manager's link
    /// component opened in the same folder (`mqtt.redb`, or its schema on Postgres), so
    /// the site has one broker (§SM.6). This listens on TCP as its settings say; the link
    /// component serves the same broker at `/mqtt` on its HTTP port.
    pub fn with_broker(dir: &Path, broker: Option<Broker>) -> io::Result<SiteMqtt> {
        let rt = idn_common::runtime::build("idn-site-mqtt", Some(MQTT_WORKERS))?;
        let broker = match broker {
            Some(b) => b,
            // Commands off (as it opens): it carries what is published, and IDN's own
            // programs are driven through their API.
            None => {
                let _g = rt.enter();
                Broker::open_as(&dir.join("mqtt.redb"), Role::Site)?.0
            }
        };
        let m = SiteMqtt {
            dir: dir.to_owned(),
            rt,
            broker,
            running: Mutex::new(None),
            said: Mutex::new(BTreeMap::new()),
            read_back: std::sync::atomic::AtomicBool::new(false),
            online: Mutex::new(BTreeMap::new()),
            levels: Mutex::new(BTreeMap::new()),
            link: Mutex::new(None),
            journal: Mutex::new(None),
        };
        let s = m.settings();
        if s["on"].as_bool() == Some(true)
            && let Err(e) = m.listen(s["listen"].as_str().unwrap_or(DEFAULT_LISTEN))
        {
            idn_open_protocol::log::log(&format!("site MQTT: {e}"));
        }
        Ok(m)
    }

    /// `{"on", "listen", "users", "clients", "listening"}`.
    pub fn settings(&self) -> Value {
        // (A damaged file is set aside and said, not read as "off" and saved over.)
        let saved = idn_common::fsutil::load_json::<Value>(&settings_path(&self.dir))
            .unwrap_or_else(|e| {
                idn_open_protocol::log::log(&format!("site MQTT: {e}"));
                None
            });
        let mut v = saved.unwrap_or_else(|| json!({ "on": false, "listen": DEFAULT_LISTEN }));
        v["users"] = json!(self.broker.users().unwrap_or_default());
        v["clients"] = json!(self.broker.clients());
        v["listening"] = json!(
            self.running
                .lock_ok()
                .as_ref()
                .map(|r| r.listen.to_string())
        );
        v
    }

    fn listen(&self, addr: &str) -> io::Result<()> {
        let addr: SocketAddr = addr.parse().map_err(|_| {
            idn_common::err::invalid_input("listen: an address and port, e.g. 0.0.0.0:1883")
        })?;
        // On already at that address: nothing to do. Elsewhere on the same port: the old
        // listener let go first (bound first, the new one found the port in use, and "On"
        // failed while the broker was on), and taken again if the new
        // address can't be.
        let old = {
            let mut r = self.running.lock_ok();
            if r.as_ref().is_some_and(|x| x.listen == addr) {
                return Ok(());
            }
            r.take()
        };
        let bind = |a: SocketAddr| {
            self.rt.block_on(async {
                // (An aborted accept lets its listener go when the runtime next drops it.)
                let mut tries = 0;
                loop {
                    match tokio::net::TcpListener::bind(a).await {
                        Err(e) if e.kind() == io::ErrorKind::AddrInUse && tries < 20 => {
                            tries += 1;
                            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                        }
                        r => return r,
                    }
                }
            })
        };
        let old_listen = old.as_ref().map(|o| o.listen);
        if let Some(o) = old {
            o.accept.abort();
        }
        let l = match bind(addr) {
            Ok(l) => l,
            Err(e) => {
                if let Some(a) = old_listen {
                    let _ = self.listen(&a.to_string());
                }
                return Err(io::Error::new(
                    e.kind(),
                    format!("the MQTT port {addr}: {e}"),
                ));
            }
        };
        let listen = l.local_addr()?;
        // Programs on this machine without a login; everyone else with one.
        let accept = self.rt.spawn(accept(l, self.broker.clone(), true));
        if let Some(old) = self.running.lock_ok().replace(Running { listen, accept }) {
            old.accept.abort();
        }
        idn_open_protocol::log::log(&format!("site MQTT: listening on {listen}"));
        Ok(())
    }

    /// Turns the broker on (at `listen`) or off, and keeps it so.
    pub fn set(&self, on: bool, listen: &str) -> io::Result<()> {
        let listen = if listen.trim().is_empty() {
            DEFAULT_LISTEN
        } else {
            listen.trim()
        };
        if on {
            self.listen(listen)?;
        } else if let Some(old) = self.running.lock_ok().take() {
            // Off means off: no new connections, and the connected ones told and closed
            // (lab 395-A: they stayed).
            old.accept.abort();
            self.broker.disconnect_all();
        }
        idn_common::fsutil::write_atomic(
            &settings_path(&self.dir),
            &serde_json::to_vec_pretty(&json!({ "on": on, "listen": listen })).unwrap_or_default(),
        )?;
        crate::files::changed(&self.dir);
        Ok(())
    }

    /// Adds (or changes) a login.
    pub fn set_user(&self, name: &str, password: &str) -> io::Result<()> {
        self.broker.set_user(name, password)
    }

    pub fn remove_user(&self, name: &str) -> io::Result<bool> {
        self.broker.remove_user(name)
    }

    /// Whether the broker listens (the machines are published only then, or with the link
    /// component).
    pub fn running(&self) -> bool {
        self.running.lock_ok().is_some()
    }

    /// Whether the site's machines are published ([`publish_machines`](Self::publish_machines)):
    /// while the broker listens on TCP, or with the link component (whose clients and
    /// journal take them whatever the TCP port).
    pub(crate) fn publishes(&self) -> bool {
        self.running() || self.link.lock_ok().is_some()
    }

    /// The link component runs beside it: machines' topics from its records (§SM.6.2).
    pub(crate) fn set_link(&self, topic_of: TopicOf) {
        *self.link.lock_ok() = Some(LinkHooks { topic_of });
    }

    /// The site's journal: every event goes there (and from there onto
    /// `idn/site/events`); it publishes on this broker unless it has one already.
    pub(crate) fn set_journal(&self, j: crate::journal::Journal) {
        *self.journal.lock_ok() = Some(j);
    }

    /// One of the site's events (`{"event", …}`): into the site's journal (which numbers
    /// and publishes it); without one, onto `idn/site/events` with its `id` and
    /// `time_ms`.
    pub fn event(&self, mut ev: Value) {
        let j = self.journal.lock_ok().clone();
        if let Some(j) = j {
            j.add(ev);
            return;
        }
        if ev.get("id").is_none() {
            ev["id"] = idn_open_protocol::random::token_hex(16).into();
        }
        if ev.get("time_ms").is_none() {
            ev["time_ms"] = idn_mqtt::now_ms().into();
        }
        let _ = self.broker.publish(&Msg::new(
            crate::journal::EVENTS_TOPIC,
            serde_json::to_vec(&ev).unwrap_or_default(),
            1,
            false,
        ));
    }

    /// The site's machines from the API's status (its `machines`): published where they
    /// changed (while [`publishes`](Self::publishes)), and an event for each machine that
    /// came or went on the trust connection, or left. The trust connection's `online` /
    /// `offline` are the only ones a machine with no link record gets (the roll-up's
    /// `offline` is no event of its own: a lab round), so they are told whether or not
    /// the machines are published; `left` only with them (it is told of a topic that was).
    pub fn publish_machines(&self, status: &Value) {
        let publishing = self.publishes();
        let link = self.link.lock_ok().clone();
        let empty = Vec::new();
        let machines = status["machines"].as_array().unwrap_or(&empty);
        let mut list = Vec::new();
        let mut now: BTreeMap<String, String> = BTreeMap::new();
        let mut online_now: BTreeMap<String, bool> = BTreeMap::new();
        // The machines with a record on the link: their online and offline are the link's.
        let mut linked: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        // By fingerprint, never in the order the site enrolled them: two machines whose
        // names give the same level are told apart by which comes first here, so the same
        // machines give the same topics however the site's list is ordered. One machine
        // to a fingerprint: a list holding one twice would otherwise publish it twice.
        // (A machine that left the site keeps its record at the link: not one of the site's.)
        let mut here: Vec<&Value> = machines
            .iter()
            .filter(|m| m["revoked"] != true && m["link"]["left"] != true)
            .collect();
        here.sort_by_key(|m| m["fingerprint"].as_str().unwrap_or(""));
        here.dedup_by_key(|m| m["fingerprint"].as_str().unwrap_or("").to_owned());
        let mut levels = self.levels.lock_ok();
        // A machine with a record at the link component has its topic there (one machine
        // level for both, §SM.4.5); one that already has a level and the name it had keeps
        // it, whoever has joined since; the rest are given one from what is left.
        let kept: Vec<Option<String>> = here
            .iter()
            .map(|m| {
                let (fp, name) = (fp_of(m), name_of(m));
                link.as_ref()
                    .and_then(|l| (l.topic_of)(fp))
                    .filter(|t| !t.is_empty())
                    .or_else(|| {
                        levels
                            .get(fp)
                            .filter(|(had, _)| had == name)
                            .map(|(_, t)| t.clone())
                    })
            })
            .collect();
        for t in kept.iter().flatten() {
            now.insert(t.clone(), String::new());
        }
        for (m, keep) in here.into_iter().zip(kept) {
            let (fp, name) = (fp_of(m), name_of(m));
            let topic = keep.unwrap_or_else(|| {
                idn_mqtt::topic::unique_machine_level(name, fp, |t| now.contains_key(t))
            });
            levels.insert(fp.to_owned(), (name.to_owned(), topic.clone()));
            let online = m["online"] == true;
            list.push(json!({
                "name": m["name"], "topic": topic, "fingerprint": m["fingerprint"],
                "kind": m["kind"], "online": online,
            }));
            now.insert(topic.clone(), m.to_string());
            // The trust connection's own `online` / `offline` events (the link's go
            // through its journal).
            let trust = m["connections"]
                .as_array()
                .map_or(online, |c| c.iter().any(|x| x == "trust"));
            if !m["link"].is_null() {
                linked.insert(topic.clone());
            }
            online_now.insert(topic, trust);
        }
        let on_site: std::collections::BTreeSet<String> = list
            .iter()
            .map(|m| m["fingerprint"].as_str().unwrap_or("").to_owned())
            .collect();
        levels.retain(|fp, _| on_site.contains(fp));
        drop(levels);
        let publish = |topic: &str, payload: Vec<u8>, retain: bool| {
            let _ = self.broker.publish(&Msg::new(topic, payload, 1, retain));
        };
        let mut said = self.said.lock_ok();
        // (Not published: `said` is left as it is, so all is published once it is.)
        if publishing
            && !self
                .read_back
                .swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            for m in self.broker.retained_matching("idn/+/report") {
                let level = m
                    .topic
                    .strip_prefix("idn/")
                    .and_then(|t| t.strip_suffix("/report"))
                    .filter(|l| !l.is_empty() && *l != "site");
                if let Some(level) = level
                    && !m.payload.is_empty()
                {
                    said.entry(level.to_owned())
                        .or_insert_with(|| String::from_utf8_lossy(&m.payload).into_owned());
                }
            }
        }
        let mut was_online = self.online.lock_ok();
        let list_text = serde_json::to_vec(&list).unwrap_or_default();
        if publishing && said.get("") != Some(&String::from_utf8_lossy(&list_text).into_owned()) {
            publish("idn/site/machines", list_text.clone(), true);
            said.insert(
                String::new(),
                String::from_utf8_lossy(&list_text).into_owned(),
            );
        }
        // (The events after the locks: with the link they are written to its journal.)
        let mut events = Vec::new();
        // A machine's event in the site's one shape (its topic, fingerprint and name).
        let event = |what: &str, machine: &str, text: &str| {
            let m: Value = serde_json::from_str(text).unwrap_or_default();
            let mut ev = json!({
                "event": what, "machine": machine, "fingerprint": m["fingerprint"],
                "name": m["name"],
            });
            if what != "left" {
                ev["transport"] = "trust".into();
            }
            ev
        };
        for (topic, text) in &now {
            if publishing && said.get(topic) != Some(text) {
                publish(
                    &format!("idn/{topic}/report"),
                    text.clone().into_bytes(),
                    true,
                );
                said.insert(topic.clone(), text.clone());
            }
            let on = online_now[topic];
            if let Some(what) =
                trust_event(was_online.get(topic).copied(), on, linked.contains(topic))
            {
                events.push(event(what, topic, text));
            }
        }
        // Machines gone from the site: their retained topic cleared.
        let gone: Vec<String> = said
            .keys()
            .filter(|k| publishing && !k.is_empty() && !now.contains_key(*k))
            .cloned()
            .collect();
        for topic in gone {
            publish(&format!("idn/{topic}/report"), Vec::new(), true);
            if let Some(text) = said.remove(&topic) {
                // Renamed (its fingerprint still here, under another topic): it hasn't
                // left the site.
                let m: Value = serde_json::from_str(&text).unwrap_or_default();
                if !on_site.contains(fp_of(&m)) {
                    events.push(event("left", &topic, &text));
                }
            }
        }
        *was_online = online_now;
        drop((said, was_online));
        for ev in events {
            // The log's line too, as the link logs its own (the roll-up's `offline` was it).
            if ev["transport"] == "trust" {
                idn_open_protocol::log::log(&format!(
                    "site manager: {} is {} on the LAN",
                    ev["name"].as_str().unwrap_or_else(|| fp_of(&ev)),
                    ev["event"].as_str().unwrap_or("")
                ));
            }
            self.event(ev);
        }
    }

    pub fn broker(&self) -> &Broker {
        &self.broker
    }
}

/// The trust connection's event for a machine whose trust connection was `before` (none:
/// not seen yet) and is `now`: `online` or `offline` when it changed. None for a machine
/// with a record on the link (`linked`): the link's journal tells its online and offline,
/// and a Node connected both ways logged each change twice (lab 2026-12-12).
fn trust_event(before: Option<bool>, now: bool, linked: bool) -> Option<&'static str> {
    match before {
        Some(b) if b != now && !linked => Some(if now { "online" } else { "offline" }),
        _ => None,
    }
}

/// A machine's fingerprint as the panel's status gives it.
fn fp_of(m: &Value) -> &str {
    m["fingerprint"].as_str().unwrap_or("")
}

/// A machine's name as the panel's status gives it.
fn name_of(m: &Value) -> &str {
    m["name"].as_str().unwrap_or("")
}

/// Serves MQTT clients connecting on `l` with broker `b` until aborted: with a login, or
/// (`open_loopback`) without one from this machine. The one accept loop of the site's
/// broker (the panel's setting and `IDN_MQTT`).
pub(crate) async fn accept(l: tokio::net::TcpListener, b: Broker, open_loopback: bool) {
    // One failed accept (a client reset before it was taken, too many open files) isn't
    // the end of the broker: it stopped for good, the panel still saying it listened.
    loop {
        let (s, from) = match l.accept().await {
            Ok(x) => x,
            Err(e) => {
                idn_open_protocol::log::log(&format!("mqtt: a connection not taken: {e}"));
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                continue;
            }
        };
        let _ = s.set_nodelay(true);
        let b = b.clone();
        tokio::spawn(async move {
            if open_loopback && from.ip().is_loopback() {
                b.serve_open(s, from.to_string()).await
            } else {
                b.serve(s, from.to_string()).await
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The broker's default address is MQTT's port in the port list (idn-ports.md P.5).
    #[test]
    fn the_default_listen_is_the_mqtt_port() {
        let at: SocketAddr = DEFAULT_LISTEN.parse().unwrap();
        assert_eq!(at.port(), idn_common::ports::MQTT);
    }

    /// The list as the Site Manager publishes it: each machine's name and its topic.
    fn levels(m: &SiteMqtt, machines: Value) -> Vec<(String, String)> {
        m.publish_machines(&json!({ "machines": machines }));
        let said = m.said.lock_ok();
        let list: Value = serde_json::from_str(said.get("").unwrap()).unwrap();
        list.as_array()
            .unwrap()
            .iter()
            .map(|x| {
                (
                    x["name"].as_str().unwrap().to_owned(),
                    x["topic"].as_str().unwrap().to_owned(),
                )
            })
            .collect()
    }

    /// Two machines whose names give one topic level get one each, and the same one
    /// however the site lists them (so neither moves across a restart). A name with
    /// nothing a level can keep still gets one, of its own.
    #[test]
    fn two_machines_are_never_under_one_topic() {
        let dir = idn_common::testing::TempDir::new("idn-site-mqtt-levels");
        let m = SiteMqtt::new(&dir).unwrap();
        // (Nothing is published while the broker is off.)
        m.set(true, "127.0.0.1:0").unwrap();
        let booth = |name: &str, fp: &str| {
            json!({"name": name, "fingerprint": fp, "kind": "node", "online": true,
                "revoked": false})
        };
        let a = booth("Booth/2", "aa11bb22cc33");
        let b = booth("Booth 2", "ff99ee88dd77");
        let one = levels(&m, json!([a, b]));
        assert_eq!(
            one,
            vec![
                ("Booth/2".to_owned(), "booth-2".to_owned()),
                ("Booth 2".to_owned(), "booth-2-ff99ee".to_owned()),
            ]
        );
        // The site listing them the other way round: the same topics.
        assert_eq!(levels(&m, json!([b, a])), one);
        // Nothing of either name kept: still apart, and never an empty level.
        let two = levels(
            &m,
            json!([booth("  ", "aa11bb22cc33"), booth("#", "ff99ee88dd77")]),
        );
        assert_eq!(
            two.iter().map(|(_, t)| t.as_str()).collect::<Vec<_>>(),
            ["machine-aa11bb22", "machine-ff99ee88"]
        );
    }

    /// With the TCP broker off but the link component beside it, the machines are still
    /// published (the link's clients and journal take them), and their events reach the
    /// site's journal.
    #[test]
    fn machines_published_with_the_link_and_no_tcp_broker() {
        let dir = idn_common::testing::TempDir::new("idn-site-mqtt-link-only");
        let m = SiteMqtt::new(&dir).unwrap();
        assert!(!m.running() && !m.publishes());
        use std::sync::Arc;
        let store = idn_store::Store::open_redb(&dir.join("site.redb")).unwrap();
        let journal = crate::journal::Journal::open(&store).unwrap();
        m.set_journal(journal.clone());
        m.set_link(Arc::new(|_fp: &str| -> Option<String> { None }));
        assert!(m.publishes());
        let machine = |online: bool| {
            json!({"machines": [{"name": "Lobby", "fingerprint": "ab12", "kind": "node",
                "online": online, "revoked": false}]})
        };
        m.publish_machines(&machine(true));
        assert!(m.said.lock_ok().contains_key(""), "the list published");
        m.publish_machines(&machine(false));
        let events = journal.after(0, 100).unwrap();
        assert!(events.iter().any(|e| e["event"] == "offline"), "{events:?}");
    }

    /// The machines' reports retained on `m`'s broker now, by topic.
    fn reports(m: &SiteMqtt) -> Vec<String> {
        let mut t: Vec<String> = m
            .broker()
            .retained_matching("idn/+/report")
            .into_iter()
            .filter(|x| !x.payload.is_empty())
            .map(|x| x.topic)
            .collect();
        t.sort();
        t
    }

    /// A machine removed while the Site Manager was down: its retained report is cleared
    /// at the next start too, not left showing it for good.
    #[test]
    fn a_report_kept_from_before_a_start_goes_with_its_machine() {
        use std::sync::Arc;
        let dir = idn_common::testing::TempDir::new("idn-site-mqtt-restart");
        let m = SiteMqtt::new(&dir).unwrap();
        m.set_link(Arc::new(|_fp: &str| -> Option<String> { None }));
        let machine = |name: &str, fp: &str| {
            json!({"name": name, "fingerprint": fp, "kind": "node", "online": true,
                "revoked": false})
        };
        let lobby = machine("Lobby", "cd34");
        m.publish_machines(&json!({ "machines": [machine("Booth", "ab12"), lobby] }));
        assert_eq!(reports(&m), ["idn/booth/report", "idn/lobby/report"]);
        // Started again on the same broker (its store kept), Booth removed meanwhile.
        let again = SiteMqtt::with_broker(&dir, Some(m.broker().clone())).unwrap();
        again.set_link(Arc::new(|_fp: &str| -> Option<String> { None }));
        again.publish_machines(&json!({ "machines": [lobby] }));
        assert_eq!(reports(&again), ["idn/lobby/report"]);
    }

    /// A machine renamed is not told as having left: only its old topic is cleared (bug
    /// run 2026-12).
    #[test]
    fn a_renamed_machine_has_not_left() {
        use std::sync::Arc;
        let dir = idn_common::testing::TempDir::new("idn-site-mqtt-rename");
        let m = SiteMqtt::new(&dir).unwrap();
        let store = idn_store::Store::open_redb(&dir.join("site.redb")).unwrap();
        let journal = crate::journal::Journal::open(&store).unwrap();
        m.set_journal(journal.clone());
        m.set_link(Arc::new(|_fp: &str| -> Option<String> { None }));
        let booth = |name: &str| {
            json!({"machines": [{"name": name, "fingerprint": "ab12", "kind": "node",
                "online": true, "revoked": false}]})
        };
        m.publish_machines(&booth("Booth"));
        m.publish_machines(&booth("Booth 2"));
        assert_eq!(reports(&m), ["idn/booth-2/report"]);
        let events = journal.after(0, 100).unwrap();
        assert!(!events.iter().any(|e| e["event"] == "left"), "{events:?}");
        // Gone from the site for real: it has.
        m.publish_machines(&json!({ "machines": [] }));
        let events = journal.after(0, 100).unwrap();
        assert!(events.iter().any(|e| e["event"] == "left"), "{events:?}");
    }

    /// The broker on loopback: a program connects without a login, gets the machines
    /// (retained) and the events; `idn/site/…` is the Site Manager's alone; other topics
    /// pass between clients.
    #[test]
    fn the_sites_broker_carries_machines_and_programs_topics() {
        use rumqttc::v5::mqttbytes::QoS;
        use rumqttc::v5::{AsyncClient, Event, Incoming, MqttOptions};
        let dir = idn_common::testing::TempDir::new("idn-site-mqtt");
        let m = SiteMqtt::new(&dir).unwrap();
        m.set(true, "127.0.0.1:0").unwrap();
        let addr: SocketAddr = m.settings()["listening"].as_str().unwrap().parse().unwrap();
        m.publish_machines(&json!({"machines": [
            {"name": "Sanctuary PC", "fingerprint": "ab", "kind": "node", "online": true, "revoked": false}
        ]}));
        let rt = tokio::runtime::Runtime::new().unwrap();
        let got = rt.block_on(async {
            let mut o = MqttOptions::new("test-program", "127.0.0.1", addr.port());
            o.set_keep_alive(std::time::Duration::from_secs(5));
            let (c, mut el) = AsyncClient::new(o, 20);
            c.subscribe("idn/#", QoS::AtLeastOnce).await.unwrap();
            // Not the Site Manager's: dropped. An outside system's own: passed on.
            c.publish("idn/site/machines", QoS::AtLeastOnce, false, "forged")
                .await
                .unwrap();
            c.publish(
                "idn/sanctuary-pc/lights/aisle",
                QoS::AtLeastOnce,
                true,
                "on",
            )
            .await
            .unwrap();
            let mut got = Vec::new();
            let end = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
            while tokio::time::Instant::now() < end && got.len() < 3 {
                if let Ok(Ok(Event::Incoming(Incoming::Publish(p)))) =
                    tokio::time::timeout(std::time::Duration::from_millis(500), el.poll()).await
                {
                    got.push((
                        String::from_utf8_lossy(&p.topic).into_owned(),
                        String::from_utf8_lossy(&p.payload).into_owned(),
                    ));
                }
            }
            got
        });
        assert!(
            got.iter()
                .any(|(t, p)| t == "idn/site/machines" && p.contains("sanctuary-pc")),
            "{got:?}"
        );
        assert!(
            got.iter().any(|(t, _)| t == "idn/sanctuary-pc/report"),
            "{got:?}"
        );
        assert!(
            got.iter()
                .any(|(t, p)| t == "idn/sanctuary-pc/lights/aisle" && p == "on"),
            "{got:?}"
        );
        assert!(!got.iter().any(|(_, p)| p == "forged"), "{got:?}");
        // Off, then on again from its settings.
        m.set(false, "127.0.0.1:0").unwrap();
        assert!(m.settings()["listening"].is_null());
    }

    /// The trust connection tells a change once, and only for a machine the link doesn't
    /// tell it for (lab 2026-12-12: a Node on both logged "offline" and "online" twice).
    #[test]
    fn the_trust_connection_tells_only_what_the_link_does_not() {
        assert_eq!(
            trust_event(None, true, false),
            None,
            "first seen: no change"
        );
        assert_eq!(trust_event(Some(true), true, false), None);
        assert_eq!(trust_event(Some(true), false, false), Some("offline"));
        assert_eq!(trust_event(Some(false), true, false), Some("online"));
        assert_eq!(
            trust_event(Some(true), false, true),
            None,
            "the link's to tell"
        );
        assert_eq!(
            trust_event(Some(false), true, true),
            None,
            "the link's to tell"
        );
    }

    /// A machine with a record on the link: its online and offline come from the link's
    /// journal only, none from here.
    #[test]
    fn a_linked_machine_gets_no_trust_events() {
        let dir = idn_common::testing::TempDir::new("idn-site-mqtt-linked");
        let m = SiteMqtt::new(&dir).unwrap();
        use std::sync::Arc;
        let store = idn_store::Store::open_redb(&dir.join("site.redb")).unwrap();
        let journal = crate::journal::Journal::open(&store).unwrap();
        m.set_journal(journal.clone());
        m.set_link(Arc::new(|_fp: &str| -> Option<String> { None }));
        let machine = |online: bool| {
            json!({"machines": [{"name": "Lobby", "fingerprint": "ab12", "kind": "node",
                "online": online, "revoked": false, "link": {"topic": "lobby"}}]})
        };
        m.publish_machines(&machine(true));
        m.publish_machines(&machine(false));
        m.publish_machines(&machine(true));
        let events = journal.after(0, 100).unwrap();
        assert!(
            !events
                .iter()
                .any(|e| e["event"] == "offline" || e["event"] == "online"),
            "{events:?}"
        );
    }

    /// With nothing published (no broker listening, no link component) the trust
    /// connection's `offline` and `online` are still told, once each: a machine on the LAN
    /// only has no others (a lab round).
    #[test]
    fn trust_events_without_publishing() {
        let dir = idn_common::testing::TempDir::new("idn-site-mqtt-unpublished");
        let m = SiteMqtt::new(&dir).unwrap();
        let store = idn_store::Store::open_redb(&dir.join("site.redb")).unwrap();
        let journal = crate::journal::Journal::open(&store).unwrap();
        m.set_journal(journal.clone());
        assert!(!m.publishes());
        let machine = |online: bool| {
            json!({"machines": [{"name": "Lobby", "fingerprint": "ab12", "kind": "node",
                "online": online, "revoked": false}]})
        };
        m.publish_machines(&machine(true));
        m.publish_machines(&machine(false));
        m.publish_machines(&machine(true));
        let events: Vec<String> = journal
            .after(0, 100)
            .unwrap()
            .iter()
            .map(|e| e["event"].as_str().unwrap_or("").to_owned())
            .collect();
        assert_eq!(events, ["offline", "online"]);
        assert!(reports(&m).is_empty(), "nothing published");
        assert!(m.said.lock_ok().is_empty());
    }

    /// A machine that goes away and comes back: "offline", then "online" (lab 395-B).
    #[test]
    fn events_for_a_machine_going_and_coming_back() {
        use rumqttc::v5::mqttbytes::QoS;
        use rumqttc::v5::{AsyncClient, Event, Incoming, MqttOptions};
        let dir = idn_common::testing::TempDir::new("idn-site-mqtt-ev");
        let m = SiteMqtt::new(&dir).unwrap();
        m.set(true, "127.0.0.1:0").unwrap();
        let addr: SocketAddr = m.settings()["listening"].as_str().unwrap().parse().unwrap();
        let machine = |online: bool| {
            json!({"machines": [{"name": "Booth", "fingerprint": "ab", "kind": "app",
                "online": online, "revoked": false}]})
        };
        m.publish_machines(&machine(true));
        let rt = tokio::runtime::Runtime::new().unwrap();
        let got = rt.block_on(async {
            let (c, mut el) =
                AsyncClient::new(MqttOptions::new("ev", "127.0.0.1", addr.port()), 20);
            c.subscribe(crate::journal::EVENTS_TOPIC, QoS::AtLeastOnce)
                .await
                .unwrap();
            let mut got = Vec::new();
            let mut step = 0;
            let end = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
            while tokio::time::Instant::now() < end && got.len() < 2 {
                match tokio::time::timeout(std::time::Duration::from_millis(200), el.poll()).await {
                    Ok(Ok(Event::Incoming(Incoming::SubAck(_)))) => {
                        m.publish_machines(&machine(false));
                        step = 1;
                    }
                    Ok(Ok(Event::Incoming(Incoming::Publish(p)))) => {
                        got.push(String::from_utf8_lossy(&p.payload).into_owned());
                        if step == 1 {
                            m.publish_machines(&machine(true));
                            step = 2;
                        }
                    }
                    _ => {}
                }
            }
            got
        });
        assert_eq!(got.len(), 2, "{got:?}");
        assert!(got[0].contains(r#""event":"offline""#), "{got:?}");
        assert!(got[1].contains(r#""event":"online""#), "{got:?}");
    }

    /// Off ends the connected clients too, not only new connections (lab 395-A).
    #[test]
    fn off_disconnects_the_connected() {
        use rumqttc::v5::mqttbytes::QoS;
        use rumqttc::v5::{AsyncClient, Event, Incoming, MqttOptions};
        let dir = idn_common::testing::TempDir::new("idn-site-mqtt-off");
        let m = SiteMqtt::new(&dir).unwrap();
        m.set(true, "127.0.0.1:0").unwrap();
        let addr: SocketAddr = m.settings()["listening"].as_str().unwrap().parse().unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let ended = rt.block_on(async {
            let (c, mut el) =
                AsyncClient::new(MqttOptions::new("off", "127.0.0.1", addr.port()), 20);
            c.subscribe("x/#", QoS::AtLeastOnce).await.unwrap();
            let end = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
            while tokio::time::Instant::now() < end {
                match tokio::time::timeout(std::time::Duration::from_millis(200), el.poll()).await {
                    Ok(Ok(Event::Incoming(Incoming::SubAck(_)))) => {
                        m.set(false, "127.0.0.1:0").unwrap();
                    }
                    Ok(Ok(Event::Incoming(Incoming::Disconnect(_)))) | Ok(Err(_)) => return true,
                    _ => {}
                }
            }
            false
        });
        assert!(ended, "still connected after off");
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(m.settings()["clients"].as_array().unwrap().is_empty());
    }
}
