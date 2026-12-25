//! The device in a site, as a machine with no IDN Node (idn-node.md §N.43, §N.44): it
//! joins by a pairing code or by approval on the LAN (the trust connection, which also
//! gives the site-signed HTTPS certificate and the options token checks need), or by an
//! `IDNJ1-…` join token over the machine link. One key and one site slot serve both, as
//! on a Node: `state/device.key`, `state/sites/site-1/`.
//!
//! On the trust connection it sends a small report (the display service, its health) so
//! the Site Manager lists it with the other machines; over the link it sends health
//! values and takes files (copied into the media cache by name, where the display's logo
//! and slideshow are looked for). Commands over the link are none of its business yet:
//! each is answered "unknown". The app queues its own messages, values and files in the
//! same outbox (idn-link.md §L.6).

use crate::events::SiteEvent;
use crate::health;
use idn_common::sync::LockOk as _;
use idn_link::config::{OutboxConfig, Settings};
use idn_link::machine::client::{LinkClient, LinkConfig, Value};
use idn_link::machine::sites::{Joined, LinkSite, OnLeave, SiteStore, Standalone, ca_id};
use idn_open_protocol::discovery::site::find_sites;
use idn_open_protocol::trust::{DeviceRole, Enrollment, EnrollmentConfig, TrustState};
use idn_open_protocol::xml::Element;
use serde_json::{Value as Json, json};
use std::collections::VecDeque;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The one site slot (the link's standalone store's).
const SLOT: &str = "site-1";
/// The outbox's limit on a device's flash, in MB, unless the app sets one.
pub const OUTBOX_MB: u64 = 64;
/// The app's outbox limit at least (as a desktop Node's), and at most (a desktop Node's
/// default), in MB.
pub const OUTBOX_MIN_MB: u64 = 16;
pub const OUTBOX_MAX_MB: u64 = 1024;
/// How long a site is looked for on the LAN.
const FIND_FOR: Duration = Duration::from_secs(3);
/// How often a site joined by token is looked for on the LAN (its trust connection).
const ADOPT_EVERY: Duration = Duration::from_secs(30);
/// The report: on a change at most every 2 s, else every 30 s.
const REPORT_MIN: Duration = Duration::from_secs(2);
const REPORT_EVERY: Duration = Duration::from_secs(30);
/// Health readings, every minute.
const HEALTH_EVERY: Duration = Duration::from_secs(60);
/// A trust connection down this long while the link is up: the device counts as off its
/// site's network.
const LAN_GONE: Duration = Duration::from_secs(20);
/// Events kept for the app at most.
const MAX_EVENTS: usize = 64;

/// The device's site: its trust connection (if any), its link, and what the app is told.
pub struct Site {
    state: PathBuf,
    name: String,
    version: String,
    cache: Option<PathBuf>,
    link: LinkClient,
    store: Arc<Store>,
    enrollment: Mutex<Option<Arc<Enrollment>>>,
    /// The site held from the slot's files alone (no trust connection: off site), for
    /// `link/1` with the site's certificates on a direct path (idn-link.md §L.4.6). Never
    /// the device's membership for tokens or the LAN port: its options aren't kept.
    files_member: Mutex<Option<Arc<Enrollment>>>,
    /// The device is on its site's network ([`Site::on_lan`]).
    on_lan: AtomicBool,
    lan_down_since: Mutex<Option<Instant>>,
    /// The Discovery Server the app gave, if any (else the site is looked for on the LAN).
    discovery: Option<String>,
    events: Mutex<VecDeque<SiteEvent>>,
    /// Health readings last taken, for the report too.
    health: Mutex<Vec<health::Reading>>,
    /// The display's own part of the report (its state and figures).
    display: Box<dyn Fn() -> Option<Element> + Send + Sync>,
    stop: AtomicBool,
    /// One trust connection started at a time (the agent's LAN adoption and the app's
    /// join could both start one).
    starting: Mutex<()>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl Site {
    /// Starts the link (it waits until the device has a site) and the agent's thread;
    /// `outbox_mb`: the outbox's limit.
    pub fn start(
        state: &Path,
        name: &str,
        cache: Option<PathBuf>,
        discovery: Option<String>,
        outbox_mb: u64,
        display: Box<dyn Fn() -> Option<Element> + Send + Sync>,
    ) -> io::Result<Arc<Site>> {
        std::fs::create_dir_all(state)?;
        let store = Arc::new(Store {
            slot: Standalone::open(state)?,
            on_crl: Mutex::new(None),
        });
        let link = LinkClient::start(LinkConfig {
            state_dir: state.to_owned(),
            name: name.to_owned(),
            version: env!("CARGO_PKG_VERSION").into(),
            sites: Some(store.clone() as Arc<dyn SiteStore>),
            settings: Some(Settings {
                outbox: Some(OutboxConfig {
                    max_mb: Some(outbox_mb),
                }),
                ..Default::default()
            }),
            carrier: None,
        })?;
        let site = Arc::new(Site {
            state: state.to_owned(),
            name: name.to_owned(),
            version: env!("CARGO_PKG_VERSION").into(),
            cache,
            link,
            store,
            enrollment: Mutex::new(None),
            files_member: Mutex::new(None),
            on_lan: AtomicBool::new(false),
            lan_down_since: Mutex::new(None),
            discovery,
            events: Mutex::new(VecDeque::new()),
            health: Mutex::new(Vec::new()),
            display,
            stop: AtomicBool::new(false),
            starting: Mutex::new(()),
            thread: Mutex::new(None),
        });
        // A revocation list the link writes into the slot: taken up at once by the
        // memberships (as the Node does), not when the slot is next looked at.
        let w = Arc::downgrade(&site);
        *site.store.on_crl.lock_ok() = Some(Box::new(move || {
            if let Some(s) = w.upgrade() {
                s.reload_crl();
            }
        }));
        // Commands over the link: none handled here yet.
        if let Some(mut rx) = site.link.commands() {
            let _ = std::thread::Builder::new()
                .name("idn-site-commands".into())
                .spawn(move || {
                    while let Some(c) = rx.blocking_recv() {
                        c.unknown();
                    }
                });
        }
        // (The agent holds the site weakly: dropped, the site stops.)
        let s = Arc::downgrade(&site);
        let t = match std::thread::Builder::new()
            .name("idn-site".into())
            .spawn(move || run(s))
        {
            Ok(t) => t,
            Err(e) => {
                site.link.stop();
                return Err(e);
            }
        };
        *site.thread.lock_ok() = Some(t);
        Ok(site)
    }

    /// What the site's tokens are checked with as the link last said: for a device in the
    /// site by its link alone (no trust connection, e.g. off-site).
    pub fn link_keys(&self) -> Option<idn_web::SiteKeys> {
        self.link.site_keys()
    }

    /// Serves a machine API on the link as `name` (idn-link.md §L.9.5): the Site Manager
    /// forwards requests for it (`/api/machines/{fp}/display/…` for `display.api`).
    pub fn serve_api(
        &self,
        name: &str,
        handler: Arc<dyn Fn(idn_web::Request) -> idn_web::Response + Send + Sync>,
    ) -> io::Result<()> {
        idn_link::http::serve(self.link.streams(), name, handler)
    }

    /// The device's machine link (off-site viewing opens `site.media` on it).
    pub fn link(&self) -> &LinkClient {
        &self.link
    }

    /// Queues the app's message for the Site Manager (idn-link.md §L.6.1): its id (hex)
    /// once it is in the outbox. Types under `idn.` are the protocol's, under `audit.`
    /// the device's own records, as on a Node (§N.46).
    pub fn queue_message(&self, kind: &str, payload: Vec<u8>) -> io::Result<String> {
        if kind.starts_with("idn.") || kind.starts_with("audit.") {
            return Err(idn_common::err::invalid_input(format!(
                "{kind}: types under idn. are the protocol's, under audit. the device's own"
            )));
        }
        self.link.send(kind, payload)
    }

    /// Queues the app's values (idn-link.md §L.6.2, [`app_values`]): their id (hex) once
    /// they are in the outbox.
    pub fn queue_values(&self, values: &[Value]) -> io::Result<String> {
        self.link.send_values(values)
    }

    /// Queues the file at `path` named `name` (idn-link.md §L.9.2): copied first (it may
    /// change or go afterwards), inside its item when small, else offered for the Site
    /// Manager to fetch. Its id (hex) once queued. Blocks while it is copied.
    pub fn queue_file(&self, name: &str, path: &Path) -> io::Result<String> {
        if !path.is_absolute() {
            return Err(idn_common::err::invalid_input(format!(
                "{}: a full path is needed",
                path.display()
            )));
        }
        let meta = std::fs::metadata(path)
            .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))?;
        if !meta.is_file() {
            return Err(idn_common::err::invalid_input(format!(
                "{}: not a file",
                path.display()
            )));
        }
        self.link.files().offer_path(&self.link, path, name)
    }

    fn slot(&self) -> PathBuf {
        self.state.join("sites").join(SLOT)
    }

    /// The membership now (the trust connection), for the HTTPS port and token checks.
    pub fn enrollment(&self) -> Option<Arc<Enrollment>> {
        self.enrollment.lock_ok().clone()
    }

    /// The device is on its site's network: it holds a trust connection there (found on
    /// this network), and hasn't had it down for [`LAN_GONE`] while its link is up. (A
    /// Site Manager that is down takes both down: the device stays on the network, where
    /// its feeds play without it.)
    pub fn on_lan(&self) -> bool {
        self.on_lan.load(Ordering::Relaxed)
    }

    /// [`on_lan`](Self::on_lan) followed: the trust connection's state and the link's now.
    fn follow_lan(&self, e: Option<&Arc<Enrollment>>, now: Instant) {
        let up = e.is_some_and(|e| matches!(e.state(), TrustState::Enrolled { connected: true }));
        let mut down = self.lan_down_since.lock_ok();
        let on = match e {
            None => {
                *down = None;
                false
            }
            Some(_) if up => {
                *down = None;
                true
            }
            Some(_) => {
                let since = *down.get_or_insert(now);
                now.duration_since(since) < LAN_GONE || !self.link.status().connected
            }
        };
        self.on_lan.store(on, Ordering::Relaxed);
    }

    /// The site's certificates from the slot's files, while the device holds its site by
    /// the link alone: for direct paths' `link/1` (none with a trust connection, which
    /// serves instead).
    pub fn files_member(&self) -> Option<Arc<Enrollment>> {
        self.files_member.lock_ok().clone()
    }

    /// The files-only membership started or closed as the device's site is held: only
    /// while there's a slot and no trust connection.
    fn follow_files_member(&self, lan: bool) {
        let want = !lan && self.slot().join("device.crt").exists() && self.slot_ca().is_some();
        let mut m = self.files_member.lock_ok();
        if !want {
            if let Some(e) = m.take() {
                e.close();
            }
            return;
        }
        // (Revocations the link writes into the slot are taken up as they are written:
        // [`Site::reload_crl`].)
        if m.is_some() {
            return;
        }
        let slot = self.slot();
        let key = slot.join("device.key");
        if !key.exists() && std::fs::copy(self.state.join("device.key"), &key).is_err() {
            return;
        }
        // (No server: the membership is its files, no connection to an authority.)
        match Enrollment::start(EnrollmentConfig {
            discovery_server: String::new(),
            state_dir: slot,
            name: format!("{} (Display)", self.name),
            role: DeviceRole::Input,
            passphrase: None,
        }) {
            Ok(e) => *m = Some(e),
            Err(e) => idn_open_protocol::log::log(&format!("site: the slot's certificates: {e}")),
        }
    }

    /// The slot's revocation list read again by the memberships held (the trust
    /// connection's, the files-only one): the link has just written a newer one.
    fn reload_crl(&self) {
        for e in [self.enrollment(), self.files_member()]
            .into_iter()
            .flatten()
        {
            e.reload_crl();
        }
    }

    /// Joins with a pairing code from the Site Manager (on the LAN).
    pub fn join_code(&self, code: &str) -> io::Result<()> {
        let e = match self.enrollment() {
            Some(e) => e,
            None => self.start_lan(None)?,
        };
        e.join_with_code(code)?;
        // (In place of a join by token still waiting to be admitted.)
        self.link.cancel_waiting();
        Ok(())
    }

    /// Asks to join on the LAN; an administrator approves it at the Site Manager,
    /// comparing the code the app shows (the state's `code`).
    pub fn join_approval(&self) -> io::Result<()> {
        match self.enrollment() {
            Some(e) => {
                e.retry_now();
                Ok(())
            }
            None => self.start_lan(None).map(|_| ()),
        }
    }

    /// Joins with an `IDNJ1-…` token (over the link: on the LAN or off-site; no
    /// approval).
    pub fn join_token(&self, token: &str) -> io::Result<()> {
        let st = self.link.enrol(token.trim())?;
        self.event(SiteEvent::JoinedByToken { link: json!(st) });
        Ok(())
    }

    /// Leaves the site: the link told, the membership dropped, the slot cleared.
    pub fn leave(&self) -> io::Result<()> {
        // (Under `starting`: the agent's LAN adoption can't start the site again
        // meanwhile; after, there is no slot to adopt.)
        let _one = self.starting.lock_ok();
        if let Some(e) = self.enrollment.lock_ok().take() {
            let _ = e.tell_leaving();
            e.close();
        }
        if let Some(e) = self.files_member.lock_ok().take() {
            e.close();
        }
        let r = self.link.leave();
        let _ = std::fs::remove_dir_all(self.slot());
        self.event(SiteEvent::Left);
        r
    }

    /// Where the device stands: its trust state, the link's status.
    pub fn state(&self) -> Json {
        let trust = self.enrollment().map(|e| e.state());
        json!({
            "trust": trust.as_ref().map(trust_json).unwrap_or(json!({"state": "none"})),
            "link": self.link.status(),
            "fingerprint": self.enrollment().map(|e| e.fingerprint()),
        })
    }

    /// The next event for the app (`{"t": "site", …}`), if any.
    pub fn next_event(&self) -> Option<Json> {
        self.events.lock_ok().pop_front().map(|e| e.to_json())
    }

    /// Stops the link, the trust connection and the agent's thread (waits for it).
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        idn_common::worker::join_taken(&self.thread);
        self.link.stop();
        // (Under `starting`: none is being started now, so none is left running.)
        let _g = self.starting.lock_ok();
        if let Some(e) = self.enrollment.lock_ok().take() {
            e.close();
        }
        if let Some(e) = self.files_member.lock_ok().take() {
            e.close();
        }
    }

    fn event(&self, e: SiteEvent) {
        let mut q = self.events.lock_ok();
        if q.len() >= MAX_EVENTS {
            q.pop_front();
        }
        q.push_back(e);
    }

    /// Starts the trust connection to `server` (none: the app's, else the site found on
    /// the LAN: one with the slot's CA if the device has one, else the only one there).
    fn start_lan(&self, server: Option<String>) -> io::Result<Arc<Enrollment>> {
        self.start_lan_as(server, false)
    }

    /// As [`start_lan`](Self::start_lan); `adopt`: the agent taking up a site the device
    /// holds, only ever the site with the slot's CA (never "the only one there").
    fn start_lan_as(&self, server: Option<String>, adopt: bool) -> io::Result<Arc<Enrollment>> {
        let _one = self.starting.lock_ok();
        if let Some(e) = self.enrollment() {
            return Ok(e);
        }
        if self.stop.load(Ordering::Relaxed) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "stopping"));
        }
        let server = match server.or_else(|| self.discovery.clone()) {
            Some(s) => s,
            None => {
                // (The slot's CA read first: a leave meanwhile leaves none.)
                let mine = self.slot_ca();
                if adopt && mine.is_none() {
                    return Err(io::Error::new(io::ErrorKind::NotFound, "no site held"));
                }
                let sites = find_sites(FIND_FOR);
                if adopt && self.slot_ca() != mine {
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "the site was left",
                    ));
                }
                let pick = match &mine {
                    Some(ca) => sites.iter().find(|s| &s.ca == ca),
                    None if sites.len() == 1 => sites.first(),
                    None if sites.is_empty() => None,
                    None => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            format!(
                                "{} sites on this network: give the site's address",
                                sites.len()
                            ),
                        ));
                    }
                };
                pick.map(|s| s.server()).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::NotFound, "no IDN site found on this network")
                })?
            }
        };
        // The slot shares the device's one key (the link's).
        let slot = self.slot();
        std::fs::create_dir_all(&slot)?;
        let key = slot.join("device.key");
        if !key.exists() {
            std::fs::copy(self.state.join("device.key"), &key)?;
        }
        let e = Enrollment::start(EnrollmentConfig {
            discovery_server: server,
            state_dir: slot,
            name: format!("{} (Display)", self.name),
            role: DeviceRole::Input,
            passphrase: None,
        })?;
        idn_web::lan::use_membership(&e);
        *self.enrollment.lock_ok() = Some(e.clone());
        Ok(e)
    }

    /// The site CA's id of the slot, if the device holds a site.
    fn slot_ca(&self) -> Option<String> {
        ca_id(&std::fs::read(self.slot().join("ca.crt")).ok()?)
    }

    /// One turn of the agent: the trust connection taken up, its state told, node
    /// settings answered, the report, health, files.
    fn step(&self, st: &mut RunState) {
        let now = Instant::now();
        let e = self.enrollment();
        // A site held without its trust connection: looked for on the LAN (off-site, or
        // the Site Manager not on this network: the link only).
        if e.is_none() && self.slot_ca().is_some() && now >= st.adopt_at {
            st.adopt_at = now + ADOPT_EVERY;
            let _ = self.start_lan_as(None, true);
        }
        self.follow_lan(e.as_ref(), now);
        self.follow_files_member(self.on_lan());
        if let Some(e) = &e {
            let ts = e.state();
            if st.last_trust.as_ref() != Some(&ts) {
                self.event(SiteEvent::Trust(trust_json(&ts)));
                st.last_trust = Some(ts.clone());
            }
            if matches!(ts, TrustState::Enrolled { connected: true }) {
                while let Some(m) = e.next_node_set(Duration::ZERO) {
                    e.send_to_authority(&self.node_set(&m));
                }
                // (Built only once [`REPORT_MIN`] has passed: none goes sooner, and it
                // was built at every turn to be compared.)
                let may = st
                    .report_at
                    .is_none_or(|t| now.duration_since(t) >= REPORT_MIN);
                if may {
                    let r = self.report();
                    let x = steady(&r);
                    let due = st.report_at.is_none_or(|t| {
                        let since = now.duration_since(t);
                        (x != st.last_report && since >= REPORT_MIN) || since >= REPORT_EVERY
                    });
                    if due {
                        e.send_to_authority(&r);
                        st.last_report = x;
                        st.report_at = Some(now);
                    }
                }
            } else {
                st.report_at = None;
            }
        }
        if st
            .health_at
            .is_none_or(|t| now.duration_since(t) >= HEALTH_EVERY)
        {
            st.health_at = Some(now);
            let h = health::read(&mut st.cpu);
            if self.link.status().enrolled && !h.is_empty() {
                let values: Vec<Value> = h
                    .iter()
                    .map(|(n, v)| Value {
                        name: n.clone(),
                        value: v.clone(),
                        time_ms: 0,
                        quality: "good".into(),
                    })
                    .collect();
                let _ = self.link.send_values(&values);
            }
            *self.health.lock_ok() = h;
        }
        let files = st.files.get_or_insert_with(|| self.link.files().events());
        let mut got = Vec::new();
        let mut lagged = false;
        loop {
            match files.try_recv() {
                Ok(f) => got.push(f),
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => lagged = true,
                Err(_) => break,
            }
        }
        if lagged {
            // Events missed: every file held, those not in the cache yet.
            got = self.link.files().list();
        }
        for f in got {
            if st.taken.insert(f.id.clone()) || !lagged {
                self.take_file(&f.id, &f.name);
            }
        }
    }

    /// A file the Site Manager sent: put in the media cache under its name (the newest
    /// of a name wins), where the display's logo and slideshow are found.
    fn take_file(&self, id: &str, name: &str) {
        let (Some(cache), Some((path, _))) = (&self.cache, self.link.files().get(id)) else {
            return;
        };
        let name = Path::new(name);
        let Some(file) = name.file_name().filter(|_| {
            name.components()
                .all(|c| matches!(c, std::path::Component::Normal(_)))
        }) else {
            return;
        };
        let to = cache.join(file);
        let tmp = cache.join(format!(".{id}.part"));
        let r = std::fs::hard_link(&path, &tmp)
            .or_else(|_| std::fs::copy(&path, &tmp).map(|_| ()))
            .and_then(|()| std::fs::rename(&tmp, &to));
        match r {
            Ok(()) => self.event(SiteEvent::File {
                id: id.to_owned(),
                name: file.to_string_lossy().into_owned(),
                path: to,
            }),
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                self.event(SiteEvent::FileError(format!("{}: {e}", to.display())));
            }
        }
    }

    /// The report for the Site Manager's machine list (idn-node.md §N.11.2): the display
    /// service and its health; nothing a Node has that this device hasn't.
    fn report(&self) -> Element {
        use idn_open_protocol::node::report::{self, HealthValue};
        // The parts every reporter shares (idn_open_protocol::node::report).
        let head = report::Head {
            build: idn_open_protocol::build_line(),
            version: self.version.clone(),
            uptime_s: crate::clock::uptime_s(),
            name: self.name.clone(),
            host: self.name.clone(),
            state: "enrolled".into(),
            lan_port: 0,
            platform: "android".into(),
            cpu_percent: None,
            gpu_percent: None,
        };
        let mut r = head
            .element()
            .with_child(Element::new("apps").with_attr("display", "true"))
            .with_child(
                Element::new("service")
                    .with_attr("id", "display")
                    .with_attr("kind", "display")
                    .with_attr("title", "IDN Display service")
                    .with_attr("state", "running")
                    .with_attr("on", "true"),
            );
        let at = idn_link::wire::now_ms();
        let values: Vec<HealthValue> = self
            .health
            .lock_ok()
            .iter()
            .map(|(n, v)| HealthValue {
                name: n.clone(),
                value: v.clone(),
                time_ms: at,
            })
            .collect();
        if let Some(h) = report::health_element(&values) {
            r = r.with_child(h);
        }
        if let Some(d) = (self.display)() {
            r = r.with_child(d);
        }
        r
    }

    /// A Node setting from the Site Manager (§N.11.2): the link's addresses are taken;
    /// the rest are a Node's, refused.
    fn node_set(&self, m: &Element) -> Element {
        let reply =
            Element::new("idn_node_set_result").with_attr("id", m.attr("id").unwrap_or("0"));
        let mut took = false;
        if let Some(urls) = m.attr("link_urls") {
            let list: Vec<String> = urls.split_whitespace().map(str::to_owned).collect();
            self.store.keep_urls(SLOT, &list);
            took = true;
        }
        let others = m
            .attrs
            .iter()
            .filter(|(k, _)| !matches!(k.as_str(), "id" | "link_urls"))
            .count();
        if others > 0 && !took {
            reply
                .with_attr("ok", "false")
                .with_attr("error", "not on an Android display")
        } else {
            reply.with_attr("ok", "true")
        }
    }
}

/// The link's site store: the standalone slot (`state/sites/site-1/`), with each newer
/// revocation list the link writes there handed on at once ([`Site::reload_crl`]).
struct Store {
    slot: Standalone,
    /// Called after a newer revocation list is written.
    on_crl: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
}

impl SiteStore for Store {
    fn key(&self) -> &idn_open_protocol::trust::pki::KeyFile {
        self.slot.key()
    }

    fn active(&self) -> Option<LinkSite> {
        self.slot.active()
    }

    fn active_checked(&self) -> io::Result<Option<LinkSite>> {
        self.slot.active_checked()
    }

    fn join(&self, j: &Joined) -> io::Result<String> {
        self.slot.join(j)
    }

    fn keep_crl(&self, slot: &str, der: &[u8]) {
        self.slot.keep_crl(slot, der);
        if slot == SLOT
            && let Some(f) = self.on_crl.lock_ok().as_ref()
        {
            f();
        }
    }

    fn keep_urls(&self, slot: &str, urls: &[String]) {
        self.slot.keep_urls(slot, urls);
    }

    fn set_on_leave(&self, f: OnLeave) {
        self.slot.set_on_leave(f);
    }

    fn leave(&self) -> io::Result<()> {
        self.slot.leave()
    }
}

/// What the agent keeps between turns.
struct RunState {
    last_trust: Option<TrustState>,
    adopt_at: Instant,
    report_at: Option<Instant>,
    last_report: String,
    health_at: Option<Instant>,
    cpu: idn_common::machine::CpuUse,
    files: Option<tokio::sync::broadcast::Receiver<idn_link::files::FileInfo>>,
    /// The files put in the cache (by id).
    taken: std::collections::HashSet<String>,
}

/// The app's values from JSON, `[{"name", "value", "time_ms", "quality"}]` (a Node's
/// `POST /values`, §N.46): `time_ms` 0 or left out is now, `quality` `good` unless given.
/// Names under `health/` and `node/` are the device's own; none at all is refused.
pub fn app_values(json: &str) -> io::Result<Vec<Value>> {
    let v: Vec<Value> = serde_json::from_str(json)
        .map_err(|e| idn_common::err::invalid_input(format!("values: {e}")))?;
    if v.is_empty() {
        return Err(idn_common::err::invalid_input("values: none given"));
    }
    for x in &v {
        if x.name.trim().is_empty() {
            return Err(idn_common::err::invalid_input("values: a name is empty"));
        }
        if x.name.starts_with("health/") || x.name.starts_with("node/") {
            return Err(idn_common::err::invalid_input(format!(
                "{}: names under health/ and node/ are the device's own",
                x.name
            )));
        }
        if !matches!(x.quality.as_str(), "good" | "uncertain" | "bad" | "stale") {
            return Err(idn_common::err::invalid_input(format!(
                "{}: quality is good, uncertain, bad or stale",
                x.name
            )));
        }
    }
    Ok(v)
}

/// The agent's thread: a turn every 250 ms while the site is there and not stopped.
fn run(site: std::sync::Weak<Site>) {
    let mut st = RunState {
        last_trust: None,
        adopt_at: Instant::now(),
        report_at: None,
        last_report: String::new(),
        health_at: None,
        cpu: idn_common::machine::CpuUse::new(),
        files: None,
        taken: Default::default(),
    };
    loop {
        {
            let Some(s) = site.upgrade() else {
                return;
            };
            if s.stop.load(Ordering::Relaxed) {
                return;
            }
            s.step(&mut st);
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// The report as compared with the last one sent: without what moves with nothing having
/// happened (its uptime, the health values and when they were read, the display's frame
/// rate and dropped frames), as the Node and the Site Manager's status leave theirs out.
/// Those go with the report every [`REPORT_EVERY`], or with a change; compared whole, the
/// report went every 2 s.
fn steady(r: &Element) -> String {
    let mut r = r.clone();
    r.attrs.retain(|(k, _)| k != "uptime_s");
    r.children.retain(|c| c.name != "health");
    for c in r.children.iter_mut().filter(|c| c.name == "display") {
        c.attrs.retain(|(k, _)| k != "fps" && k != "dropped");
    }
    r.to_xml()
}

/// A trust state for the app: its name (`TrustState::name`, the Node's: an application
/// may embed both, so one state has one name, idn-node.md §N.11) and the state's own
/// values.
fn trust_json(s: &TrustState) -> Json {
    let mut j = json!({"state": s.name()});
    match s {
        TrustState::Pending { code } | TrustState::ConfirmCode { code } => j["code"] = json!(code),
        TrustState::Enrolled { connected } => j["connected"] = json!(connected),
        TrustState::WrongCode { left } => j["left"] = json!(left),
        TrustState::Error(e) => j["error"] = json!(e),
        _ => {}
    }
    j
}

#[cfg(test)]
mod tests {
    use super::*;

    fn site(dir: &Path) -> Arc<Site> {
        Site::start(
            dir,
            "Lobby left",
            Some(dir.join("media")),
            Some("127.0.0.1:1".into()),
            OUTBOX_MIN_MB,
            Box::new(|| None),
        )
        .unwrap()
    }

    #[test]
    fn a_new_device_holds_no_site_and_reports_the_display() {
        let d = std::env::temp_dir().join(format!("idn-site-{}", std::process::id()));
        let s = site(&d);
        let st = s.state();
        assert_eq!(st["trust"]["state"], "none");
        assert_eq!(st["link"]["enrolled"], false);
        let r = s.report();
        assert_eq!(r.attr("v"), Some("1"));
        assert_eq!(
            r.child("apps").and_then(|a| a.attr("display")),
            Some("true")
        );
        assert_eq!(
            r.child("service").and_then(|x| x.attr("id")),
            Some("display")
        );
        s.stop();
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_link_addresses_are_taken_and_other_node_settings_refused() {
        let d = std::env::temp_dir().join(format!("idn-site-set-{}", std::process::id()));
        let s = site(&d);
        let m = Element::new("idn_node_set")
            .with_attr("id", "7")
            .with_attr("link_urls", "idn://a:29206 wss://a/idn/link");
        let r = s.node_set(&m);
        assert_eq!((r.attr("id"), r.attr("ok")), (Some("7"), Some("true")));
        let m = Element::new("idn_node_set")
            .with_attr("id", "8")
            .with_attr("audio_rate", "48000");
        assert_eq!(s.node_set(&m).attr("ok"), Some("false"));
        s.stop();
        let _ = std::fs::remove_dir_all(&d);
    }

    /// The app's items wait in the outbox with no site (for the next one), each with its
    /// id; what the link or the device refuses never gets there.
    #[test]
    fn the_apps_items_are_queued_in_the_outbox() {
        let d = std::env::temp_dir().join(format!("idn-site-queue-{}", std::process::id()));
        let s = site(&d);
        let queued = || s.state()["link"]["queued"].as_u64().unwrap();
        assert_eq!(s.state()["link"]["limit_bytes"], OUTBOX_MIN_MB << 20);
        let id = s
            .queue_message("lobby.visitor", br#"{"count": 3}"#.to_vec())
            .unwrap();
        assert_eq!(id.len(), 32, "{id}");
        assert!(id.bytes().all(|b| b.is_ascii_hexdigit()), "{id}");
        let v = app_values(r#"[{"name": "lobby/visitors", "value": 3}]"#).unwrap();
        assert_ne!(s.queue_values(&v).unwrap(), id);
        let f = d.join("note.txt");
        std::fs::write(&f, b"seen").unwrap();
        s.queue_file("note.txt", &f).unwrap();
        assert_eq!(queued(), 3);
        // (Refused: the type's rule, the protocol's and the device's own types, the
        // payload's limit, a path that isn't a whole one or isn't a file.)
        for kind in ["Lobby", "", "idn.file", "audit.sql"] {
            assert!(s.queue_message(kind, Vec::new()).is_err(), "{kind}");
        }
        let big = vec![0; idn_link::wire::MAX_PAYLOAD + 1];
        assert!(s.queue_message("lobby.big", big).is_err());
        assert!(s.queue_file("x", Path::new("note.txt")).is_err());
        assert!(s.queue_file("x", &d.join("none.txt")).is_err());
        assert!(s.queue_file("x", &d).is_err());
        assert_eq!(queued(), 3);
        s.stop();
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_apps_values_are_named_and_checked() {
        let v = app_values(
            r#"[{"name": "a/b", "value": 1.5}, {"name": "c", "value": "on", "time_ms": 7, "quality": "stale"}]"#,
        )
        .unwrap();
        assert_eq!((v[0].time_ms, v[0].quality.as_str()), (0, "good"));
        assert_eq!((v[1].time_ms, v[1].quality.as_str()), (7, "stale"));
        for bad in [
            "[]",
            "{}",
            r#"[{"value": 1}]"#,
            r#"[{"name": " ", "value": 1}]"#,
            r#"[{"name": "health/cpu/percent", "value": 1}]"#,
            r#"[{"name": "node/update", "value": 1}]"#,
            r#"[{"name": "a", "value": 1, "quality": "fine"}]"#,
        ] {
            assert!(app_values(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn trust_states_are_named_as_the_node_names_them() {
        // The names in idn-node.md's `<identity state>` list (§N.11), in its order.
        let all = [
            (TrustState::Enrolled { connected: true }, "enrolled"),
            (TrustState::Pending { code: "1".into() }, "pending"),
            (TrustState::ConfirmCode { code: "1".into() }, "confirm"),
            (TrustState::WaitingForPairing, "waiting"),
            (TrustState::CodeNeeded, "code_needed"),
            (TrustState::CodeAccepted, "code_accepted"),
            (TrustState::WrongCode { left: 2 }, "wrong_code"),
            (TrustState::CodeExpired, "code_expired"),
            (TrustState::Denied, "denied"),
            (TrustState::Revoked, "revoked"),
            (TrustState::NoAuthority, "no_authority"),
            (TrustState::Starting, "starting"),
            (TrustState::Error("x".into()), "error"),
        ];
        for (s, name) in &all {
            assert_eq!(trust_json(s)["state"], *name);
        }
    }

    /// Two reports that differ only in their running numbers are the same report; a
    /// change in anything else isn't (it was sent every 2 s).
    #[test]
    fn a_report_changes_only_with_more_than_its_running_numbers() {
        let report = |up: &str, cpu: &str, fps: &str, state: &str| {
            Element::new("idn_node_report")
                .with_attr("uptime_s", up)
                .with_attr("name", "Lobby left")
                .with_child(Element::new("service").with_attr("state", state))
                .with_child(
                    Element::new("health").with_child(
                        Element::new("value")
                            .with_attr("name", "health/cpu/percent")
                            .with_attr("value", cpu)
                            .with_attr("time_ms", up),
                    ),
                )
                .with_child(
                    Element::new("display")
                        .with_attr("state", "playing")
                        .with_attr("fps", fps)
                        .with_attr("dropped", fps),
                )
        };
        let a = report("61", "3", "59.9", "running");
        assert_ne!(a.to_xml(), report("63", "5", "60", "running").to_xml());
        assert_eq!(steady(&a), steady(&report("63", "5", "60", "running")));
        assert_ne!(steady(&a), steady(&report("63", "5", "60", "stopped")));
        // (Only for comparing: the report sent keeps them.)
        assert_eq!(a.attr("uptime_s"), Some("61"));
    }

    #[test]
    fn a_trust_state_reads_for_the_app() {
        assert_eq!(
            trust_json(&TrustState::Pending {
                code: "482913".into()
            }),
            json!({"state": "pending", "code": "482913"})
        );
    }
}
