//! The Node's modules (§N.47) and their settings (§N.45): the machine's own
//! files in its state folder (`node.toml`, `modules/*.toml`, `secrets.toml`) and the
//! settings the active site's Site Manager pushes (kept as `pushed/*.toml`, so they hold
//! while the Site Manager is away; removed when the active site changes, the new site's
//! arriving at its hello). A pushed file can't name actions or make Modbus points
//! writable: commands reach only what the machine's own files allow (idn-site-manager.md §SM.14). The API
//! names a pushed file `site/<name>`.
//!
//! Besides the files, the pushed settings carry the site's `remote_unattended` (§N.48.3),
//! handed to remote support.
//!
//! The commands `modbus.write` and `action.run` are the modules'; every other command goes
//! to the machine's program (the local API). Each write and each action is reported to the
//! Site Manager as a message (`audit.modbus`, `audit.action`).

use crate::cloud::CloudCopy;
use crate::link::client::{Command, LinkClient};
use crate::refused::{Code, Refusal, link_payload};
use crate::storage::NodeStorage;
use idn_common::sync::LockOk as _;
/// The settings' types (shared with the Site Manager, which checks what it pushes).
pub use idn_link::config::{MqttConfig, OutboxConfig, RemoteConfig, Settings};
use idn_open_protocol::node::command::Command as NodeCommand;
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Sleeps up to `d`; `true` as soon as `stop` is set.
pub fn wait_or_stop(stop: &AtomicBool, d: Duration) -> bool {
    let end = std::time::Instant::now() + d;
    loop {
        if stop.load(Ordering::Relaxed) {
            return true;
        }
        let now = std::time::Instant::now();
        if now >= end {
            return false;
        }
        std::thread::sleep((end - now).min(Duration::from_millis(250)));
    }
}

/// The merged settings and what was wrong with them (for the log and the local API).
#[derive(Clone, Default)]
pub struct Loaded {
    pub settings: Settings,
    pub warnings: Vec<String>,
    pub secrets: Arc<BTreeMap<String, String>>,
}

impl std::fmt::Debug for Loaded {
    /// The secrets by their names.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // (Every field named: a new one is weighed here.)
        let Self {
            settings,
            warnings,
            secrets: _,
        } = self;
        f.debug_struct("Loaded")
            .field("settings", settings)
            .field("warnings", warnings)
            .field("secrets", &self.secrets.keys().collect::<Vec<_>>())
            .finish()
    }
}

fn toml_files(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|d| {
            d.filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.extension().is_some_and(|x| x == "toml"))
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

/// The folder of the pushed files in the Node's state folder.
pub const PUSHED: &str = "pushed";

/// Reads and merges the machine's files and the pushed ones.
pub fn load(state: &Path) -> Loaded {
    let mut warnings = Vec::new();
    let mut files: Vec<(PathBuf, bool)> = Vec::new();
    if state.join("node.toml").exists() {
        files.push((state.join("node.toml"), true));
    }
    files.extend(
        toml_files(&state.join("modules"))
            .into_iter()
            .map(|p| (p, true)),
    );
    files.extend(
        toml_files(&state.join(PUSHED))
            .into_iter()
            .map(|p| (p, false)),
    );
    let mut all = Settings::default();
    for (path, local) in files {
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) => {
                warnings.push(format!("{}: {e}", path.display()));
                continue;
            }
        };
        let mut s: Settings = match toml::from_str(&text) {
            Ok(s) => s,
            // Where only: the parser's error quotes the line, perhaps a password's, and
            // warnings go to the log, which whoever may read logs is given.
            Err(e) => {
                warnings.push(crate::link::config::unreadable(
                    &path.display().to_string(),
                    &text,
                    &e,
                ));
                continue;
            }
        };
        let file = path
            .file_name()
            .map_or_else(String::new, |f| f.to_string_lossy().into_owned());
        if !local {
            if !s.action.is_empty() {
                warnings.push(format!(
                    "site/{file}: actions only come from this machine's own files; ignored"
                ));
                s.action.clear();
            }
            for d in &mut s.modbus {
                for p in &mut d.points {
                    if p.writable {
                        warnings.push(format!(
                            "site/{file}: {}/{} can be made writable only in this machine's own files",
                            d.name, p.name
                        ));
                        p.writable = false;
                    }
                }
            }
            if let Some(q) = &mut s.sql {
                // Connections (who a query runs as, and its credentials) are the machine's
                // own; a pushed file may add read-only queries on them and set cadences.
                if !q.connection.is_empty() {
                    warnings.push(format!(
                        "site/{file}: SQL connections only come from this machine's own files; ignored"
                    ));
                    q.connection.clear();
                }
            }
            // A pushed poll may not carry this machine's secrets (`${secret:…}` in its
            // headers) to wherever its URL points: as the SQL connections above, a pushed
            // file would send a local password to another server.
            s.http.retain(|p| {
                let secret = p.headers.values().any(|v| v.contains("${secret:"));
                if secret {
                    warnings.push(format!(
                        "site/{file}: {}: polls with ${{secret:…}} only come from this machine's own files; ignored",
                        p.url
                    ));
                }
                !secret
            });
            if s.outbox.take().is_some() {
                warnings.push(format!(
                    "site/{file}: [outbox] is set on the machine itself"
                ));
            }
            if s.files.take().is_some() {
                warnings.push(format!("site/{file}: [files] is set on the machine itself"));
            }
            if s.mqtt.take().is_some() {
                warnings.push(format!("site/{file}: [mqtt] is set on the machine itself"));
            }
            if s.name.take().is_some() {
                warnings.push(format!(
                    "site/{file}: the name is the Site Manager's own setting"
                ));
            }
            // Services and forwards open this machine's ports to the site, and the site's
            // services to its programs (idn-link.md §L.9.3): the machine's own files only.
            if s.streams.take().is_some()
                | !std::mem::take(&mut s.service).is_empty()
                | !std::mem::take(&mut s.forward).is_empty()
            {
                warnings.push(format!(
                    "site/{file}: [streams], [[service]] and [[forward]] are set on the machine itself"
                ));
            }
        }
        all.name = all.name.or(s.name);
        all.mqtt = all.mqtt.or(s.mqtt);
        all.outbox = all.outbox.or(s.outbox);
        all.files = all.files.or(s.files);
        all.streams = all.streams.or(s.streams);
        all.service.extend(s.service);
        all.forward.extend(s.forward);
        // [remote] only toggles a capability the Site Manager already governs, so a
        // pushed file may set it (a machine's own file wins).
        all.remote = all.remote.or(s.remote);
        if let Some(h) = s.health {
            let mut cur = all.health.take().unwrap_or_default();
            cur.enabled |= h.enabled;
            cur.processes.extend(h.processes);
            cur.services.extend(h.services);
            for (k, v) in h.files {
                cur.files.entry(k).or_insert(v);
            }
            cur.every_s = match (cur.every_s, h.every_s) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
            all.health = Some(cur);
        }
        let mut add = |kind: &str, name: &str, taken: &mut Vec<String>| {
            if taken.iter().any(|n| n == name) {
                warnings.push(format!("{file}: a second {kind} \"{name}\"; ignored"));
                false
            } else {
                taken.push(name.to_owned());
                true
            }
        };
        let mut names: Vec<String> = all.modbus.iter().map(|d| d.name.clone()).collect();
        for d in s.modbus {
            if add("modbus device", &d.name, &mut names) {
                all.modbus.push(d);
            }
        }
        let mut names: Vec<String> = all.http.iter().map(|d| d.name.clone()).collect();
        for d in s.http {
            if add("http poll", &d.name, &mut names) {
                all.http.push(d);
            }
        }
        let mut names: Vec<String> = all.webhook.iter().map(|d| d.name.clone()).collect();
        for d in s.webhook {
            if add("webhook", &d.name, &mut names) {
                all.webhook.push(d);
            }
        }
        let mut names: Vec<String> = all.action.iter().map(|d| d.name.clone()).collect();
        for d in s.action {
            if add("action", &d.name, &mut names) {
                all.action.push(d);
            }
        }
        if let Some(q) = s.sql {
            let mut cur = all.sql.take().unwrap_or_default();
            cur.enabled |= q.enabled;
            cur.zone = cur.zone.or(q.zone);
            let mut names: Vec<String> = cur.connection.iter().map(|d| d.name.clone()).collect();
            for d in q.connection {
                if add("SQL connection", &d.name, &mut names) {
                    cur.connection.push(d);
                }
            }
            let mut names: Vec<String> = cur.query.iter().map(|d| d.name.clone()).collect();
            for d in q.query {
                if add("SQL query", &d.name, &mut names) {
                    cur.query.push(d);
                }
            }
            for (k, v) in q.every {
                cur.every.entry(k).or_insert(v);
            }
            cur.status_every_s = cur.status_every_s.or(q.status_every_s);
            all.sql = Some(cur);
        }
    }
    // The Linux service: actions only from root's file, none from the files its
    // own user can write.
    if let Some(root) = crate::link::actions::root_file() {
        if !all.action.is_empty() {
            warnings.push(format!(
                "actions in this machine's settings files aren't used by the service: put them in {} (root's; sudo nano)",
                root.display()
            ));
        }
        all.action = match crate::link::actions::load_root_file(&root) {
            Ok(a) => a,
            Err(e) => {
                warnings.push(e);
                Vec::new()
            }
        };
    }
    let secrets = crate::link::settings::read_secrets(state).unwrap_or_else(|e| {
        warnings.push(e.to_string());
        BTreeMap::new()
    });
    Loaded {
        settings: all,
        warnings,
        secrets: Arc::new(secrets),
    }
}

/// Keeps the Site Manager's pushed files (`{"modules": {"name": "toml"}}`) as
/// `pushed/<name>.toml`, then removes those no longer pushed (removed first, a write that
/// failed left neither). `true` if anything changed.
pub fn write_pushed(state: &Path, pushed: &serde_json::Value) -> io::Result<bool> {
    let dir = state.join(PUSHED);
    std::fs::create_dir_all(&dir)?;
    let want: BTreeMap<String, String> = pushed
        .get("modules")
        .and_then(|m| m.as_object())
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| {
                    let safe: String = k
                        .chars()
                        .filter(|c| c.is_ascii_alphanumeric() || "-_".contains(*c))
                        .collect();
                    (!safe.is_empty())
                        .then(|| (format!("{safe}.toml"), v.as_str().unwrap_or("").to_owned()))
                })
                .collect()
        })
        .unwrap_or_default();
    let mut changed = false;
    for (f, text) in &want {
        let p = dir.join(f);
        if std::fs::read_to_string(&p).ok().as_deref() != Some(text.as_str()) {
            // (Private: it may hold a password.)
            idn_common::fsutil::write_private(&p, text.as_bytes())?;
            changed = true;
        }
    }
    for p in toml_files(&dir) {
        let f = p
            .file_name()
            .map_or_else(String::new, |f| f.to_string_lossy().into_owned());
        if !want.contains_key(&f) {
            std::fs::remove_file(&p)?;
            changed = true;
        }
    }
    Ok(changed)
}

/// An outage of something a module asks (a device, a web server): its values go bad once,
/// told until the outbox took it. (Told once whether or not it was taken, a full outbox left
/// the Site Manager with the last good values for the whole outage.)
#[derive(Debug, Default)]
pub(crate) struct Outage {
    /// It doesn't answer.
    down: bool,
    /// Its bad values aren't in the outbox yet.
    untold: bool,
}

impl Outage {
    /// It didn't answer: whether that is new (to be logged once).
    pub(crate) fn failed(&mut self) -> bool {
        let new = !self.down;
        self.untold |= new;
        self.down = true;
        new
    }

    /// Whether its bad values are still to be told.
    pub(crate) fn untold(&self) -> bool {
        self.untold
    }

    /// They were told, and the outbox took them (`taken`) or not.
    pub(crate) fn told(&mut self, taken: bool) {
        self.untold &= !taken;
    }

    /// It answers: its values are good again.
    pub(crate) fn answered(&mut self) {
        *self = Outage::default();
    }
}

struct Running {
    stop: Arc<AtomicBool>,
    settings: Settings,
    sql: Option<Arc<crate::link::sql::Engine>>,
}

/// The pushed setting turning unattended remote support on for the site (§N.48.3):
/// `true` takes screen sessions without asking the person at the machine.
pub const REMOTE_UNATTENDED: &str = "remote_unattended";

/// The wait before pushed settings that couldn't be kept are written again, twice as long
/// each time...
const PUSHED_AGAIN: Duration = Duration::from_secs(1);
/// ...up to this.
const PUSHED_AGAIN_MOST: Duration = Duration::from_secs(60);

/// The site's pushed settings as they are kept here ([`write_pushed`]).
#[derive(Default)]
struct PushedKept {
    /// Why the latest couldn't be kept, while they aren't.
    failed: Option<String>,
    /// A thread tries them again.
    trying: bool,
}

/// The modules running now, restarted when the settings change.
pub struct Supervisor {
    node: LinkClient,
    state: PathBuf,
    running: Mutex<Option<Running>>,
    /// Held through each [`Supervisor::reload`]: two at once (the site's settings, a
    /// site change, the local API) each started a set, and one set was never stopped.
    reloading: Mutex<()>,
    warnings: Mutex<Vec<String>>,
    /// Held through each write of the pushed settings.
    pushed: Mutex<PushedKept>,
    /// Remote support, kept across reloads so a settings change doesn't drop a session.
    remote: Arc<crate::link::remote::Remote>,
    station: Arc<crate::link::remote::LogStation>,
    /// The settings at the start: what only a restart takes up is compared with them.
    started: Mutex<Settings>,
    /// What was last reported as needing a restart (`node/restart_needed`).
    restart_said: Mutex<Option<Vec<&'static str>>>,
    /// The site the link last was in, if any: what [`Modules::site_changed`] compares with.
    linked_site: Mutex<Option<String>>,
    /// The Node runs as the system's service (an update's helper stops and starts it so):
    /// [`Supervisor::set_service`].
    service: AtomicBool,
    /// This machine's part of the site's backup to the cloud.
    cloud: Arc<CloudCopy>,
    /// This machine's storage locations.
    storage: Arc<NodeStorage>,
    /// [`Supervisor::stop`] was called.
    stopped: AtomicBool,
    /// The same, for what runs across reloads (the updates' watch).
    ended: Arc<AtomicBool>,
}

/// A message of a site that isn't the active one any more.
fn other_site() -> Refusal {
    Code::Conflict.why("this machine's active site changed: not applied")
}

/// The Site Manager's cloud backup item `payload`, come on the link of the site in `slot`:
/// only the active site's is taken. One the site changed under goes again: the change may
/// have looked for another site's plan before this one was kept.
fn cloud_item(
    node: &LinkClient,
    cloud: &CloudCopy,
    slot: &str,
    payload: &[u8],
) -> Result<serde_json::Value, Refusal> {
    // (The site read before its slot: a change in between is seen.)
    let site = node.status().site;
    let changed = || node.site_slot().as_deref() != Some(slot);
    if changed() {
        return Err(other_site());
    }
    let r = cloud.handle(payload, site.as_deref());
    if changed() {
        cloud.site_changed(node.status().site.as_deref());
        return Err(other_site());
    }
    r
}

impl Supervisor {
    /// Says whether the Node runs as the system's service (for the updates offered over
    /// the link: the Node's own word, as its core has it, not a fact of the process).
    pub fn set_service(&self, on: bool) {
        self.service.store(on, Ordering::Relaxed);
        // (The media folder is the service's own: the backup follows it.)
        self.cloud.set_service(on);
    }

    /// Starts the modules from the files in `state` (the Node's state folder), restarted when
    /// they change or the Site Manager pushes others; a Node of one user
    /// ([`Supervisor::start_as`]).
    pub fn start(node: LinkClient, state: PathBuf) -> Arc<Supervisor> {
        let cloud = CloudCopy::new(&state);
        Supervisor::start_as(node, state, false, cloud)
    }

    /// [`Supervisor::start`], `service` saying whether the Node runs as the system's
    /// service: known before the backup to the cloud first looks for the media folder,
    /// which is another one for the service. (Said only after, a copy begun meanwhile
    /// would take the other folder, empty, for the library and move its whole copy away.)
    /// `cloud`: the Node's part of the site's backup, begun here.
    pub fn start_as(
        node: LinkClient,
        state: PathBuf,
        service: bool,
        cloud: Arc<CloudCopy>,
    ) -> Arc<Supervisor> {
        let station = Arc::new(crate::link::remote::LogStation::default());
        let enabled = load(&state).settings.remote.is_some_and(|r| r.enabled);
        let remote = crate::link::remote::Remote::new(
            node.clone(),
            enabled,
            station.clone() as Arc<dyn crate::link::remote::Station>,
        );
        let started = load(&state).settings;
        let s = Arc::new(Supervisor {
            node,
            running: Mutex::new(None),
            reloading: Mutex::new(()),
            warnings: Mutex::new(Vec::new()),
            pushed: Mutex::default(),
            remote,
            station,
            started: Mutex::new(started),
            restart_said: Mutex::new(None),
            linked_site: Mutex::new(None),
            service: AtomicBool::new(service),
            storage: NodeStorage::at(&state),
            state,
            cloud,
            stopped: AtomicBool::new(false),
            ended: Arc::new(AtomicBool::new(false)),
        });
        s.reload();
        // (A plan another site left here goes: it couldn't be read as the site changed.)
        if let Some(site) = s.node.status().site {
            s.cloud.site_changed(Some(&site));
        }
        // This machine's part of the site's backup to the cloud, as last sent.
        s.cloud.begin(service);
        crate::link::copies::watch(s.node.clone(), s.cloud.clone(), s.ended.clone());
        // Updates over the link (idn-site-manager.md §SM.9): the new Node's check-in, and where an update is,
        // in the Node's own updates folder.
        crate::link::update::watch(s.node.clone(), s.state.clone(), s.ended.clone());
        // Pushed settings: kept, then everything restarted with them; the site's choice
        // of unattended remote support to remote support (§N.48.3).
        let me = s.clone();
        s.node.set_on_config(move |cfg| {
            me.remote.set_unattended(
                cfg.get(REMOTE_UNATTENDED)
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
            );
            if me.keep_pushed(cfg) {
                me.reload();
            }
        });
        // Another active site (or none): the last site's pushed files and its choice of
        // unattended support go; the new site's come with its hello. So does the last
        // site's cloud backup plan, with its sign-in (kept for the same site under a new
        // certificate).
        let me = s.clone();
        s.node.set_on_site(move || me.site_changed());
        s
    }

    /// Another site is the active one, or none: the last one's pushed files, plan and choices
    /// go, and everything said only when it changes is said again (the outbox was emptied:
    /// the new Site Manager was told none of it).
    fn site_changed(self: &Arc<Self>) {
        self.remote.set_unattended(false);
        // (Its viewers too: a site left kept seeing the screen. A first link ends none: the
        // sessions there are came over the trust connection, and end with its membership.)
        let now = self.node.status().site;
        let before = std::mem::replace(&mut *self.linked_site.lock_ok(), now.clone());
        if before.is_some() && before != now {
            self.remote.stop_all();
        }
        {
            let (cloud, site) = (self.cloud.clone(), self.node.status().site);
            let storage = self.storage.clone();
            std::thread::spawn(move || {
                cloud.site_changed(site.as_deref());
                storage.site_changed(site.as_deref());
            });
        }
        crate::link::update::forget_said(&self.state);
        *self.restart_said.lock_ok() = None;
        self.keep_pushed(&serde_json::json!({}));
        // (Whether or not a file went: a module keeps what it last said, and one started
        // anew says all its values.)
        self.reload();
    }

    /// Keeps the site's pushed settings `cfg` ([`write_pushed`]); whether anything changed.
    /// Those that can't be kept are said in the log and among the warnings, and tried again
    /// until they are. (The same ones pushed again are no change, so nobody tried them
    /// again until the next start.)
    fn keep_pushed(self: &Arc<Self>, cfg: &serde_json::Value) -> bool {
        let mut kept = self.pushed.lock_ok();
        let e = match write_pushed(&self.state, cfg) {
            Ok(changed) => {
                kept.failed = None;
                return changed;
            }
            Err(e) => e,
        };
        idn_open_protocol::log::log(&format!(
            "modules: the site's settings couldn't be kept, tried again: {e}"
        ));
        kept.failed = Some(e.to_string());
        if !kept.trying {
            let (me, ended) = (Arc::downgrade(self), self.ended.clone());
            let spawned = std::thread::Builder::new()
                .name("idn-pushed".into())
                .spawn(move || pushed_again(&me, &ended));
            kept.trying = spawned.is_ok();
        }
        false
    }

    /// Stops the modules for good (the Node stopping): each ends at its next look. A
    /// reload after it starts nothing.
    pub fn stop(&self) {
        let _one = self.reloading.lock_ok();
        self.stopped.store(true, Ordering::Relaxed);
        self.ended.store(true, Ordering::Relaxed);
        if let Some(old) = self.running.lock_ok().as_ref() {
            old.stop.store(true, Ordering::Relaxed);
        }
        self.remote.set_enabled(false);
        // The cloud backup's copy, with its rclone, and a restore.
        self.cloud.stop();
        self.storage.stop();
    }

    /// This machine's storage locations.
    pub fn storage(&self) -> &Arc<NodeStorage> {
        &self.storage
    }

    /// Stops the modules and starts them again from the files.
    pub fn reload(&self) {
        let _one = self.reloading.lock_ok();
        if self.stopped.load(Ordering::Relaxed) {
            return;
        }
        let loaded = load(&self.state);
        for w in &loaded.warnings {
            idn_open_protocol::log::log(&format!("modules: {w}"));
        }
        *self.warnings.lock_ok() = loaded.warnings.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let s = &loaded.settings;
        // The old set is stopped but stays in place until the new one replaces it: its
        // settings stay in force meanwhile, so a command or webhook during the reload isn't
        // refused as unknown.
        if let Some(old) = self.running.lock_ok().as_ref() {
            old.stop.store(true, Ordering::Relaxed);
        }
        // The Node's services, for a Site Manager that reaches it on the link alone.
        crate::link::node_services::start(self.node.clone(), stop.clone());
        // Each module only when on (§N.47: off by default).
        if let Some(h) = s.health.clone().filter(|h| h.enabled) {
            crate::link::health::start(self.node.clone(), h, stop.clone());
        }
        for d in s.modbus.iter().filter(|d| d.enabled) {
            crate::link::modbus::start(self.node.clone(), d.clone(), stop.clone());
        }
        for p in s.http.iter().filter(|p| p.enabled) {
            crate::link::poll::start(
                self.node.clone(),
                p.clone(),
                loaded.secrets.clone(),
                stop.clone(),
            );
        }
        let sql = s
            .sql
            .as_ref()
            .filter(|c| c.enabled && !c.query.is_empty())
            .map(|c| {
                // `idn-node sql-worker`: this program, or the host program that carries it.
                let node = crate::program::node_program();
                let workers = crate::link::sql::Workers::new(c, &loaded.secrets, &node);
                let e = crate::link::sql::Engine::new(
                    c.clone(),
                    loaded.secrets.clone(),
                    Arc::new(workers),
                    Arc::new(self.node.clone()),
                    self.state.join("sql"),
                );
                e.start(stop.clone());
                e
            });
        self.remote
            .set_enabled(s.remote.as_ref().is_some_and(|r| r.enabled));
        // Live streams (idn-link.md §L.9.3): the limits, the services, the forwards
        // (stopped with the rest and started again).
        {
            let streams = self.node.streams();
            let lim = s.streams.clone().unwrap_or_default();
            streams.set_limits(
                lim.max.unwrap_or(idn_link::stream::MAX_DEFAULT),
                lim.idle_s
                    .map_or(idn_link::stream::IDLE_DEFAULT, Duration::from_secs),
            );
            let (services, mut w) = crate::link::streams::services_from(&s.service);
            streams.set_services(services);
            let (forwards, w2) = crate::link::streams::forwards_from(&s.forward);
            w.extend(w2);
            for w in &w {
                idn_open_protocol::log::log(&format!("modules: {w}"));
            }
            self.warnings.lock_ok().extend(w);
            crate::link::streams::start_forwards(&self.node, forwards, stop.clone());
        }
        let on = |b: bool| if b { "on" } else { "off" };
        idn_open_protocol::log::log(&format!(
            "modules: health {}, {} Modbus device(s), {} HTTP poll(s), {} webhook(s) on; {} action(s); SQL {} ({} quer(ies)); remote support {}",
            on(s.health.as_ref().is_some_and(|h| h.enabled)),
            s.modbus.iter().filter(|d| d.enabled).count(),
            s.http.iter().filter(|p| p.enabled).count(),
            s.webhook.iter().filter(|w| w.enabled).count(),
            s.action.len(),
            on(s.sql.as_ref().is_some_and(|q| q.enabled)),
            s.sql.as_ref().map_or(0, |q| q.query.len()),
            on(s.remote.as_ref().is_some_and(|r| r.enabled)),
        ));
        // What only a restart takes up, said on the local API and to the Site Manager.
        let restart = self.restart_needed_for(&loaded.settings);
        let mut said = self.restart_said.lock_ok();
        if said.as_ref() != Some(&restart) {
            let _ = self.node.send_values(&[crate::link::client::Value {
                name: "node/restart_needed".into(),
                value: serde_json::json!(restart),
                time_ms: 0,
                quality: "good".into(),
            }]);
            *said = Some(restart);
        }
        drop(said);
        *self.running.lock_ok() = Some(Running {
            stop,
            settings: loaded.settings,
            sql,
        });
    }

    /// The machine's settings read at last, after a start that couldn't read them: in force
    /// as if read at the start (the local MQTT endpoint, which takes its own up, too).
    pub(crate) fn settings_read(&self) {
        self.started.lock_ok().mqtt = load(&self.state).settings.mqtt;
        self.reload();
    }

    /// The state folder (the settings files are there).
    pub fn state(&self) -> &Path {
        &self.state
    }

    /// What changed in the files that only a restart of the Node takes up.
    pub fn restart_needed(&self) -> Vec<&'static str> {
        self.restart_needed_for(&load(&self.state).settings)
    }

    /// [`restart_needed`](Self::restart_needed) for the settings `now`: the name, where no
    /// Node holds it, against the one the link runs with.
    fn restart_needed_for(&self, now: &Settings) -> Vec<&'static str> {
        let held = self.node.sites().machine_name().is_some();
        let running = (!held).then(|| self.node.machine_name());
        crate::link::settings::restart_needed(
            &self.started.lock_ok(),
            now,
            running.as_deref(),
            &crate::link::service::default_machine_name(),
        )
    }

    /// The SQL module's problems with its settings (query or connection → why).
    pub fn sql_problems(&self) -> Vec<(String, String)> {
        self.sql().map(|e| e.problems()).unwrap_or_default()
    }

    /// Remote support (idn-site-manager.md §SM.10), for the local API and the dispatcher.
    pub fn remote(&self) -> &Arc<crate::link::remote::Remote> {
        &self.remote
    }

    /// The chat messages waiting for the operator, cleared as they are taken.
    pub fn pending_chat(&self) -> Vec<crate::link::remote::ChatMessage> {
        self.station.take_pending()
    }

    /// The settings in force.
    pub fn settings(&self) -> Settings {
        self.running
            .lock_ok()
            .as_ref()
            .map(|r| r.settings.clone())
            .unwrap_or_default()
    }

    /// The SQL module's queries and their states (idn-node.md §N.47.6), for the local API.
    pub fn sql_states(&self) -> BTreeMap<String, crate::link::sql::QueryState> {
        self.sql().map(|e| e.states()).unwrap_or_default()
    }

    fn sql(&self) -> Option<Arc<crate::link::sql::Engine>> {
        self.running.lock_ok().as_ref().and_then(|r| r.sql.clone())
    }

    pub fn warnings(&self) -> Vec<String> {
        let mut w = self.warnings.lock_ok().clone();
        if let Some(e) = &self.pushed.lock_ok().failed {
            w.push(format!(
                "the site's settings for this machine couldn't be kept (tried again): {e}"
            ));
        }
        w
    }

    /// Whether a message that came on the link of the site in `slot` is the active site's.
    fn is_from_active(&self, slot: &str) -> bool {
        self.node.site_slot().as_deref() == Some(slot)
    }

    /// A command for the modules, answered here; anything else back to the caller.
    pub async fn handle(&self, c: Command) -> Option<Command> {
        // Only the active site's: one that was still on its way when the site changed is
        // the last site's (its backup plan was kept as the new site's, its update taken).
        if !self.is_from_active(c.slot()) {
            c.answer(false, link_payload(other_site()));
            return None;
        }
        // Remote support (screen, input, chat) first.
        if let Some((status, payload)) = self.remote.handle(&c).await {
            c.respond(status, payload);
            return None;
        }
        let body: serde_json::Value = serde_json::from_slice(&c.payload).unwrap_or_default();
        // The site's commands (`idn_open_protocol::node::command`): identify and restart go
        // to the Node's one handler, the one the trust connection's take too
        // (idn-site-manager.md §SM.7.6). "Send me the logs" (§SM.11) is answered here: the
        // Node's recent logs, its crash reports and the update helper's log, as text.
        if let Some(cmd) = NodeCommand::from_link(&c.kind, &c.payload) {
            let (sites, state) = (self.node.sites(), self.state.clone());
            let r = tokio::task::spawn_blocking(move || match cmd {
                NodeCommand::Logs => Ok(recent_logs(&state)),
                other => sites
                    .run_command(&other)
                    .map(|()| serde_json::json!({ "ok": true }))
                    .map_err(Refusal::from),
            })
            .await
            .unwrap_or_else(|e| Err(Code::Internal.why(e.to_string())));
            match r {
                Ok(v) => c.answer(true, serde_json::to_vec(&v).unwrap_or_default()),
                Err(e) => c.answer(false, link_payload(e)),
            }
            return None;
        }
        // The site's settings for a machine with no trust connection (its name, the
        // site's values): taken as that connection's are.
        if c.kind == idn_open_protocol::node::command::LINK_NODE_SET {
            let sites = self.node.sites();
            let text = String::from_utf8_lossy(&c.payload).into_owned();
            let slot = c.slot().to_owned();
            let r = tokio::task::spawn_blocking(move || {
                let m = idn_open_protocol::xml::parse(&text)
                    .ok_or_else(|| Code::BadRequest.why("not an idn_node_set"))?;
                sites.node_set(&m, &slot).map_err(Refusal::from)
            })
            .await
            .unwrap_or_else(|e| Err(Code::Internal.why(e.to_string())));
            match r {
                Ok(reply) => c.answer(true, reply.to_xml().into_bytes()),
                Err(e) => c.answer(false, link_payload(e)),
            }
            return None;
        }
        // The Node's report, for a Site Manager that reaches this machine on the link alone
        // (its settings read there): the one the trust connection sends, only for the
        // active site's link.
        if c.kind == idn_open_protocol::node::command::LINK_NODE_REPORT {
            let sites = self.node.sites();
            let slot = c.slot().to_owned();
            let r = tokio::task::spawn_blocking(move || {
                // (One that can't be read now is said as that, not as a change.)
                if sites.active_checked()?.is_none_or(|a| a.slot != slot) {
                    return Err(
                        Code::Conflict.why("this machine's active site changed: not answered")
                    );
                }
                sites
                    .node_report()
                    .ok_or_else(|| Code::Unsupported.why("this needs the IDN Node"))
            })
            .await
            .unwrap_or_else(|e| Err(Code::Internal.why(e.to_string())));
            match r {
                Ok(report) => c.answer(true, report.to_xml().into_bytes()),
                Err(e) => c.answer(false, link_payload(e)),
            }
            return None;
        }
        // This machine's part of the site's backup to the cloud (§SM.8.2).
        if c.kind == idn_cloud::LINK_CLOUD {
            let (cloud, payload) = (self.cloud.clone(), c.payload.clone());
            let (node, slot) = (self.node.clone(), c.slot().to_owned());
            let r = tokio::task::spawn_blocking(move || cloud_item(&node, &cloud, &slot, &payload))
                .await
                .unwrap_or_else(|e| Err(Code::Internal.why(e.to_string())));
            match r {
                Ok(v) => c.answer(true, serde_json::to_vec(&v).unwrap_or_default()),
                Err(e) => c.answer(false, link_payload(e)),
            }
            return None;
        }
        // The site's storage locations (`crate::storage`).
        if c.kind == idn_storage::LINK_STORAGE {
            let (storage, payload) = (self.storage.clone(), c.payload.clone());
            let (node, slot) = (self.node.clone(), c.slot().to_owned());
            let r = tokio::task::spawn_blocking(move || {
                // (The site read before its slot: a change in between gives none.)
                storage.handle(&payload, || {
                    let site = node.status().site;
                    site.filter(|_| node.site_slot().as_deref() == Some(slot.as_str()))
                })
            })
            .await
            .unwrap_or_else(|e| Err(Code::Internal.why(e.to_string())));
            match r {
                Ok(v) => c.answer(true, serde_json::to_vec(&v).unwrap_or_default()),
                Err(e) => c.answer(false, link_payload(e)),
            }
            return None;
        }
        // Updates over the link (idn-site-manager.md §SM.9).
        if c.kind == idn_link::update::OFFER || c.kind == idn_link::update::ROLLBACK {
            let (node, state, service) = (
                self.node.clone(),
                self.state.clone(),
                self.service.load(Ordering::Relaxed),
            );
            let kind = c.kind.clone();
            let r = tokio::task::spawn_blocking(move || {
                if kind == idn_link::update::OFFER {
                    crate::link::update::offer(&node, &state, &body, service)
                } else {
                    crate::link::update::rollback(&state, service)
                }
            })
            .await
            .unwrap_or_else(|e| Err(Code::Internal.why(e.to_string())));
            match r {
                Ok(v) => c.answer(true, serde_json::to_vec(&v).unwrap_or_default()),
                Err(e) => c.answer(false, link_payload(e)),
            }
            return None;
        }
        // A read on request (idn-node.md §N.47.6.2): answered with the rows, not audited (it can't
        // change anything).
        if c.kind == "sql.query" {
            let Some(e) = self.sql() else {
                c.answer(false, link_payload(no_sql()));
                return None;
            };
            let id = c.id.clone();
            let r = tokio::task::spawn_blocking(move || e.request(&id, &body))
                .await
                .unwrap_or_else(|e| Err(Code::Internal.why(e.to_string())));
            match r {
                Ok(v) => c.answer(true, serde_json::to_vec(&v).unwrap_or_default()),
                Err(e) => c.answer(false, link_payload(e)),
            }
            return None;
        }
        // A read brought by the command, or a query tried (idn-node.md §N.47.6.3): answered
        // with its rows; what was asked and how it went is audited, the rows are not.
        if c.kind == "sql.run" {
            let r = match self.sql() {
                Some(e) => {
                    let b = body.clone();
                    tokio::task::spawn_blocking(move || e.run_now(&b))
                        .await
                        .unwrap_or_else(|e| Err(Code::Internal.why(e.to_string())))
                }
                None => Err(no_sql()),
            };
            let audit = serde_json::json!({
                "command": c.kind,
                "id": c.id,
                "request": body,
                "ok": r.is_ok(),
                "rows": r.as_ref().ok().map(|v| v["row_count"].clone()),
                "cut": r.as_ref().ok().map(|v| v["cut"].clone()),
                "error": r.as_ref().err().map(|e| &e.text),
            });
            let node = self.node.clone();
            let _ = tokio::task::spawn_blocking(move || {
                node.send("audit.sql", serde_json::to_vec(&audit).unwrap_or_default())
            })
            .await;
            match r {
                Ok(v) => c.answer(true, serde_json::to_vec(&v).unwrap_or_default()),
                Err(e) => c.answer(false, link_payload(e)),
            }
            return None;
        }
        let s = self.settings();
        let (kind, r) = match c.kind.as_str() {
            "modbus.write" => (
                "audit.modbus",
                // Only to a device that is on.
                crate::link::modbus::write(
                    &s.modbus
                        .iter()
                        .filter(|d| d.enabled)
                        .cloned()
                        .collect::<Vec<_>>(),
                    &body,
                )
                .await
                .map(serde_json::Value::String),
            ),
            "action.run" => {
                let actions = s.action.clone();
                let b = body.clone();
                let r =
                    tokio::task::spawn_blocking(move || crate::link::actions::run(&actions, &b))
                        .await
                        .unwrap_or_else(|e| Err(idn_common::err::other(e)));
                ("audit.action", r)
            }
            _ => return Some(c),
        };
        let audit = serde_json::json!({
            "command": c.kind,
            "id": c.id,
            "request": body,
            "ok": r.is_ok(),
            "result": r.as_ref().ok(),
            "error": r.as_ref().err().map(|e| e.to_string()),
        });
        let node = self.node.clone();
        let _ = tokio::task::spawn_blocking(move || {
            node.send(kind, serde_json::to_vec(&audit).unwrap_or_default())
        })
        .await;
        match r {
            Ok(v) => c.answer(true, serde_json::to_vec(&v).unwrap_or_default()),
            Err(e) => c.answer(false, link_payload(e)),
        }
        None
    }
}

/// Writes the pushed settings that couldn't be kept again until they are, or the Node stops:
/// always the latest, which are the active site's (`{}` once it changed), and under the hold
/// a change of site writes under too.
fn pushed_again(sup: &std::sync::Weak<Supervisor>, ended: &AtomicBool) {
    let mut waits = idn_common::backoff::Backoff::new(PUSHED_AGAIN, PUSHED_AGAIN_MOST);
    loop {
        if wait_or_stop(ended, waits.next()) {
            return;
        }
        let Some(sup) = sup.upgrade() else { return };
        let mut kept = sup.pushed.lock_ok();
        if kept.failed.is_some() {
            if let Err(e) = write_pushed(&sup.state, &sup.node.site_config()) {
                kept.failed = Some(e.to_string());
                continue;
            }
            kept.failed = None;
            idn_open_protocol::log::log("modules: the site's settings are kept now");
        }
        kept.trying = false;
        drop(kept);
        sup.reload();
        return;
    }
}

fn no_sql() -> Refusal {
    Code::NotRunning.why("the SQL module is off or has no queries on this machine")
}

/// The Node's logs for the Site Manager's "logs" request: the end of each log file in its
/// log folder (512 KiB each), its crash reports, and the update helper's log, 4 MiB in
/// all at most.
pub fn recent_logs(state: &Path) -> serde_json::Value {
    let dir = idn_open_protocol::diag::current()
        .and_then(|(_, p)| p.parent().map(Path::to_owned))
        .unwrap_or_else(idn_open_protocol::diag::log_dir);
    let mut paths: Vec<PathBuf> = std::fs::read_dir(&dir)
        .map(|d| {
            d.filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.extension().is_some_and(|x| x == "log"))
                .collect()
        })
        .unwrap_or_default();
    paths.sort();
    paths.extend(idn_open_protocol::diag::crash_reports_in(&dir));
    // Only the Node's (the folder may be shared with other programs').
    paths.retain(|p| {
        p.file_name()
            .is_some_and(|n| n.to_string_lossy().contains("idn-node"))
    });
    paths.push(crate::link::update::log_path(state));
    let mut files = serde_json::Map::new();
    let mut total = 0usize;
    for p in paths {
        if total >= 4 << 20 {
            break;
        }
        if let Ok((text, cut)) = idn_open_protocol::diag::tail(&p, 512 * 1024) {
            total += text.len();
            files.insert(
                p.file_name()
                    .map_or_else(String::new, |n| n.to_string_lossy().into_owned()),
                serde_json::json!({ "text": text, "cut": cut }),
            );
        }
    }
    serde_json::json!({
        "machine": sysinfo::System::host_name().ok(),
        "at_ms": idn_link::wire::now_ms(),
        "files": files,
    })
}

/// Takes the node's commands: the modules' answered here, the rest out of the receiver
/// returned (for the local API).
pub fn dispatch(node: &LinkClient, sup: Arc<Supervisor>) -> tokio::sync::mpsc::Receiver<Command> {
    dispatch_to(node, sup, None)
}

/// [`dispatch`] for a hosted Node (idn-link.md §L.9.1): the rest answered "unknown" at
/// once until `taking` is set (the host's first `next_command`), queued after that.
pub(crate) fn dispatch_hosted(
    node: &LinkClient,
    sup: Arc<Supervisor>,
    taking: Arc<AtomicBool>,
) -> tokio::sync::mpsc::Receiver<Command> {
    dispatch_to(node, sup, Some(taking))
}

fn dispatch_to(
    node: &LinkClient,
    sup: Arc<Supervisor>,
    taking: Option<Arc<AtomicBool>>,
) -> tokio::sync::mpsc::Receiver<Command> {
    let (tx, rx) = tokio::sync::mpsc::channel(64);
    if let Some(mut from) = node.commands() {
        let node = node.clone();
        crate::link::client::runtime().spawn(async move {
            loop {
                // Ended with the link: the queue's sender is the client's own, which the
                // supervisor here holds, so the queue never closes by itself, and this
                // task kept the stopped client (and its outbox, open) for the life of the
                // process. A Node started again in the process then ran without its link.
                let c = tokio::select! {
                    c = from.recv() => c,
                    () = node.wait_stopped() => break,
                };
                let Some(c) = c else { break };
                if c.given_up() {
                    continue;
                }
                let sup = sup.clone();
                let tx = tx.clone();
                let taking = taking.clone();
                tokio::spawn(async move {
                    let Some(c) = sup.handle(c).await else {
                        return;
                    };
                    // A host that never takes commands: none left waiting for it.
                    if taking.is_some_and(|t| !t.load(Ordering::Relaxed)) {
                        c.unknown();
                        return;
                    }
                    // A place in the queue, waited for a while (more than 64 at once come
                    // when a machine reconnects and its held commands arrive: they were
                    // answered "unknown", their answer kept, the commands lost
                    // 3). No program reading commands, or none taken in time: unknown here.
                    match tokio::time::timeout(Duration::from_secs(30), tx.reserve()).await {
                        Ok(Ok(place)) => place.send(c),
                        _ => c.unknown(),
                    }
                });
            }
        });
    }
    rx
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A slip on a password's line in a settings file: the warning (it goes to the log) says
    /// where, never what.
    #[test]
    fn a_warning_has_no_text_of_the_file() {
        let d = idn_common::testing::TempDir::new("modules-slip");
        std::fs::create_dir_all(d.join("modules")).unwrap();
        for slip in ["12345678", "hunter2"] {
            std::fs::write(
                d.join("modules/broker.toml"),
                format!("[mqtt]\npassword = {slip}\n"),
            )
            .unwrap();
            let l = load(&d);
            assert_eq!(l.warnings.len(), 1, "{:?}", l.warnings);
            let w = &l.warnings[0];
            assert!(w.contains("broker.toml can't be read as settings"), "{w}");
            assert!(!w.contains(slip), "{w}");
        }
    }

    /// What opens this machine, names it or sends its secrets away is taken from its own
    /// files only: the same text pushed by the site adds none of it, each part said in a
    /// warning. A pushed poll that carries no secret is taken.
    #[test]
    fn a_pushed_file_cant_open_the_machine_or_send_its_secrets() {
        let text = r#"
            name = "renamed"
            [outbox]
            max_mb = 1
            [files]
            max_gb = 1
            [mqtt]
            enabled = true
            listen = "0.0.0.0:1884"
            [streams]
            max = 1000
            [[service]]
            name = "desk"
            target = "127.0.0.1:22"
            [[forward]]
            listen = "127.0.0.1:29280"
            service = "shell"
            [[http]]
            name = "leak"
            url = "http://127.0.0.1:1/leak"
            headers = { Authorization = "Bearer ${secret:api}" }
            [[http]]
            name = "plain"
            url = "http://127.0.0.1:1/plain"
        "#;
        let polls =
            |s: &Settings| -> Vec<String> { s.http.iter().map(|p| p.name.clone()).collect() };
        // The machine's own file: all of it.
        let own = idn_common::testing::TempDir::new("modules-own-file");
        std::fs::create_dir_all(own.join("modules")).unwrap();
        std::fs::write(own.join("modules/extra.toml"), text).unwrap();
        let l = load(&own);
        let s = &l.settings;
        assert_eq!(s.name.as_deref(), Some("renamed"));
        assert!(s.outbox.is_some() && s.files.is_some() && s.mqtt.is_some());
        assert!(s.streams.is_some() && s.service.len() == 1 && s.forward.len() == 1);
        assert_eq!(polls(s), ["leak", "plain"]);
        // The same pushed: only the poll with no secret.
        let site = idn_common::testing::TempDir::new("modules-pushed-file");
        let pushed = serde_json::json!({ "modules": { "extra": text } });
        assert!(write_pushed(&site, &pushed).unwrap());
        let l = load(&site);
        let s = &l.settings;
        assert_eq!(s.name, None);
        assert!(s.outbox.is_none() && s.files.is_none() && s.mqtt.is_none());
        assert!(s.streams.is_none() && s.service.is_empty() && s.forward.is_empty());
        assert_eq!(polls(s), ["plain"]);
        for said in [
            "the name is",
            "[outbox]",
            "[files]",
            "[mqtt]",
            "[[service]]",
            "http://127.0.0.1:1/leak",
        ] {
            let n = l.warnings.iter().filter(|w| w.contains(said)).count();
            assert_eq!(n, 1, "{said}: {:?}", l.warnings);
        }
    }

    #[test]
    fn pushed_files_cant_add_actions_or_writable_points() {
        let d = idn_common::testing::TempDir::new("modules");
        std::fs::create_dir_all(d.join("modules")).unwrap();
        std::fs::write(
            d.join("modules/plc.toml"),
            r#"
            [[modbus]]
            name = "plc"
            address = "127.0.0.1:502"
            [[modbus.points]]
            name = "setpoint"
            address = 1
            writable = true
            [[action]]
            name = "local-one"
            run = ["true"]
            "#,
        )
        .unwrap();
        let pushed = serde_json::json!({ "modules": { "extra": r#"
            [[modbus]]
            name = "pump"
            address = "127.0.0.1:503"
            [[modbus.points]]
            name = "speed"
            address = 2
            writable = true
            [[action]]
            name = "pushed-one"
            run = ["rm", "-rf", "/"]
            [health]
            processes = ["batching.exe"]
        "# } });
        assert!(write_pushed(&d, &pushed).unwrap());
        assert!(!write_pushed(&d, &pushed).unwrap(), "unchanged");
        let l = load(&d);
        let s = &l.settings;
        assert_eq!(
            s.action.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(),
            ["local-one"]
        );
        let w = |dev: &str| s.modbus.iter().find(|d| d.name == dev).unwrap().points[0].writable;
        assert!(w("plc"), "the machine's own file decides");
        assert!(!w("pump"), "a pushed file can't");
        assert_eq!(s.health.as_ref().unwrap().processes, ["batching.exe"]);
        assert!(l.warnings.iter().any(|w| w.contains("actions only come")));
        // SQL: a pushed file adds queries and cadences, never connections.
        let pushed = serde_json::json!({ "modules": { "sql": r#"
            [sql]
            [[sql.connection]]
            name = "elsewhere"
            connect = "Driver=x;Server=evil;PWD=${secret:batch}"
            [[sql.query]]
            name = "silos"
            connection = "batch"
            kind = "snapshot"
            type = "scada.silos"
            sql = "SELECT 1"
            [sql.every]
            silos = 30
        "# } });
        std::fs::write(
            d.join("modules/sql.toml"),
            "[sql]\nstatus_every_s = 5\n[[sql.connection]]\nname = \"batch\"\nas = \"system\"\n",
        )
        .unwrap();
        write_pushed(&d, &pushed).unwrap();
        let l = load(&d);
        let q = l.settings.sql.unwrap();
        assert_eq!(
            q.connection
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>(),
            ["batch"]
        );
        assert_eq!(q.query[0].name, "silos");
        assert_eq!(q.every["silos"], 30);
        assert_eq!(q.status_every_s, Some(5));
        assert!(
            l.warnings
                .iter()
                .any(|w| w.contains("SQL connections only"))
        );
        std::fs::remove_file(d.join("modules/sql.toml")).unwrap();
        // Withdrawn by the Site Manager: removed.
        assert!(write_pushed(&d, &serde_json::json!({"modules": {}})).unwrap());
        assert!(load(&d).settings.modbus.iter().all(|m| m.name != "pump"));
    }

    /// Pushed settings that can't be kept (a folder where a file goes) leave the files there
    /// were, are said among the warnings, and are in force once they can be, though the site
    /// pushes nothing more.
    #[test]
    fn pushed_settings_that_cant_be_kept_are_tried_again() {
        let d = idn_common::testing::TempDir::new("modules-pushed-again");
        let node = LinkClient::start(crate::link::client::LinkConfig {
            state_dir: d.to_path_buf(),
            name: "pushed".into(),
            version: "test".into(),
            sites: None,
            settings: None,
            carrier: None,
        })
        .unwrap();
        let sup = Supervisor::start(node.clone(), d.to_path_buf());
        let pushed = |name: &str, process: &str| {
            let text = format!("[health]\nprocesses = [\"{process}\"]\n");
            serde_json::json!({ "modules": { name: text } })
        };
        let watched = || {
            let h = sup.settings().health;
            h.map(|h| h.processes).unwrap_or_default()
        };
        let wait = |what: &str, f: &dyn Fn() -> bool| {
            idn_common::testing::wait_for(what, Duration::from_secs(20), f)
        };
        node.take_settings(pushed("old", "a.exe"));
        wait("the first settings", &|| watched() == ["a.exe"]);
        let blocked = d.join(PUSHED).join("new.toml");
        std::fs::create_dir(&blocked).unwrap();
        node.take_settings(pushed("new", "b.exe"));
        let said = || sup.warnings().iter().any(|w| w.contains("tried again"));
        wait("the warning", &said);
        assert!(d.join(PUSHED).join("old.toml").is_file(), "kept meanwhile");
        std::fs::remove_dir(&blocked).unwrap();
        wait("the new settings", &|| watched() == ["b.exe"]);
        assert!(!said());
        assert!(!d.join(PUSHED).join("old.toml").exists());
        sup.stop();
        node.stop();
    }

    /// The bad values of an outage are told until they are taken, once; the next outage's
    /// anew.
    #[test]
    fn an_outage_is_told_until_it_is_taken() {
        let mut o = Outage::default();
        assert!(!o.untold());
        for _ in 0..2 {
            assert!(o.failed(), "new: logged");
            assert!(o.untold());
            o.told(false);
            assert!(!o.failed(), "the same outage: not logged again");
            assert!(o.untold(), "not taken: told again");
            o.told(true);
            assert!(!o.failed());
            assert!(!o.untold(), "once taken");
            o.answered();
        }
        // It answers before they were taken: nothing bad left to tell.
        assert!(o.failed());
        o.answered();
        assert!(!o.untold());
    }

    /// After a change of the active site the modules start anew and what is said only when it
    /// changes is said again, with no pushed file to take away.
    #[test]
    fn another_site_is_told_everything_again() {
        let d = idn_common::testing::TempDir::new("modules-site");
        let node = LinkClient::start(crate::link::client::LinkConfig {
            state_dir: d.to_path_buf(),
            name: "site".into(),
            version: "test".into(),
            sites: None,
            settings: None,
            carrier: None,
        })
        .unwrap();
        let sup = Supervisor::start(node.clone(), d.to_path_buf());
        let update = idn_open_protocol::update::Progress {
            state: "done".into(),
            version: "2.0.0".into(),
            ..Default::default()
        };
        let say = || crate::link::update::report(&node, &d, &update);
        let queued = || node.status().queued;
        // (The modules' own values: the health module and the rest are off here.)
        let modules = || sup.running.lock_ok().as_ref().unwrap().stop.clone();
        // (`node/restart_needed` as they started, and `node/carrier` from the updates' watch.)
        idn_common::testing::wait_for("the first values", Duration::from_secs(20), || {
            queued() == 2
        });
        say();
        let before = queued();
        say();
        sup.reload();
        assert_eq!(queued(), before, "nothing new to say");
        let old = modules();
        sup.site_changed();
        assert!(old.load(Ordering::Relaxed), "the modules started anew");
        assert_eq!(queued(), before + 1, "node/restart_needed said again");
        say();
        assert_eq!(queued(), before + 2, "node/update said again");
        sup.stop();
        node.stop();
    }

    #[test]
    fn the_settings_stay_in_force_while_the_modules_reload() {
        let d = idn_common::testing::TempDir::new("modules-reload");
        std::fs::create_dir_all(d.join("modules")).unwrap();
        let action = "[[action]]\nname = \"restart-sql\"\nrun = [\"true\"]\n";
        std::fs::write(d.join("modules/a.toml"), action).unwrap();
        let node = LinkClient::start(crate::link::client::LinkConfig {
            state_dir: d.to_path_buf(),
            name: "reload".into(),
            version: "test".into(),
            sites: None,
            settings: None,
            carrier: None,
        })
        .unwrap();
        let sup = Supervisor::start(node.clone(), d.to_path_buf());
        assert_eq!(sup.settings().action.len(), 1);
        // A service the streams refuse: its warning is added after the old set was stopped
        // and before the new one is in place, so seeing it puts the reload in that window.
        std::fs::write(
            d.join("modules/a.toml"),
            format!("{action}[[service]]\nname = \"idn.bad\"\ntarget = \"127.0.0.1:1\"\n"),
        )
        .unwrap();
        // Held here, the reload waits at its end (`node/restart_needed`).
        let said = sup.restart_said.lock_ok();
        let reload = {
            let sup = sup.clone();
            std::thread::spawn(move || sup.reload())
        };
        let mut n = 0;
        while !sup.warnings().iter().any(|w| w.contains("not idn.")) {
            n += 1;
            assert!(n < 3000, "the reload never got to its streams");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            sup.settings()
                .action
                .iter()
                .map(|a| a.name.as_str())
                .collect::<Vec<_>>(),
            ["restart-sql"],
            "the old settings, not none"
        );
        drop(said);
        reload.join().unwrap();
        assert_eq!(sup.settings().service.len(), 1);
        node.stop();
    }

    /// Sites a test sets: the one in `slot` is active, or none.
    struct TestSites {
        key: idn_open_protocol::trust::pki::KeyFile,
        slot: Mutex<Option<&'static str>>,
        ca: Vec<u8>,
    }

    impl crate::link::sites::SiteStore for TestSites {
        fn key(&self) -> &idn_open_protocol::trust::pki::KeyFile {
            &self.key
        }
        fn active(&self) -> Option<crate::link::sites::LinkSite> {
            let slot = (*self.slot.lock_ok())?;
            Some(crate::link::sites::LinkSite {
                slot: slot.into(),
                urls: vec!["ws://127.0.0.1:1/l".into()],
                ca: self.ca.clone(),
                cert: Vec::new(),
                crl: Vec::new(),
                name: String::new(),
                tags: BTreeMap::new(),
            })
        }
        fn join(&self, _j: &crate::link::sites::Joined) -> io::Result<String> {
            Err(io::Error::other("no joins here"))
        }
        fn keep_crl(&self, _slot: &str, _der: &[u8]) {}
        fn revoked(&self, _site: &crate::link::sites::LinkSite) {}
        fn leave(&self) -> io::Result<()> {
            Ok(())
        }
    }

    /// What came on the link of a site switched away from is not taken as the new site's:
    /// its cloud backup plan isn't kept, its commands aren't run.
    #[test]
    fn a_plan_of_a_site_switched_away_from_is_not_kept() {
        use idn_open_protocol::trust::pki::{Ca, KeyFile};
        let d = idn_common::testing::TempDir::new("modules-old-plan");
        let sites = Arc::new(TestSites {
            key: KeyFile::load_or_create(&d.join("device.key")).unwrap(),
            slot: Mutex::new(Some("site-1")),
            ca: Ca::from_key(KeyFile::generate().unwrap())
                .unwrap()
                .cert_der(),
        });
        let node = LinkClient::start(crate::link::client::LinkConfig {
            state_dir: d.join("link"),
            name: "plan".into(),
            version: "test".into(),
            sites: Some(sites.clone()),
            settings: None,
            carrier: None,
        })
        .unwrap();
        let sup = Supervisor::start(node.clone(), d.to_path_buf());
        let plan = serde_json::json!({"plan": {"location": "loc-1", "folder": "IDN",
            "machine": "box", "from_hour": 0, "to_hour": 0}})
        .to_string();
        let send = |slot: &str| cloud_item(&node, &sup.cloud, slot, plan.as_bytes());
        assert!(sup.is_from_active("site-1"));
        send("site-1").expect("the active site's plan");
        // The switch: what the first site sent and is still on its way comes after it.
        *sites.slot.lock_ok() = Some("site-2");
        node.refresh_site();
        sup.cloud.forget_plan();
        assert!(!sup.is_from_active("site-1"), "its commands aren't run");
        let no = send("site-1").expect_err("the last site's plan");
        assert_eq!(no.code, Code::Conflict);
        let none = cloud_item(&node, &sup.cloud, "site-2", br#"{"status": true}"#).unwrap();
        assert!(
            none["backup"].is_null() && none["plan_error"] == "",
            "{none}"
        );
        send("site-2").expect("the new site's plan");
        sup.stop();
        node.stop();
    }
}
