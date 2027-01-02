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
use idn_link::machine::sites::{Joined, LinkSite, OnLeave, SiteStore, Standalone, ca_id, urls_at};
use idn_open_protocol::discovery::site::find_sites;
use idn_open_protocol::trust::{DeviceRole, Enrollment, EnrollmentConfig, TrustState};
use idn_open_protocol::xml::Element;
use serde_json::{Value as Json, json};
use std::collections::VecDeque;
use std::io;
use std::net::SocketAddr;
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
/// A trust connection down this long: its site is looked for on the LAN again, at another
/// address.
const LAN_LOST: Duration = Duration::from_secs(60);
/// How long the addresses announced for the site are asked at one look at most (a flood of
/// forged announcements); the last one asked may take longer.
const PROVE_MOST: Duration = Duration::from_secs(15);
/// How often a link that is down is given the address the site is reached at on the LAN.
const LINK_LOOK_EVERY: Duration = Duration::from_secs(2);
/// The file in the slot with the address the site was last connected at.
const LAST_SERVER: &str = "last_server";
/// The files the site sent are looked over this often: one that isn't in the media cache
/// is put there.
const FILES_EVERY: Duration = Duration::from_secs(60);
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
    /// The Discovery Server it goes to (`address:port`).
    server: Mutex<String>,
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
    /// The site revoked this device, and it let go of it ([`Site::let_go`]): what the state
    /// says until it joins again or leaves.
    revoked: AtomicBool,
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
            revoked: AtomicBool::new(false),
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
            server: Mutex::new(String::new()),
            files_member: Mutex::new(None),
            on_lan: AtomicBool::new(false),
            lan_down_since: Mutex::new(None),
            discovery,
            events: Mutex::new(VecDeque::new()),
            health: Mutex::new(Vec::new()),
            display,
            stop: AtomicBool::new(false),
            revoked: AtomicBool::new(false),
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
        let want = !lan && self.holds_site();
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
        if let Err(e) = self.slot_key() {
            idn_open_protocol::log::log(&format!("site: the slot's key: {e}"));
            return;
        }
        let slot = self.slot();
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
        match self.enrollment() {
            Some(e) => e.join_with_code(code)?,
            // (With the code from the start: begun without, it asked for approval first.)
            None => drop(self.start_lan_as(None, false, Some(code))?),
        }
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
        self.revoked.store(false, Ordering::Relaxed);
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
        self.revoked.store(false, Ordering::Relaxed);
        self.event(SiteEvent::Left);
        r
    }

    /// The site revoked this device, as its link or its trust connection was told or the
    /// site's revocation list says: the device holds no site from now on (a restart
    /// doesn't join it again), and the app is told once. (It went on asking the site for
    /// ever.)
    fn let_go(&self, st: &mut RunState) {
        let _one = self.starting.lock_ok();
        // (Started again for a site joined since: [`Self::follow_files_member`].)
        if let Some(e) = self.files_member.lock_ok().take() {
            e.close();
        }
        // (Joined again meanwhile: that membership stays.)
        if self.holds_site() {
            return;
        }
        let mut told = false;
        if let Some(e) = self.enrollment.lock_ok().take() {
            // (Told on the LAN too, and the app with it.)
            told = e.state() == TrustState::Revoked && st.last_trust == Some(TrustState::Revoked);
            e.close();
        }
        if let Err(e) = self.store.slot.clear_without_certificate() {
            idn_open_protocol::log::log(&format!("site: what is left of the last site: {e}"));
        }
        st.last_trust = None;
        self.revoked.store(true, Ordering::Relaxed);
        if !told {
            self.event(SiteEvent::Trust(trust_json(&TrustState::Revoked)));
        }
    }

    /// Whether the site revoked this device, as told since the last look.
    fn was_revoked(&self) -> bool {
        let by_list = self
            .files_member()
            .is_some_and(|e| e.state() == TrustState::Revoked);
        self.store.revoked.swap(false, Ordering::Relaxed) || by_list
    }

    /// Whether the slot holds a site: its CA and this device's certificate from it.
    fn holds_site(&self) -> bool {
        self.slot().join("device.crt").exists() && self.slot_ca().is_some()
    }

    /// Where the device stands: its trust state, the link's status.
    pub fn state(&self) -> Json {
        let let_go = self.revoked.load(Ordering::Relaxed);
        let trust = self
            .enrollment()
            .map(|e| e.state())
            .or_else(|| let_go.then_some(TrustState::Revoked));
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
        self.start_lan_as(server, false, None)
    }

    /// As [`start_lan`](Self::start_lan); `adopt`: the agent taking up a site the device
    /// holds, only ever the site with the slot's CA (never "the only one there"). `code`: the
    /// join code typed, which the first join goes with.
    fn start_lan_as(
        &self,
        server: Option<String>,
        adopt: bool,
        code: Option<&str>,
    ) -> io::Result<Arc<Enrollment>> {
        let _one = self.starting.lock_ok();
        if let Some(e) = self.enrollment() {
            if let Some(code) = code {
                e.join_with_code(code)?;
            }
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
                let look = || {
                    if self.stop.load(Ordering::Relaxed) {
                        return Err(io::Error::new(io::ErrorKind::Interrupted, "stopping"));
                    }
                    let sites = find_sites(FIND_FOR);
                    let pick = match &mine {
                        Some(ca) => sites.iter().find(|s| announced_as(&s.ca, ca)),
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
                    })
                };
                let last = if adopt { self.last_server() } else { None };
                let at = last_or_found(last, |at| self.proven_at(at), look);
                if adopt && self.slot_ca() != mine {
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "the site was left",
                    ));
                }
                at?
            }
        };
        self.enrol_at(server, code)
    }

    /// The address the site held was last connected at, if one is kept.
    fn last_server(&self) -> Option<SocketAddr> {
        let s = std::fs::read_to_string(self.slot().join(LAST_SERVER)).ok()?;
        s.trim().parse().ok()
    }

    /// Whether the site the device holds answers at `at`: shown by its certificate, before
    /// anything is started there. (Another network may have another machine at that address.)
    fn proven_at(&self, at: SocketAddr) -> io::Result<()> {
        let site = self
            .store
            .active_checked()?
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no site held"))?;
        let key = self.store.key().clone();
        let creds = idn_link::tls::creds(key, site.cert, site.ca, Some(&site.crl))?;
        idn_open_protocol::trust::site_answers_at(at, &creds)
    }

    /// The address member `e` is connected at kept in the slot, for the next start: the site
    /// may not be found by its announcement then (a network that drops multicast).
    fn keep_server(&self, e: &Arc<Enrollment>) -> io::Result<()> {
        if !matches!(e.state(), TrustState::Enrolled { connected: true }) {
            return Ok(());
        }
        // (Under `starting`: a site left meanwhile doesn't get its folder back.)
        let _one = self.starting.lock_ok();
        let server = self.server.lock_ok().clone();
        let Ok(at) = server.parse::<SocketAddr>() else {
            return Ok(());
        };
        if self.last_server() == Some(at)
            || !self.enrollment().is_some_and(|now| Arc::ptr_eq(&now, e))
        {
            return Ok(());
        }
        // (A join by token may have put another site in the slot.)
        let of = e.creds().map(|c| c.anchor.ca_id().to_owned());
        if of.is_none() || of != self.slot_ca() || !self.holds_site() {
            return Ok(());
        }
        idn_common::fsutil::write_private(&self.slot().join(LAST_SERVER), server.as_bytes())
    }

    /// The trust connection to `server` started and held as the device's. (Called with
    /// `starting` held and none there.)
    fn enrol_at(&self, server: String, code: Option<&str>) -> io::Result<Arc<Enrollment>> {
        self.slot_key()?;
        let cfg = EnrollmentConfig {
            discovery_server: server.clone(),
            state_dir: self.slot(),
            name: format!("{} (Display)", self.name),
            role: DeviceRole::Input,
            passphrase: None,
        };
        let e = match code {
            Some(code) => Enrollment::start_with_code(cfg, code)?,
            None => Enrollment::start(cfg)?,
        };
        idn_web::lan::use_membership(&e);
        *self.server.lock_ok() = server;
        *self.enrollment.lock_ok() = Some(e.clone());
        self.revoked.store(false, Ordering::Relaxed);
        Ok(e)
    }

    /// The device's one key (the link's) put in the slot, whole: one that differs there is
    /// what a copy cut short left (a full disk, the power gone), and the membership never
    /// started with it.
    fn slot_key(&self) -> io::Result<()> {
        let slot = self.slot();
        std::fs::create_dir_all(&slot)?;
        let key = std::fs::read(self.state.join("device.key"))?;
        let to = slot.join("device.key");
        if std::fs::read(&to).ok().as_deref() != Some(key.as_slice()) {
            idn_common::fsutil::write_private(&to, &key)?;
        }
        Ok(())
    }

    /// Whether the site is to be looked for at another address: member `e`'s connection
    /// down for [`LAN_LOST`], and the address not the app's own choice ([`lost`]).
    fn lan_lost(&self, e: &Enrollment, now: Instant) -> bool {
        self.discovery.is_none() && lost(&e.state(), *self.lan_down_since.lock_ok(), now)
    }

    /// While the link is down and the site connected on the LAN: the link tries it at that
    /// address too, beside those it has. (They came from the link itself: with all of them
    /// out of date, after a move to another network, it never came up again.)
    fn link_follows(&self, e: &Enrollment) {
        if !matches!(e.state(), TrustState::Enrolled { connected: true })
            || self.link.status().connected
        {
            return;
        }
        let server = self.server.lock_ok().clone();
        if let Ok(SocketAddr::V4(at)) = server.parse()
            && let Some(site) = self.store.active()
            && let Some(urls) = urls_at(&site.urls, *at.ip())
        {
            self.store.keep_urls(&site.slot, &urls);
        }
    }

    /// The device's site looked for on the LAN: at another address than `old` goes to, once
    /// the site has shown its certificate there (an announcement alone is anyone's), the
    /// trust connection is made there, in place of `old`. (It went on asking the old
    /// address until the app was started again.)
    fn follow_server(&self, old: &Arc<Enrollment>) -> io::Result<()> {
        let Some(mine) = self.slot_ca() else {
            return Ok(());
        };
        let Some(creds) = old.creds() else {
            return Ok(());
        };
        let sites = find_sites(FIND_FOR);
        let now = self.server.lock_ok().clone();
        let asked = Instant::now();
        let server = moved_to(
            sites.iter().map(|s| (s.ca.as_str(), s.server())),
            &mine,
            &now,
        )
        .into_iter()
        .take_while(|_| asked.elapsed() < PROVE_MOST && !self.stop.load(Ordering::Relaxed))
        .find(|s| {
            s.parse::<SocketAddr>()
                .is_ok_and(|at| idn_open_protocol::trust::site_answers_at(at, &creds).is_ok())
        });
        let Some(server) = server else {
            return Ok(());
        };
        let _one = self.starting.lock_ok();
        // (As it was before the search: not left, joined again or stopped meanwhile.)
        let same = self.enrollment().is_some_and(|e| Arc::ptr_eq(&e, old));
        if !same
            || self.stop.load(Ordering::Relaxed)
            || self.slot_ca().as_ref() != Some(&mine)
            || !matches!(old.state(), TrustState::Enrolled { connected: false })
        {
            return Ok(());
        }
        idn_open_protocol::log::log(&format!("site: its Site Manager is at {server} now"));
        *self.enrollment.lock_ok() = None;
        old.close();
        self.enrol_at(server, None)?;
        *self.lan_down_since.lock_ok() = None;
        Ok(())
    }

    /// The site CA's id of the slot, if the device holds a site.
    fn slot_ca(&self) -> Option<String> {
        ca_id(&std::fs::read(self.slot().join("ca.crt")).ok()?)
    }

    /// One turn of the agent: files, the trust connection taken up, its state told, node
    /// settings answered, the report, health.
    fn step(&self, st: &mut RunState) {
        let now = Instant::now();
        // (Before the search for the site, which takes seconds.)
        self.take_files(&mut st.files, now);
        if self.was_revoked() {
            self.let_go(st);
        }
        let e = self.enrollment();
        // A site held without its trust connection: looked for on the LAN (off-site, or
        // the Site Manager not on this network: the link only). (Never one without its
        // certificate: that site revoked this device, and it asked to join it again.)
        if e.is_none() && self.holds_site() && now >= st.adopt_at {
            st.adopt_at = now + ADOPT_EVERY;
            let r = self.start_lan_as(None, true, None);
            let at = r.map(|_| self.server.lock_ok().clone());
            if let Some(line) = adopt_line(&mut st.adopt_said, at) {
                idn_open_protocol::log::log(&line);
            }
        }
        self.follow_lan(e.as_ref(), now);
        if let Some(e) = &e
            && now >= st.adopt_at
            && self.lan_lost(e, now)
        {
            st.adopt_at = now + ADOPT_EVERY;
            if let Err(e) = self.follow_server(e) {
                idn_open_protocol::log::log(&format!("site: its new address: {e}"));
            }
            // (The next turn goes on with the connection there is now.)
            return;
        }
        if let Some(e) = &e
            && now >= st.link_at
        {
            st.link_at = now + LINK_LOOK_EVERY;
            self.link_follows(e);
            let failed = self.keep_server(e).err().map(|e| e.to_string());
            if let Some(why) = &failed
                && st.keep_said != failed
            {
                idn_open_protocol::log::log(&format!("site: its address isn't kept: {why}"));
            }
            st.keep_said = failed;
        }
        self.follow_files_member(self.on_lan());
        if let Some(e) = &e {
            let ts = e.state();
            if st.last_trust.as_ref() != Some(&ts) {
                self.event(SiteEvent::Trust(trust_json(&ts)));
                st.last_trust = Some(ts.clone());
            }
            // (Told so on the LAN: the same.)
            if ts == TrustState::Revoked {
                self.let_go(st);
                return;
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
    }

    /// The files the Site Manager sent put in the media cache: each as it arrives, and at
    /// the start and every [`FILES_EVERY`] those that aren't there. (One that came before
    /// this listened, or with the disk full, or just before the app was ended, never got
    /// there, though the site had been told it arrived.)
    fn take_files(&self, st: &mut Files, now: Instant) {
        let Some(cache) = &self.cache else { return };
        let events = st.events.get_or_insert_with(|| self.link.files().events());
        let mut lagged = false;
        loop {
            match events.try_recv() {
                Ok(f) => self.take_file(cache, &f, &mut st.failed),
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => lagged = true,
                Err(_) => break,
            }
        }
        // (Events missed: looked over at once.)
        if !lagged
            && st
                .looked
                .is_some_and(|t| now.duration_since(t) < FILES_EVERY)
        {
            return;
        }
        st.looked = Some(now);
        // The newest of each name (the list is oldest first).
        let newest: std::collections::BTreeMap<_, _> = self
            .link
            .files()
            .list()
            .into_iter()
            .filter_map(|f| Some((cache_name(&f.name)?, f)))
            .collect();
        for (name, f) in newest {
            let Some((path, _)) = self.link.files().get(&f.id) else {
                continue;
            };
            if missing(&path, f.time_ms, &cache.join(name)) {
                self.take_file(cache, &f, &mut st.failed);
            }
        }
    }

    /// A file the Site Manager sent: put in the media cache under its name (the newest
    /// of a name wins), where the display's logo and slideshow are found. One that can't be
    /// is tried again when the files are next looked over; the app is told once (`failed`:
    /// those it was told of).
    fn take_file(
        &self,
        cache: &Path,
        f: &idn_link::files::FileInfo,
        failed: &mut std::collections::HashSet<String>,
    ) {
        let (Some(file), Some((path, _))) = (cache_name(&f.name), self.link.files().get(&f.id))
        else {
            return;
        };
        let to = cache.join(&file);
        match put_in(&path, &cache.join(format!(".{}.part", f.id)), &to) {
            Ok(()) => {
                failed.remove(&f.id);
                self.event(SiteEvent::File {
                    id: f.id.clone(),
                    name: file,
                    path: to,
                });
            }
            Err(e) => {
                if failed.insert(f.id.clone()) {
                    self.event(SiteEvent::FileError(format!("{}: {e}", to.display())));
                }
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
    /// The site revoked this device: its slot is gone, and the rest follows at the agent's
    /// next turn ([`Site::let_go`]).
    revoked: AtomicBool,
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

    fn revoked(&self, site: &LinkSite) {
        self.slot.revoked(site);
        // (Not said of a certificate from before a new join.)
        if matches!(self.slot.active_checked(), Ok(None)) {
            self.revoked.store(true, Ordering::Relaxed);
        }
    }

    fn set_on_leave(&self, f: OnLeave) {
        self.slot.set_on_leave(f);
    }

    fn leave(&self) -> io::Result<()> {
        self.slot.leave()
    }
}

/// Where the site held is: at `last`, the address it was last connected at, once `proven`
/// there; else where `look` finds it on the network. The error says why neither.
fn last_or_found(
    last: Option<SocketAddr>,
    proven: impl FnOnce(SocketAddr) -> io::Result<()>,
    look: impl FnOnce() -> io::Result<String>,
) -> io::Result<String> {
    let Some(at) = last else {
        return look();
    };
    match proven(at) {
        Ok(()) => Ok(at.to_string()),
        Err(why) => look().map_err(|e| {
            io::Error::new(
                e.kind(),
                format!("{e}, and not at {at}, where it was last: {why}"),
            )
        }),
    }
}

/// What the log is told of a look for the site held (`at`: where it is): when it starts to
/// fail, when the reason changes (`said`: the last one told) and when the site is found.
fn adopt_line(said: &mut Option<String>, at: io::Result<String>) -> Option<String> {
    match at {
        Ok(at) => {
            *said = None;
            Some(format!("site: its Site Manager is at {at}: connecting"))
        }
        // (Left or stopped meanwhile.)
        Err(e) if e.kind() == io::ErrorKind::Interrupted => None,
        Err(e) => {
            let why = e.to_string();
            if said.as_ref() == Some(&why) {
                return None;
            }
            let line = format!(
                "site: no connection on the network: {why} (tried again every {} s)",
                ADOPT_EVERY.as_secs()
            );
            *said = Some(why);
            Some(line)
        }
    }
}

/// Whether a member whose trust connection is in `state`, down since `down`, is to look for
/// its site at another address `now`: after [`LAN_LOST`] and for as long as it is down, the
/// link up or not (on another network both are down, and the device may be there long before
/// its Site Manager). Never while a join waits for a code or an approval (that isn't
/// `enrolled`).
fn lost(state: &TrustState, down: Option<Instant>, now: Instant) -> bool {
    matches!(state, TrustState::Enrolled { connected: false })
        && down.is_some_and(|t| now.saturating_duration_since(t) >= LAN_LOST)
}

/// Whether a site announced with the CA fingerprint `announced` is the one whose id is
/// `mine`: an id is the fingerprint's first 16 digits ([`ca_id`]), and an announcement gives
/// the fingerprint whole. (Compared as equal, a site held was never found again: a display
/// started again stayed without its site.)
fn announced_as(announced: &str, mine: &str) -> bool {
    !mine.is_empty() && announced.starts_with(mine)
}

/// The addresses the site with the CA `mine` has among `sites` (each its CA and its address)
/// other than `now`, which didn't answer: it may have moved to one of them.
fn moved_to<'a>(
    sites: impl Iterator<Item = (&'a str, String)>,
    mine: &str,
    now: &str,
) -> Vec<String> {
    sites
        .filter(|(ca, server)| announced_as(ca, mine) && server != now)
        .map(|(_, server)| server)
        .collect()
}

/// The name a file sent as `name` has in the media cache: none for one with a path that
/// leads anywhere else.
fn cache_name(name: &str) -> Option<String> {
    let name = Path::new(name);
    let file = name.file_name().filter(|_| {
        name.components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
    })?;
    Some(file.to_string_lossy().into_owned())
}

/// Whether the file received at `from` (whole at `time_ms`, Unix ms) is still to be put at
/// `to`: nothing is there, or an older file. A newer one is this file's copy, or one the app
/// put there since, which stays.
fn missing(from: &Path, time_ms: i64, to: &Path) -> bool {
    let Ok(there) = std::fs::metadata(to) else {
        return true;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        // (The same file under two names: a hard link has the time it was received.)
        if std::fs::metadata(from).is_ok_and(|f| f.ino() == there.ino() && f.dev() == there.dev()) {
            return false;
        }
    }
    #[cfg(not(unix))]
    let _ = from;
    there
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .is_some_and(|t| (t.as_millis() as i64) < time_ms)
}

/// The file at `from` put at `to` in one step, by way of `tmp`: linked, or copied where
/// links aren't possible.
fn put_in(from: &Path, tmp: &Path, to: &Path) -> io::Result<()> {
    // (Android empties an app's cache folder when it needs the room.)
    if let Some(folder) = to.parent() {
        std::fs::create_dir_all(folder)?;
    }
    // (One left by a run cut short may be a link to `from`: copied over, that emptied the
    // file received.)
    match std::fs::remove_file(tmp) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let r = std::fs::hard_link(from, tmp)
        .or_else(|_| std::fs::copy(from, tmp).map(|_| ()))
        .and_then(|()| std::fs::rename(tmp, to));
    if r.is_err() {
        let _ = std::fs::remove_file(tmp);
    }
    r
}

/// The files the site sent, as the agent follows them.
#[derive(Default)]
struct Files {
    /// Each as it arrives.
    events: Option<tokio::sync::broadcast::Receiver<idn_link::files::FileInfo>>,
    /// When they were last looked over.
    looked: Option<Instant>,
    /// Those the app was told can't be stored (by id).
    failed: std::collections::HashSet<String>,
}

/// What the agent keeps between turns.
struct RunState {
    last_trust: Option<TrustState>,
    adopt_at: Instant,
    /// Why the site held wasn't found, as last logged ([`adopt_line`]).
    adopt_said: Option<String>,
    /// Why its address couldn't be kept, as last logged ([`Site::keep_server`]).
    keep_said: Option<String>,
    /// When the link is next given the address the site is reached at ([`Site::link_follows`]).
    link_at: Instant,
    report_at: Option<Instant>,
    last_report: String,
    health_at: Option<Instant>,
    cpu: idn_common::machine::CpuUse,
    files: Files,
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
        adopt_said: None,
        keep_said: None,
        link_at: Instant::now(),
        report_at: None,
        last_report: String::new(),
        health_at: None,
        cpu: idn_common::machine::CpuUse::new(),
        files: Files::default(),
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

    /// Puts a site in the slot of `s`, as a join by token does.
    fn hold_a_site(s: &Site) {
        use idn_open_protocol::trust::pki::{Ca, KeyFile};
        let ca = Ca::from_key(KeyFile::generate().unwrap()).unwrap();
        let (cert, _) = ca.issue(&s.store.key().spki(), "Lobby", "input").unwrap();
        s.store
            .join(&Joined {
                ca: ca.cert_der(),
                cert,
                crl: Vec::new(),
                urls: vec!["ws://127.0.0.1:1/l".into()],
                name: "Lobby".into(),
                name_given: true,
                site_name: None,
                tags: Default::default(),
            })
            .unwrap();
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

    /// A site that revoked the device is let go of: the app is told once, the state says so,
    /// and a restart doesn't take the site up again. (It was asked for ever.)
    #[test]
    fn a_site_that_revoked_the_device_is_let_go() {
        let d = std::env::temp_dir().join(format!("idn-site-revoked-{}", std::process::id()));
        let s = site(&d);
        hold_a_site(&s);
        let held = s.store.active().expect("the site");
        // (The agent takes the site up on the LAN too.)
        let until = |what: &str, ok: &dyn Fn() -> bool| {
            let end = Instant::now() + Duration::from_secs(10);
            while !ok() {
                assert!(Instant::now() < end, "{what}");
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        until("a trust connection", &|| s.enrollment().is_some());
        s.store.revoked(&held);
        until("let go", &|| s.state()["trust"]["state"] == "revoked");
        std::thread::sleep(Duration::from_millis(600));
        assert!(s.enrollment().is_none() && s.files_member().is_none());
        assert!(!s.slot().exists());
        let told = std::iter::from_fn(|| s.next_event())
            .filter(|e| e["trust"]["state"] == "revoked")
            .count();
        assert_eq!(told, 1);
        s.stop();
        s.link.close_outbox();
        drop(s);
        let s = site(&d);
        std::thread::sleep(Duration::from_millis(600));
        assert!(s.enrollment().is_none());
        assert_eq!(s.state()["trust"]["state"], "none");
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

    /// The site is asked for at the other addresses announced with its CA, of any network;
    /// never at another site's, nor again where it didn't answer.
    #[test]
    fn a_site_moved_is_the_one_with_its_ca() {
        let sites = |list: &[(&'static str, &str)]| {
            let own: Vec<_> = list.iter().map(|(ca, at)| (*ca, at.to_string())).collect();
            moved_to(own.into_iter(), "aa", "10.0.0.5:5959")
        };
        assert!(sites(&[]).is_empty());
        assert!(sites(&[("bb", "10.0.0.9:5959")]).is_empty());
        assert!(sites(&[("aa", "10.0.0.5:5959")]).is_empty());
        assert_eq!(
            sites(&[("bb", "10.0.0.9:5959"), ("aa", "10.0.0.8:5959")]),
            ["10.0.0.8:5959"]
        );
        let both = [("aa", "192.168.50.8:5959"), ("aa", "10.0.0.5:5959")];
        assert_eq!(sites(&both), ["192.168.50.8:5959"]);
    }

    /// A site is announced with its CA's fingerprint whole, and held by that one's first 16
    /// digits: the site held is the one announced so, and no other.
    #[test]
    fn a_site_held_is_found_by_its_announcement() {
        let d = std::env::temp_dir().join(format!("idn-site-announced-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let key = idn_open_protocol::trust::pki::KeyFile::load_or_create(&d.join("k")).unwrap();
        let whole = key.fingerprint();
        let _ = std::fs::remove_dir_all(&d);
        let id = &whole[..16];
        assert!(whole.len() > 16);
        assert!(announced_as(&whole, id));
        assert!(announced_as(id, id));
        assert!(!announced_as(&whole[1..], id));
        assert!(!announced_as(&whole, ""));
        assert!(!announced_as("", id));
        assert_eq!(
            moved_to(
                [(whole.as_str(), "10.0.0.8:5959".to_owned())].into_iter(),
                id,
                "10.0.0.5:5959"
            ),
            ["10.0.0.8:5959"]
        );
    }

    /// A site held is first asked for where it was last, and looked for on the network when
    /// it doesn't show itself there; the error names both.
    #[test]
    fn a_site_held_is_asked_for_where_it_was_last() {
        let last: SocketAddr = "10.0.0.5:5959".parse().unwrap();
        let found = || Ok("10.0.0.8:5959".to_owned());
        let none = || Err(io::Error::new(io::ErrorKind::NotFound, "none found"));
        let refused = |_| Err(io::Error::other("another site"));
        let at = last_or_found(Some(last), |_| Ok(()), || panic!("looked for"));
        assert_eq!(at.unwrap(), "10.0.0.5:5959");
        let at = last_or_found(Some(last), refused, found);
        assert_eq!(at.unwrap(), "10.0.0.8:5959");
        let e = last_or_found(Some(last), refused, none).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
        let e = e.to_string();
        for part in ["none found", "10.0.0.5:5959", "another site"] {
            assert!(e.contains(part), "{e}");
        }
        // (None kept: a display joined before one was.)
        let e = last_or_found(None, |_| panic!("asked"), none).unwrap_err();
        assert_eq!(e.to_string(), "none found");
    }

    /// The address kept is read back, and another site that answers there is not taken for
    /// the one held.
    #[test]
    fn another_site_where_the_site_was_last_is_refused() {
        let d = idn_common::testing::TempDir::new("android-last-server");
        let s = site(&d);
        assert_eq!(s.last_server(), None);
        hold_a_site(&s);
        assert_eq!(s.last_server(), None);
        let (server, _heard) = scripted_site("approval", None);
        std::fs::write(s.slot().join(LAST_SERVER), &server).unwrap();
        let at = s.last_server().unwrap();
        assert_eq!(at.to_string(), server);
        let e = s.proven_at(at).unwrap_err().to_string();
        assert!(e.contains("different site"), "{e}");
        std::fs::write(s.slot().join(LAST_SERVER), "10.0.").unwrap();
        assert_eq!(s.last_server(), None);
        s.stop();
    }

    /// A look that fails is logged once for each reason, and the site found after it.
    #[test]
    fn a_look_that_fails_is_logged_once() {
        let fails = |why: &str| Err(io::Error::new(io::ErrorKind::NotFound, why.to_owned()));
        let mut said = None;
        assert!(
            adopt_line(&mut said, fails("none"))
                .unwrap()
                .contains("none")
        );
        assert_eq!(adopt_line(&mut said, fails("none")), None);
        let left = io::Error::new(io::ErrorKind::Interrupted, "left");
        assert_eq!(adopt_line(&mut said, Err(left)), None);
        assert_eq!(adopt_line(&mut said, fails("none")), None);
        assert!(
            adopt_line(&mut said, fails("full"))
                .unwrap()
                .contains("full")
        );
        let found = adopt_line(&mut said, Ok("10.0.0.5:5959".into())).unwrap();
        assert!(found.contains("10.0.0.5:5959"), "{found}");
        assert!(
            adopt_line(&mut said, fails("full")).is_some(),
            "failing anew"
        );
    }

    /// A site out of reach is looked for from a minute on and for as long as it is, also with
    /// the link down; not while it is connected, or a join waits.
    #[test]
    fn a_site_out_of_reach_is_looked_for_without_end() {
        let start = Instant::now();
        let at = |s: u64| start + Duration::from_secs(s);
        let down = TrustState::Enrolled { connected: false };
        assert!(!lost(&down, Some(start), at(59)));
        for s in (60..6 * 3600).step_by(30) {
            assert!(lost(&down, Some(start), at(s)), "{s}");
        }
        assert!(!lost(&down, None, at(600)));
        let up = TrustState::Enrolled { connected: true };
        assert!(!lost(&up, Some(start), at(600)));
        let waiting = TrustState::Pending {
            code: "1234".into(),
        };
        assert!(!lost(&waiting, Some(start), at(600)));
    }

    /// A file goes into the cache whole, also over what a run cut short left there: a link
    /// to the file received, which stays as it is.
    #[test]
    fn a_leftover_part_doesnt_empty_the_file_received() {
        let d = idn_common::testing::TempDir::new("android-part");
        let (from, tmp, to) = (d.join("in"), d.join(".1.part"), d.join("logo.png"));
        std::fs::write(&from, b"picture").unwrap();
        std::fs::hard_link(&from, &tmp).unwrap();
        put_in(&from, &tmp, &to).unwrap();
        assert_eq!(std::fs::read(&from).unwrap(), b"picture");
        assert_eq!(std::fs::read(&to).unwrap(), b"picture");
        assert!(!tmp.exists());
    }

    /// A file received is missing from the cache while nothing, or an older file, is there;
    /// a newer one is the app's own.
    #[test]
    fn a_file_not_in_the_cache_is_missing() {
        let d = idn_common::testing::TempDir::new("android-missing");
        let (from, to) = (d.join("in"), d.join("logo.png"));
        std::fs::write(&from, b"picture").unwrap();
        let now = idn_link::wire::now_ms();
        assert!(missing(&from, now, &to));
        std::fs::write(&to, b"another").unwrap();
        assert!(!missing(&from, now - 60_000, &to), "put there since");
        assert!(missing(&from, now + 60_000, &to), "the one before it");
        assert_eq!(cache_name("logo.png").as_deref(), Some("logo.png"));
        assert_eq!(cache_name("../logo.png"), None);
    }

    /// A key cut short in the slot is the device's again.
    #[test]
    fn a_short_key_in_the_slot_is_written_again() {
        let d = idn_common::testing::TempDir::new("android-key");
        let s = site(&d);
        let key = std::fs::read(d.join("device.key")).unwrap();
        s.slot_key().unwrap();
        let in_slot = s.slot().join("device.key");
        assert_eq!(std::fs::read(&in_slot).unwrap(), key);
        std::fs::write(&in_slot, &key[..key.len() / 2]).unwrap();
        s.slot_key().unwrap();
        assert_eq!(std::fs::read(&in_slot).unwrap(), key);
        s.stop();
    }

    /// A site whose join mode is `mode` and that answers each join with `answer`, if any: its
    /// address, and what it hears after each hello.
    fn scripted_site(
        mode: &str,
        answer: Option<&'static str>,
    ) -> (String, std::sync::mpsc::Receiver<Element>) {
        use idn_open_protocol::trust::{pki, proto};
        let ca = pki::Ca::from_key(pki::KeyFile::generate().unwrap()).unwrap();
        let hello = Element::new("idn_trust_ok")
            .with_attr("version", "2")
            .with_attr("ca", &proto::b64(&ca.cert_der()))
            .with_attr("join", mode)
            .to_xml();
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let server = l.local_addr().unwrap().to_string();
        let (tx, heard) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for s in l.incoming() {
                let mut s = s.unwrap();
                s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                while let Ok(Some(m)) = proto::recv(&mut s) {
                    if m.name == "idn_trust" {
                        let _ = proto::send(&mut s, &hello);
                        continue;
                    }
                    if let (true, Some(a)) = (m.name == "idn_join", answer) {
                        let _ = proto::send(&mut s, a);
                    }
                    let _ = tx.send(m);
                }
            }
        });
        (server, heard)
    }

    fn site_at(dir: &Path, server: String) -> Arc<Site> {
        Site::start(
            dir,
            "Lobby left",
            None,
            Some(server),
            OUTBOX_MIN_MB,
            Box::new(|| None),
        )
        .unwrap()
    }

    /// A join code for a site that takes none: the app is told so, and the site hears of no
    /// join, not even before the code.
    #[test]
    fn a_code_for_a_site_that_takes_none_asks_for_nothing() {
        use idn_open_protocol::trust::CODE_NOT_TAKEN;
        let (server, heard) = scripted_site("approval", None);
        let d = idn_common::testing::TempDir::new("android-no-codes");
        let s = site_at(&d, server);
        s.join_code("482 913").unwrap();
        idn_common::testing::wait_for("the answer", Duration::from_secs(10), || {
            s.state()["trust"] == json!({"state": "error", "error": CODE_NOT_TAKEN})
        });
        assert!(heard.recv_timeout(Duration::from_secs(1)).is_err());
        s.stop();
    }

    /// A site that turns the code away is not asked for approval after it (it could give that
    /// itself), until the person asks for it.
    #[test]
    fn a_code_turned_away_is_not_followed_by_a_join_without_one() {
        let (server, heard) = scripted_site(
            "code_or_approval",
            Some(r#"<idn_join_status state="closed"/>"#),
        );
        let d = idn_common::testing::TempDir::new("android-code-closed");
        let s = site_at(&d, server);
        s.join_code("482 913").unwrap();
        let first = heard.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(first.name, "idn_join");
        assert!(first.attr("pake").is_some());
        // (A device that asks again by itself does so 3 s after this answer.)
        let again = heard.recv_timeout(Duration::from_secs(4));
        assert!(again.is_err(), "{again:?}");
        let trust = s.state()["trust"].clone();
        assert_eq!(trust["state"], "error", "{trust}");
        assert!(
            trust["error"].as_str().unwrap().contains("without one"),
            "{trust}"
        );
        s.join_approval().unwrap();
        let asked = heard.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(asked.name, "idn_join");
        assert!(asked.attr("pake").is_none());
        s.stop();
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
