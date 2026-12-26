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
//!   (`crate::topics`); published as it changes, its running numbers (ages, load, health
//!   values, the link's figures) with that and else once a minute;
//! - `idn/site/events`: the site's events in one schema (`{"event", "time_ms", "id",
//!   "machine", "fingerprint", "name", …}`), from the site's journal (`crate::journal`),
//!   which publishes every event it keeps here.
//!
//! `idn/site/…` and what machines send are the Site Manager's own; every other topic is
//! open to logged-in clients (an outside system's own topics, by convention under a name
//! of its choosing).

use crate::saved::{Kept, read_kept, unread};
use crate::topics::Topics;
use idn_common::sync::LockOk as _;
use idn_mqtt::{Broker, Msg, Role, topic};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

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

/// The broker's TCP port: listening, or not yet though it is on.
#[derive(Default)]
struct Port {
    running: Option<Running>,
    /// The address tried again until it can be bound ([`SiteMqtt::listen_until`]); `None`:
    /// none is, as it listens where it should, or is off.
    wanted: Option<SocketAddr>,
    /// Why it doesn't listen there; empty: it does, or is off.
    error: String,
}

impl Port {
    /// What was going on given up: the listener that ran, for the caller to end.
    fn clear(&mut self) -> Option<Running> {
        self.wanted = None;
        self.error.clear();
        self.running.take()
    }
}

/// The waits before the broker's port is tried again: the first and the longest.
const AGAIN: (std::time::Duration, std::time::Duration) = (
    std::time::Duration::from_secs(1),
    std::time::Duration::from_secs(60),
);

/// How often a machine's report is published when only its running numbers moved (ages,
/// load, health values, its link's figures): what else changes goes at the next round.
/// (Every machine's was published, and written to the disk, every round.)
const REPORT_EVERY: std::time::Duration = std::time::Duration::from_secs(60);

/// What was last published of the machines.
#[derive(Default)]
struct Said {
    /// The machine list, as sent.
    list: Option<Vec<u8>>,
    /// Each machine's report by its topic level: its hash without the running numbers
    /// ([`crate::status::machine_hash`]) and when it was published; `None`: the broker has
    /// one from before this start, whose numbers are old, so it is published once whatever
    /// it says.
    reports: BTreeMap<String, Option<(u64, Instant)>>,
}

/// The site's broker: off, or listening.
pub struct SiteMqtt {
    dir: PathBuf,
    /// (Shut down safely wherever the Site Manager's last reference goes.)
    rt: idn_common::runtime::OwnedRuntime,
    broker: Broker,
    port: Arc<Mutex<Port>>,
    /// The machines as last published, to publish only what changed.
    said: Mutex<Said>,
    /// The topics of the reports the broker kept from before this start read into `said`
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
            port: Arc::default(),
            said: Mutex::default(),
            read_back: std::sync::atomic::AtomicBool::new(false),
            topics,
            topics_said: Mutex::default(),
            link: std::sync::atomic::AtomicBool::new(false),
            log_name,
        };
        let s = m.settings();
        if s["on"].as_bool() == Some(true) {
            m.listen_until(s["listen"].as_str().unwrap_or(DEFAULT_LISTEN));
        }
        Ok(m)
    }

    /// One line in the log, after its name when it has one ([`SiteMqtt::with_broker`]).
    fn log(&self, msg: &str) {
        crate::link::server::log_as(self.log_name.as_deref(), msg);
    }

    /// What `mqtt.json` holds. A damaged file is set aside; one that can't be read now stays
    /// where it is, and nothing is saved over it. Either is said once.
    fn saved(&self) -> Kept<Value> {
        let file = settings_path(&self.dir);
        let read = read_kept(&file, |b| serde_json::from_slice(b).ok());
        let why = match &read {
            Kept::Read(_) => None,
            Kept::Damaged(why) | Kept::Unread(why) => Some(why.as_str()),
        };
        if idn_common::log::file_trouble(&file, why) {
            self.log(&format!("site MQTT: {}", why.unwrap_or_default()));
        }
        read
    }

    /// `{"on", "listen", "users", "clients", "listening"}`; `error` too while the settings
    /// can't be read (`on` and `listen` then as it runs), and while it is on and its port
    /// can't be had (it is tried again until it can).
    pub fn settings(&self) -> Value {
        let mut v = match self.saved() {
            Kept::Read(Some(v)) => v,
            Kept::Read(None) | Kept::Damaged(_) => json!({"on": false, "listen": DEFAULT_LISTEN}),
            Kept::Unread(why) => {
                let at = self.port.lock_ok().running.as_ref().map(|r| r.listen);
                json!({
                    "on": at.is_some(),
                    "listen": at.map_or_else(|| DEFAULT_LISTEN.to_owned(), |a| a.to_string()),
                    "error": why,
                })
            }
        };
        v["users"] = json!(self.broker.users().unwrap_or_default());
        v["clients"] = json!(self.broker.clients());
        let port = self.port.lock_ok();
        v["listening"] = json!(port.running.as_ref().map(|r| r.listen.to_string()));
        if !port.error.is_empty() && v["error"].is_null() {
            v["error"] = json!(port.error);
        }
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
            let mut p = self.port.lock_ok();
            if p.running.as_ref().is_some_and(|x| x.listen == addr) {
                // (Another one no longer tried for.)
                p.wanted = None;
                p.error.clear();
                return Ok(());
            }
            p.clear()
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
        let before = {
            let mut p = self.port.lock_ok();
            let before = p.clear();
            p.running = Some(Running { listen, accept });
            before
        };
        if let Some(old) = before {
            old.accept.abort();
        }
        self.log(&format!("site MQTT: listening on {listen}"));
        Ok(())
    }

    /// Listens at `listen`, as the broker is on there: a port that can't be had now is tried
    /// again, 1 s to a minute apart, until it can, or until the broker is turned off, given
    /// another address or let go of. Meanwhile [`settings`](Self::settings) says why. (One
    /// try at the start, then a line in the log and a site without its broker.)
    fn listen_until(&self, listen: &str) {
        let Err(e) = self.listen(listen) else {
            return;
        };
        self.log(&format!("site MQTT: {e}"));
        let addr = listen.parse::<SocketAddr>().ok();
        {
            let mut p = self.port.lock_ok();
            p.error = e.to_string();
            p.wanted = addr;
        }
        // (An address that isn't one never works: said, not tried again.)
        let Some(addr) = addr else {
            return;
        };
        let (port, broker, name) = (
            self.port.clone(),
            self.broker.clone(),
            self.log_name.clone(),
        );
        self.rt.spawn(async move {
            let mut again = idn_common::backoff::Backoff::new(AGAIN.0, AGAIN.1);
            loop {
                tokio::time::sleep(again.next()).await;
                if port.lock_ok().wanted != Some(addr) {
                    return;
                }
                let got = tokio::net::TcpListener::bind(addr).await;
                let mut p = port.lock_ok();
                // (Turned off, or elsewhere, meanwhile: this one is let go of again.)
                if p.wanted != Some(addr) {
                    return;
                }
                match got.and_then(|l| l.local_addr().map(|at| (l, at))) {
                    Ok((l, at)) => {
                        let old = p.clear();
                        p.running = Some(Running {
                            listen: at,
                            accept: tokio::spawn(accept(l, broker, true, name.clone())),
                        });
                        drop(p);
                        if let Some(old) = old {
                            old.accept.abort();
                        }
                        crate::link::server::log_as(
                            name.as_deref(),
                            &format!("site MQTT: listening on {at}"),
                        );
                        return;
                    }
                    Err(e) => p.error = format!("the MQTT port {addr}: {e}"),
                }
            }
        });
    }

    /// Turned on at `addr` as the start settings ask, and kept so: a port that can't be had
    /// yet is tried again ([`listen_until`](Self::listen_until)).
    pub(crate) fn turn_on(&self, addr: SocketAddr) -> io::Result<()> {
        if let Kept::Unread(why) = self.saved() {
            return Err(unread(&why).into());
        }
        let listen = addr.to_string();
        self.listen_until(&listen);
        self.save(true, &listen)
    }

    fn save(&self, on: bool, listen: &str) -> io::Result<()> {
        idn_common::fsutil::write_atomic(
            &settings_path(&self.dir),
            &serde_json::to_vec_pretty(&json!({ "on": on, "listen": listen })).unwrap_or_default(),
        )?;
        crate::files::changed(&self.dir);
        Ok(())
    }

    /// Turns the broker on (at `listen`) or off, and keeps it so. Refused while its settings
    /// can't be read (what was given over what is there, unseen, turned a site's broker off).
    pub fn set(&self, on: bool, listen: &str) -> io::Result<()> {
        if let Kept::Unread(why) = self.saved() {
            return Err(unread(&why).into());
        }
        let listen = if listen.trim().is_empty() {
            DEFAULT_LISTEN
        } else {
            listen.trim()
        };
        if on {
            if let Err(e) = self.listen(listen) {
                // (On at an address whose port was still tried for: that one goes on.)
                let kept = self.settings();
                if !self.running() && kept["on"] == true {
                    self.listen_until(kept["listen"].as_str().unwrap_or(DEFAULT_LISTEN));
                }
                return Err(e);
            }
        } else {
            // (Its port no longer tried for either.)
            let old = self.port.lock_ok().clear();
            if let Some(old) = old {
                // Off means off: no new connections, and the connected ones told and closed
                // (they stayed).
                old.accept.abort();
                self.broker.disconnect_all();
            }
        }
        self.save(on, listen)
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
        self.port.lock_ok().running.is_some()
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
    /// level, and published where they changed while [`publishes`](Self::publishes); one
    /// whose running numbers alone moved every [`REPORT_EVERY`]. All of it in one write of
    /// the broker's store.
    pub fn publish_machines(&self, status: &Value) {
        self.publish_at(status, Instant::now());
    }

    /// [`publish_machines`](Self::publish_machines) at the time `at`; how many messages.
    fn publish_at(&self, status: &Value, at: Instant) -> usize {
        let publishing = self.publishes();
        let empty = Vec::new();
        let machines = status["machines"].as_array().unwrap_or(&empty);
        let mut list = Vec::new();
        let mut now: BTreeMap<String, &Value> = BTreeMap::new();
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
            return 0;
        };
        for (m, level) in here.into_iter().zip(levels) {
            list.push(json!({
                "name": m["name"], "topic": level, "fingerprint": m["fingerprint"],
                "kind": m["kind"], "online": m["online"] == true,
            }));
            now.insert(level, m);
        }
        // (Not published: `said` is left as it is, so all is published once it is.)
        if !publishing {
            return 0;
        }
        let mut said = self.said.lock_ok();
        if !self
            .read_back
            .swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            for m in self.broker.retained_matching(topic::REPORTS) {
                if let Some(level) = topic::report_of(&m.topic)
                    && !m.payload.is_empty()
                {
                    said.reports.entry(level.to_owned()).or_insert(None);
                }
            }
        }
        let mut msgs = Vec::new();
        let list = serde_json::to_vec(&list).unwrap_or_default();
        if said.list.as_ref() != Some(&list) {
            msgs.push(Msg::new(topic::SITE_MACHINES, list.clone(), 1, true));
            said.list = Some(list);
        }
        for (level, m) in &now {
            let hash = crate::status::machine_hash(m);
            let same = said.reports.get(level).copied().flatten();
            if same
                .is_some_and(|(h, t)| h == hash && at.saturating_duration_since(t) < REPORT_EVERY)
            {
                continue;
            }
            let text = m.to_string().into_bytes();
            msgs.push(Msg::new(&topic::report(level), text, 1, true));
            said.reports.insert(level.clone(), Some((hash, at)));
        }
        // Machines gone from the site: their retained topic cleared.
        said.reports.retain(|level, _| {
            let here = now.contains_key(level);
            if !here {
                msgs.push(Msg::new(&topic::report(level), Vec::new(), 1, true));
            }
            here
        });
        // (Still under the hold: two rounds at once would publish in either order.)
        self.broker.publish_all(&msgs);
        msgs.len()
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
