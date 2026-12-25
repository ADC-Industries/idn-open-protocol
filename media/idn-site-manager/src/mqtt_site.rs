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
//!   record, its health values and what needs attention), `<machine>` its topic
//!   (`crate::topics`);
//! - `idn/site/events`: the site's events in one schema (`{"event", "time_ms", "id",
//!   "machine", "fingerprint", "name", …}`), from the site's journal (`crate::journal`),
//!   which publishes every event it keeps here.
//!
//! `idn/site/…` and what machines send are the Site Manager's own; every other topic is
//! open to logged-in clients (an outside system's own topics, by convention under a name
//! of its choosing).

use crate::topics::Topics;
use idn_common::sync::LockOk as _;
use idn_mqtt::{Broker, Msg, Role, topic};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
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
    /// The topic level each machine has, the site's one table of them.
    topics: Topics,
    /// Why the machines' levels couldn't be kept, as last said.
    topics_said: Mutex<String>,
    /// The link component runs beside it.
    link: std::sync::atomic::AtomicBool,
    /// The name its log lines start with (the link server's `Config::log_name`), when it
    /// has one.
    log_name: Option<String>,
}

impl SiteMqtt {
    /// On `broker` when given: the one the Site Manager's link component opened in the
    /// same folder (`mqtt.redb`, or its schema on Postgres), so the site has one broker
    /// (§SM.6); else its store opened here. This listens on TCP as its settings say; the
    /// link component serves the same broker at `/mqtt` on its HTTP port. The machines'
    /// levels are kept in `topics`. Its log lines start with `log_name` when there is one
    /// (the link server's `Config::log_name`).
    pub(crate) fn with_broker(
        dir: &Path,
        broker: Option<Broker>,
        topics: Topics,
        log_name: Option<String>,
    ) -> io::Result<SiteMqtt> {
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
        topics.take_published(&broker)?;
        let m = SiteMqtt {
            dir: dir.to_owned(),
            rt,
            broker,
            running: Mutex::new(None),
            said: Mutex::new(BTreeMap::new()),
            read_back: std::sync::atomic::AtomicBool::new(false),
            topics,
            topics_said: Mutex::default(),
            link: std::sync::atomic::AtomicBool::new(false),
            log_name,
        };
        let s = m.settings();
        if s["on"].as_bool() == Some(true)
            && let Err(e) = m.listen(s["listen"].as_str().unwrap_or(DEFAULT_LISTEN))
        {
            m.log(&format!("site MQTT: {e}"));
        }
        Ok(m)
    }

    /// One line in the log, after its name when it has one ([`SiteMqtt::with_broker`]).
    fn log(&self, msg: &str) {
        crate::link::server::log_as(self.log_name.as_deref(), msg);
    }

    /// `{"on", "listen", "users", "clients", "listening"}`.
    pub fn settings(&self) -> Value {
        // (A damaged file is set aside and said, not read as "off" and saved over.)
        let saved = idn_common::fsutil::load_json::<Value>(&settings_path(&self.dir))
            .unwrap_or_else(|e| {
                self.log(&format!("site MQTT: {e}"));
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
        let accept = self
            .rt
            .spawn(accept(l, self.broker.clone(), true, self.log_name.clone()));
        if let Some(old) = self.running.lock_ok().replace(Running { listen, accept }) {
            old.accept.abort();
        }
        self.log(&format!("site MQTT: listening on {listen}"));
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
            // (they stayed).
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
        self.running() || self.link.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The link component runs beside it (§SM.6.2).
    pub(crate) fn set_link(&self) {
        self.link.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// The topic level the machine `fp` has.
    pub(crate) fn level_of(&self, fp: &str) -> Option<String> {
        self.topics.level_of(fp)
    }

    /// The site's machines from the API's status (its `machines`): each given its topic
    /// level, and published where they changed while [`publishes`](Self::publishes).
    pub fn publish_machines(&self, status: &Value) {
        let publishing = self.publishes();
        let empty = Vec::new();
        let machines = status["machines"].as_array().unwrap_or(&empty);
        let mut list = Vec::new();
        let mut now: BTreeMap<String, String> = BTreeMap::new();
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
        // Each its level from the site's one table: the one it has, whoever has joined
        // since and whatever its name is now, else one given in the order above.
        let ids: Vec<(&str, &str)> = here.iter().map(|m| (fp_of(m), name_of(m))).collect();
        let on_site: BTreeSet<&str> = ids.iter().map(|(fp, _)| *fp).collect();
        let given = self.topics.give(&ids, &|fp| on_site.contains(fp));
        let why = given.as_ref().err().map(ToString::to_string);
        let why = why.unwrap_or_default();
        let before = std::mem::replace(&mut *self.topics_said.lock_ok(), why.clone());
        let Ok(levels) = given else {
            // (What is published stays as it is; tried again at the next round.)
            if before != why {
                self.log(&format!("site MQTT: a new machine's topic not kept: {why}"));
            }
            return;
        };
        for (m, level) in here.into_iter().zip(levels) {
            list.push(json!({
                "name": m["name"], "topic": level, "fingerprint": m["fingerprint"],
                "kind": m["kind"], "online": m["online"] == true,
            }));
            now.insert(level, m.to_string());
        }
        // (Not published: `said` is left as it is, so all is published once it is.)
        if !publishing {
            return;
        }
        let publish = |topic: &str, payload: Vec<u8>, retain: bool| {
            let _ = self.broker.publish(&Msg::new(topic, payload, 1, retain));
        };
        let mut said = self.said.lock_ok();
        if !self
            .read_back
            .swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            for m in self.broker.retained_matching(topic::REPORTS) {
                if let Some(level) = topic::report_of(&m.topic)
                    && !m.payload.is_empty()
                {
                    said.entry(level.to_owned())
                        .or_insert_with(|| String::from_utf8_lossy(&m.payload).into_owned());
                }
            }
        }
        let list_text = serde_json::to_vec(&list).unwrap_or_default();
        if said.get("") != Some(&String::from_utf8_lossy(&list_text).into_owned()) {
            publish(topic::SITE_MACHINES, list_text.clone(), true);
            said.insert(
                String::new(),
                String::from_utf8_lossy(&list_text).into_owned(),
            );
        }
        for (level, text) in &now {
            if said.get(level) != Some(text) {
                publish(&topic::report(level), text.clone().into_bytes(), true);
                said.insert(level.clone(), text.clone());
            }
        }
        // Machines gone from the site: their retained topic cleared.
        let gone: Vec<String> = said
            .keys()
            .filter(|k| !k.is_empty() && !now.contains_key(*k))
            .cloned()
            .collect();
        for level in gone {
            publish(&topic::report(&level), Vec::new(), true);
            said.remove(&level);
        }
    }

    pub fn broker(&self) -> &Broker {
        &self.broker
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
/// broker (the panel's setting and `IDN_MQTT`). Its log lines start with `log_name` when
/// there is one.
pub(crate) async fn accept(
    l: tokio::net::TcpListener,
    b: Broker,
    open_loopback: bool,
    log_name: Option<String>,
) {
    // One failed accept (a client reset before it was taken, too many open files) isn't
    // the end of the broker: it stopped for good, the panel still saying it listened.
    loop {
        let (s, from) = match l.accept().await {
            Ok(x) => x,
            Err(e) => {
                crate::link::server::log_as(
                    log_name.as_deref(),
                    &format!("mqtt: a connection not taken: {e}"),
                );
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
mod tests;
