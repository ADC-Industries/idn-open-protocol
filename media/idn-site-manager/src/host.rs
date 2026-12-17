//! The Site Manager hosted in a program (roadmap: IDN as a server and libraries, the
//! UI in the client): the site authority, the discovery server, the Site Manager's API on the
//! network, the site on mDNS, the authority's events and the link component
//! ([`Config::link`]: machines from outside, the `/api/…` API on HTTP, one broker with the
//! API's), started with [`start`] and stopped with its [`Handle`]. The `idn discovery-server` command and the `idn-site-manager` program
//! (as the Node runs it) are its command line around this.

pub use crate::host_api::{
    ApiKeyInfo, Caller, DeviceHealth, DeviceMachine, DeviceProblem, DeviceService, SiteEvent,
    SiteEventEntry, SiteEvents,
};
pub use idn_authority::KeyRequest;
use idn_authority::{Authority, AuthorityConfig, AuthorityEvent};
use idn_common::sync::LockOk as _;
use idn_open_protocol::discovery::DiscoveryServer;
use idn_open_protocol::discovery::site::SiteAnnouncer;
pub use idn_open_protocol::trust::KeyGrant;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

mod events;
/// A membership's files of site `site` set aside in `dir/old-site-SITE/` (its identity,
/// `device.key`, stays): the next start joins anew.
fn set_aside_site(dir: &std::path::Path, site: &str) -> io::Result<()> {
    let old = dir.join(format!("old-site-{site}"));
    std::fs::create_dir_all(&old)?;
    for f in ["ca.crt", "device.crt", "crl.der", "lan.crt", "options.xml"] {
        match std::fs::rename(dir.join(f), old.join(f)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;

use events::*;

/// How a program starts the Site Manager ([`start`]).
#[derive(Debug, Clone)]
pub struct Config {
    /// Its folder: the site's keys, users, templates, audit, saved routes (§N.11).
    pub dir: PathBuf,
    /// The keys' passphrase, when they are kept encrypted.
    pub passphrase: Option<String>,
    /// The discovery server's port (`idn_open_protocol::discovery::ds::DEFAULT_PORT`).
    pub discovery_port: u16,
    /// The Site Manager's API on the network (HTTPS, its own certificate), on this port;
    /// `None`: none (a host that serves its own). `Some(0)`: a free port the system picks
    /// ([`Handle::api`] says which). No other port is ever tried: when this one can't be
    /// bound (another program has it), [`start`] still succeeds (the site runs, as a
    /// service must not stop and start again over it), but without the API:
    /// [`Handle::api`] is `None` and [`Handle::api_error`] says why (the line is also said).
    pub api_port: Option<u16>,
    /// The site announced on mDNS (machines find it without its address).
    pub announce: bool,
    /// A new site (no machine yet) opens its window for machines this long at the start
    /// (the Node's own machine is the first to ask).
    pub open_new_site: Option<Duration>,
    /// The site password, set at the start (one refused, too short, is said and the site
    /// keeps its own).
    pub password: Option<String>,
    /// A backup restored just before (its folder replaced): this machine's certificate is
    /// made from the restored keys for its Node.
    pub restored: bool,
    /// This machine: its device key's SPKI (hex) and its name
    /// (`idn_node::host::device_spki_hex`), for its certificate after a restore, and (given
    /// here) at a start where the site never had it, so its Node is in the site with no
    /// code or approval (the Node told this Site Manager's folder: `idn_node::host::Config::
    /// own_site_manager`). Its own members never stop a restore. `None`: from
    /// `IDN_SITE_HOST_SPKI` / `IDN_SITE_HOST_NAME` (as the Node sets them for the Site
    /// Manager it runs), after a restore only.
    pub host: Option<(String, String)>,
    /// IDN Voice (§SM.12): one per Site Manager, its HTTPS on `IDN_VOICE_HTTPS` (29203;
    /// `off`: none) and at `/voice` on the link component's HTTP port when that runs.
    pub voice: bool,
    /// The link component (§SM.2.5, idn-link.md): machines from outside over the link,
    /// and the `/api/…` API on HTTP, sharing this Site Manager's site authority, folder
    /// and MQTT broker; `None`: none.
    pub link: Option<LinkComponent>,
}

/// How the link component runs inside the Site Manager ([`Config::link`]).
#[derive(Debug, Clone)]
pub struct LinkComponent {
    /// Its HTTP address (`/healthz`, `/idn/link`, `/api/…`, `/mqtt`, `/voice`, `/screen`):
    /// `IDN_HTTP`, 0.0.0.0:8080 by default; what a tunnel points at.
    pub http: std::net::SocketAddr,
    /// The application's API key for `/api/…` (`Authorization: Bearer …`).
    pub api_key: String,
    /// The rest: QUIC, the addresses tokens give machines, STUN, port mapping, the
    /// broker's TCP port when the Site Manager has no API to keep it, commands over MQTT.
    /// Its `data_dir`, `authority`, `store` and `users` are the Site Manager's
    /// ([`Config::dir`], its site authority, its one store and its users), whatever they
    /// say here.
    pub server: crate::link::server::Config,
}

/// The link component running: its own runtime, its Site Manager side and its HTTP
/// server's stop.
struct LinkRunning {
    /// (Dropped first: its tasks go, then the last handle below.)
    rt: idn_common::runtime::OwnedRuntime,
    sm: crate::link::server::SiteManager,
    http: Option<std::net::SocketAddr>,
    http_stop: Option<tokio::sync::watch::Sender<bool>>,
}

/// The most the link's own stop takes: its links closed and its store settled.
const LINK_SHUTDOWN_MOST: Duration = Duration::from_secs(4);

impl LinkRunning {
    /// Its links closed and its store settled ([`LINK_SHUTDOWN_MOST`] at most), then its
    /// HTTP server, then its runtime. Inside an async context (an embedder's runtime,
    /// where nothing may block on another runtime) the stop runs on a thread of its own
    /// that keeps the runtime until the stop is done, and is waited for either way, so a
    /// start right after finds the port and the store free: on a multi-thread runtime
    /// joined (the task moved off its worker meanwhile); on a current-thread one, where
    /// that can't be done, waited for on this thread, the stop's own most and the
    /// runtime's [`idn_common::runtime::SHUTDOWN_WAIT`] at most, and said when it took
    /// longer.
    fn stop(mut self) {
        let sm = self.sm.clone();
        let http_stop = self.http_stop.take();
        let stopping = async move {
            let _ = tokio::time::timeout(LINK_SHUTDOWN_MOST, sm.shutdown()).await;
            if let Some(tx) = http_stop {
                let _ = tx.send(true);
            }
        };
        let Ok(outer) = tokio::runtime::Handle::try_current() else {
            self.rt.block_on(stopping);
            return;
        };
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let t = std::thread::Builder::new()
            .name("idn-sm-link-stop".into())
            .spawn(move || {
                self.rt.block_on(stopping);
                // Outside any runtime here: dropped with its tasks given their 1 s.
                drop(self);
                let _ = done_tx.send(());
            });
        match t {
            Ok(t) if outer.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
                tokio::task::block_in_place(|| {
                    let _ = t.join();
                });
            }
            Ok(_) => {
                // (A thread that ended without sending, by a panic, ends the wait too.)
                let most = LINK_SHUTDOWN_MOST
                    + idn_common::runtime::SHUTDOWN_WAIT
                    + Duration::from_secs(1);
                if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = done_rx.recv_timeout(most)
                {
                    idn_open_protocol::log::log(&format!(
                        "site manager: the link's stop took longer than {} s; going on",
                        most.as_secs()
                    ));
                }
            }
            Err(e) => idn_open_protocol::log::log(&format!(
                "site manager: the link's stop thread didn't start: {e}"
            )),
        }
    }
}

/// The Site Manager running in this process; stopped with [`Handle::stop`] or when dropped.
pub struct Handle {
    authority: Authority,
    server: Option<DiscoveryServer>,
    api: Option<Arc<crate::SiteManagerPanel>>,
    /// Why the API asked for didn't start.
    api_error: Option<String>,
    _announcer: Option<SiteAnnouncer>,
    stop: Arc<AtomicBool>,
    events: Option<std::thread::JoinHandle<()>>,
    dir: PathBuf,
    /// The site's one event log (`crate::journal`): the API's push channel's, the link's
    /// stream's, the broker's `idn/site/events`.
    journal: crate::journal::Journal,
    /// Each machine's last report, for its health after it goes offline.
    last_seen: Arc<crate::host_api::LastSeen>,
    /// When each API key checked here was last noted as used (at most once a minute).
    keys_noted: crate::tokens::KeyUse,
    /// The site's users (the role a token's subject has).
    users: Arc<crate::users::Users>,
    /// The site's one settings store (§SM.5.4): options, module files, templates.
    settings: crate::site_settings::SiteSettings,
    /// The link component, when it runs ([`Config::link`]).
    link: Option<LinkRunning>,
    /// Why the link component asked for doesn't run, or its HTTP port isn't served.
    link_error: Option<String>,
    /// IDN Voice, when it runs ([`Config::voice`]).
    voice: Option<crate::voice::Running>,
}

impl Handle {
    /// The site authority (machines, approvals, options, keys).
    pub fn authority(&self) -> &Authority {
        &self.authority
    }

    /// The site's one settings store (idn-site-manager.md §SM.5.4): the options the
    /// authority keeps there, the module files and the templates, by scope.
    pub fn settings(&self) -> &crate::site_settings::SiteSettings {
        &self.settings
    }

    /// The discovery server's port.
    pub fn discovery_port(&self) -> u16 {
        self.server.as_ref().map_or(0, DiscoveryServer::port)
    }

    /// The API's port (the one actually bound) and its certificate's SHA-256, when it
    /// serves one; `None` without [`Config::api_port`] or when it couldn't start
    /// ([`Handle::api_error`]).
    pub fn api(&self) -> Option<(u16, String)> {
        self.api.as_ref().map(|p| (p.port, p.fingerprint.clone()))
    }

    /// Why the API asked for ([`Config::api_port`]) isn't served, e.g. its port taken by
    /// another program; `None` when it runs or wasn't asked for.
    pub fn api_error(&self) -> Option<&str> {
        self.api_error.as_deref()
    }

    /// The link component's Site Manager side ([`Config::link`]), when it runs: its
    /// machines, tokens, inbox, broker.
    pub fn link(&self) -> Option<&crate::link::server::SiteManager> {
        self.link.as_ref().map(|l| &l.sm)
    }

    /// The link component's HTTP address (the one bound), when it serves one.
    pub fn link_http(&self) -> Option<std::net::SocketAddr> {
        self.link.as_ref().and_then(|l| l.http)
    }

    /// Why the link component asked for ([`Config::link`]) doesn't run, or doesn't serve
    /// its HTTP port (taken by another program); `None` when it runs or wasn't asked for.
    pub fn link_error(&self) -> Option<&str> {
        self.link_error.as_deref()
    }

    /// Everything that makes the site reachable from off site (idn-site-manager.md
    /// §SM.17.2), for the host's own settings page; `None` without the link component.
    pub fn remote_access(&self) -> Option<crate::link::server::RemoteAccess> {
        self.link().map(|l| l.remote_access())
    }

    /// Changes the remote access setting as a whole ([`remote_access`](Self::remote_access);
    /// checked first, each part at once). `NotConnected` without the link component.
    pub fn set_remote_access(&self, ra: crate::link::server::RemoteAccess) -> io::Result<()> {
        let l = self.link().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotConnected,
                "the link component doesn't run",
            )
        })?;
        l.set_remote_access(ra)
    }

    /// How the site is reached from off site now (§SM.17.2); `None` without the link
    /// component.
    pub fn reach(&self) -> Option<crate::link::server::Reach> {
        self.link().map(|l| l.reach())
    }

    /// IDN Voice's HTTPS port (its API, for handsets), when it runs and serves one.
    pub fn voice_port(&self) -> Option<u16> {
        self.voice.as_ref().and_then(|v| v.port)
    }

    /// Sets the site password ([`crate::users::set_site_password`]: the built-in
    /// administrator's engine tokens withdrawn, idn-site-manager.md §SM.3.5); every
    /// session of the API ends.
    pub fn set_password(&self, password: &str) -> io::Result<()> {
        crate::users::set_site_password(
            &self.authority,
            &self.dir,
            self.settings.store(),
            password,
        )?;
        if let Some(p) = &self.api {
            p.logout_all();
        }
        Ok(())
    }

    /// A change run as `user` (a user of the site's, or "admin" for the site password's):
    /// their role checked and the change audited as theirs, as over HTTP. Needs the API
    /// ([`Config::api_port`]). The audit has no address or client: see
    /// [`run_from`](Self::run_from).
    pub fn run(
        &self,
        user: &str,
        c: &crate::typed::SiteCommand,
    ) -> Result<serde_json::Value, String> {
        self.run_from(user, &Caller::default(), c)
    }

    /// [`run`](Self::run) for `caller`: the audit entry has their address and client
    /// (`peer`, `client`), as a change made over HTTP has.
    pub fn run_from(
        &self,
        user: &str,
        caller: &Caller,
        c: &crate::typed::SiteCommand,
    ) -> Result<serde_json::Value, String> {
        self.api
            .as_ref()
            .ok_or("the Site Manager's API isn't running")?
            .run(user, caller, c)
    }

    /// The status's `cloud` part (§SM.8.2), as `GET /api/v1/status` answers it: the
    /// settings (`on`, `remote` with its sign-in masked, `folder`, the hours, `limit`,
    /// `keep_days`, `overdue_days`, what is copied), `machine` (this machine's folder in
    /// the remote), `here` (this machine's own copy, null until it first ran: its `jobs`,
    /// the site's backups, the library served here and Voice's recordings), `machines`
    /// (each other machine by fingerprint: `online`, `folder`, its last `answer` with its
    /// jobs, and when, `at`), `now_at`, `copies`, `verify` (the read-back check),
    /// `signing_in` and `rclone`. `None` without the API ([`Config::api_port`]); change it
    /// with [`run`](Self::run) (`SiteCommand::CloudBackup` and the others).
    pub fn cloud_status(&self) -> Option<serde_json::Value> {
        self.api.as_ref().map(|p| p.state.cloud_state())
    }

    /// The site's typed events after place `since` (0: all still kept), oldest first, and
    /// the place to ask from next: join requests and their end, devices joined, denied,
    /// refused, removed, online and offline, join codes used, expired, burned and tried
    /// wrong, and the other typed events (a machine needing attention, a version mismatch,
    /// the machines' own: [`SiteEvent::Other`]). The same list as the push channel's.
    /// `missed`: some after `since` are no longer kept (read the whole state again).
    pub fn events(&self, since: u64) -> SiteEvents {
        SiteEvents::of(self.journal.since(since))
    }

    /// [`events`](Self::events), waiting up to `timeout` for one when there is none after
    /// `since` yet (a host's thread, instead of polling).
    pub fn events_wait(&self, since: u64, timeout: Duration) -> SiteEvents {
        SiteEvents::of(self.journal.wait(since, timeout))
    }

    /// Each machine of the site (not removed), typed, however it is connected (the trust
    /// connection, the link, or both: once): online now and how, when its Node last
    /// reported and its build (kept after it goes offline), its services restarting, an
    /// update running, its health values, and what needs attention on it.
    pub fn device_health(&self) -> Vec<DeviceHealth> {
        let job = self
            .api
            .as_ref()
            .map(|p| p.state.updates.job())
            .unwrap_or_default();
        let linked = self
            .link
            .as_ref()
            .map(|l| l.sm.link_sides())
            .unwrap_or_default();
        self.last_seen.health(&self.authority, &linked, &job)
    }

    /// A token for an engine (idn-site-manager.md §SM.3.5) for `user`, a user of the host's own
    /// (no role is checked here; the host asks for the scope its user may
    /// have): for `aud`, with `scope` (`read`, `control`, `bus:<bus>`, `iem:<mix>`),
    /// living `ttl` (at most 12 hours; none: 12 hours). Answered `{token, scope, aud,
    /// iat, exp, jti}`; written in the Site Manager's audit when its API runs.
    pub fn issue_token(
        &self,
        user: &str,
        aud: &crate::typed::TokenAud,
        scope: &str,
        ttl: Option<Duration>,
    ) -> Result<serde_json::Value, String> {
        self.issue_token_from(user, &Caller::default(), aud, scope, ttl)
    }

    /// [`issue_token`](Self::issue_token) for `caller`: the audit entry has their address
    /// and client.
    pub fn issue_token_from(
        &self,
        user: &str,
        caller: &Caller,
        aud: &crate::typed::TokenAud,
        scope: &str,
        ttl: Option<Duration>,
    ) -> Result<serde_json::Value, String> {
        // (Not a name of the API keys' nor of Voice's own principals: §SM.3.5.)
        if let Some(why) = crate::tokens::host_name_error(user) {
            return Err(why);
        }
        let mut ask = serde_json::json!({"aud": aud, "scope": scope});
        if let Some(t) = ttl {
            ask["ttl_s"] = t.as_secs().into();
        }
        match &self.api {
            Some(p) => p.issue_token_for(user, caller, &ask),
            None => {
                let a = crate::tokens::Ask::parse(&ask)?;
                crate::tokens::issue_on(&self.authority, self.settings.store(), user, &a)
            }
        }
    }

    /// Checks a token the Site Manager signed for this program's own API (audience
    /// `app:<app>`, e.g. `app:example`, for any machine: `TokenAud { engine: "app:example",
    /// machine: None }`): the site's signature, the audience, its life and the time, and
    /// the user's tokens not withdrawn since. Its claims (`sub`, `name`, `scope`, `exp`…,
    /// reached through it) and its holder's role by the site's one rule
    /// ([`crate::tokens::verify_site_token`]: a site user their role now, at most the
    /// token's; a name this program issued it for an operator for `control`, never an
    /// administrator; a named key its scope's), or why not.
    pub fn verify_token(&self, token: &str, app: &str) -> Result<crate::tokens::SiteToken, String> {
        use idn_open_protocol::trust::token;
        let engine = format!("{}{app}", token::APP_PREFIX);
        if !token::engine_ok(&engine) {
            return Err(format!("{engine:?}: not an app audience (a-z, 0-9, - _ .)"));
        }
        crate::tokens::verify_site_token(&self.authority, &self.users, token, &engine)
            .inspect(|t| self.key_used(t))
            .map_err(|e| e.to_string())
    }

    /// A named API key checked here: its `last_used` (and this machine as its
    /// `last_machine`) in the Site Manager's list, as the other machines' Nodes report a
    /// key's use (`Enrollment::report_key_use`); at most once a minute a key.
    fn key_used(&self, c: &idn_open_protocol::trust::token::Claims) {
        let (Some(p), Some(id)) = (&self.api, c.sub.strip_prefix("key:").filter(|_| c.key)) else {
            return;
        };
        if self.keys_noted.due(id) {
            p.state
                .key_used(id, &idn_open_protocol::discovery::hostname());
        }
    }

    /// A program or service on this machine joining this site as a member (a media
    /// library beside the Site Manager, for the file channel: services on the same box
    /// just join): its own identity and certificate in `dir` (kept; renewed like any
    /// member's), its join approved here at once, without a click. Only for the host's own
    /// services, which call it; other join requests from this machine still wait for
    /// approval. Already a member: its membership as it is. A membership of another site
    /// (this site restored from another's backup, or made anew): its site's files are set
    /// aside in `dir/old-site-ID/` and it joins this site anew, with the same identity.
    /// Waits up to 15 s.
    pub fn join_own_site(
        &self,
        dir: &std::path::Path,
        name: &str,
        role: idn_open_protocol::trust::DeviceRole,
    ) -> io::Result<Arc<idn_open_protocol::trust::Enrollment>> {
        use idn_open_protocol::trust::{Enrollment, EnrollmentConfig, TrustState};
        let a = &self.authority;
        let start = || {
            Enrollment::start(EnrollmentConfig {
                discovery_server: format!("127.0.0.1:{}", self.discovery_port()),
                state_dir: dir.to_owned(),
                name: name.to_owned(),
                role,
                passphrase: None,
            })
        };
        let mut e = start()?;
        if let Some(other) = e.ca_id().filter(|id| *id != a.site_id()) {
            drop(e);
            set_aside_site(dir, &other)?;
            e = start()?;
        }
        let fp = e.fingerprint();
        let end = std::time::Instant::now() + Duration::from_secs(15);
        // (Its request needs the window for machines open: opened for this, closed again.)
        let was_open = a.pairing_open();
        // When the window it opened ends: only that one is closed again, not one an
        // administrator opened meanwhile.
        let mut opened = None;
        let mut approved = false;
        let r = loop {
            if matches!(e.state(), TrustState::Enrolled { .. }) && e.creds().is_some() {
                break Ok(());
            }
            if std::time::Instant::now() >= end {
                break Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "this machine's own service didn't join its site in 15 s",
                ));
            }
            if !approved {
                if let Some(req) = a.pending().into_iter().find(|r| r.fingerprint == fp) {
                    // (A failure ends the wait, the window it opened closed below.)
                    if let Err(x) = a.approve(req.id, None) {
                        break Err(x);
                    }
                    approved = true;
                } else if !was_open && opened.is_none() {
                    opened = Some(a.open_pairing_until(Duration::from_secs(30)));
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        if let Some(until) = opened {
            a.close_pairing_opened(until);
        }
        r?;
        // This machine's own: it doesn't stop a restore (its service joins the restored
        // site anew, above).
        crate::backups::note_own_service(&self.dir, &fp)?;
        Ok(e)
    }

    /// The pairings other machines relay for their clients (a client app at a box
    /// without the Site Manager, idn-node.md §N.42.3), waiting for this host's answer,
    /// with the PIN each client typed. Told as [`SiteEvent::KeyRequested`].
    pub fn key_requests(&self) -> Vec<KeyRequest> {
        self.authority.key_requests()
    }

    /// Approves relayed pairing `id` as `user` for `caller`: a named API key for the
    /// client (`aud`, `scope`, `days` as [`SiteCommand::ApiKey`](crate::typed::SiteCommand::ApiKey)),
    /// made here and sent back through its machine (which keeps nothing of it). Answered
    /// `{id, key, scope, aud}` as the key's command. Audited with the caller and the
    /// machine it came through. Needs the API (the keys are its).
    pub fn approve_key_request(
        &self,
        id: u64,
        user: &str,
        caller: &Caller,
        aud: &crate::typed::TokenAud,
        scope: &str,
        days: Option<u32>,
    ) -> Result<serde_json::Value, String> {
        let p = self
            .api
            .as_ref()
            .ok_or("the Site Manager's API isn't running")?;
        let r = self
            .key_requests()
            .into_iter()
            .find(|r| r.id == id)
            .ok_or(format!("no pairing {id} waiting"))?;
        let mut ask = serde_json::json!({"name": r.client, "aud": aud, "scope": scope});
        if let Some(d) = days {
            ask["days"] = d.into();
        }
        let by = format!("{user} (via {})", r.via);
        let made = p.state.api_key_new(&ask, &by);
        let key_id = made.as_ref().ok().map(|m| m["id"].clone());
        let audit = |error: Option<&str>| {
            p.state.users.audit_store().write(
                user,
                &caller.address,
                &caller.client,
                "key_request/approve",
                &serde_json::json!({"id": id, "client": r.client, "via": r.via,
                    "key": key_id}),
                error,
            );
        };
        let made = match made {
            Ok(m) => m,
            Err(e) => {
                audit(Some(&e));
                return Err(e);
            }
        };
        let grant = KeyGrant {
            approved: true,
            id: made["id"].as_str().unwrap_or("").to_owned(),
            key: made["key"].as_str().unwrap_or("").to_owned(),
            scope: made["scope"].as_str().unwrap_or("").to_owned(),
            engine: made["aud"]["engine"].as_str().unwrap_or("").to_owned(),
            error: String::new(),
        };
        if let Err(e) = self.authority.answer_key_request(id, &grant) {
            // It didn't reach the client: the key goes again.
            let _ = p.state.api_key_revoke(&serde_json::json!({"id": grant.id}));
            let e = e.to_string();
            audit(Some(&e));
            return Err(e);
        }
        audit(None);
        Ok(made)
    }

    /// Refuses relayed pairing `id` (`why`, said to the client) as `user` for `caller`;
    /// audited.
    pub fn deny_key_request(
        &self,
        id: u64,
        user: &str,
        caller: &Caller,
        why: &str,
    ) -> Result<(), String> {
        let r = self
            .authority
            .answer_key_request(id, &KeyGrant::refused(why))
            .map_err(|e| e.to_string());
        if let Some(p) = &self.api {
            p.state.users.audit_store().write(
                user,
                &caller.address,
                &caller.client,
                "key_request/deny",
                &serde_json::json!({"id": id, "why": why}),
                r.as_ref().err().map(String::as_str),
            );
        }
        r
    }

    /// The site's named API keys (revoked ones too, until they would have ended), as the
    /// Site Manager lists them. Needs the API (empty without).
    pub fn api_keys(&self) -> Vec<ApiKeyInfo> {
        self.api.as_ref().map_or_else(Vec::new, |p| {
            p.state.api_keys().iter().map(ApiKeyInfo::of).collect()
        })
    }

    /// Withdraws `user`'s engine tokens issued until now (a host's user removed, or their
    /// role changed): their "not before", sent to every machine. With the LAN API or
    /// without. `Err`: not written, the tokens still good.
    pub fn withdraw_tokens(&self, user: &str) -> Result<(), String> {
        match &self.api {
            Some(p) => p.withdraw_tokens(user),
            None => crate::tokens::withdraw_on(&self.authority, &self.dir, user),
        }
    }

    /// Where phones find IDN Voice (idn-site-manager.md §SM.12): the answer of
    /// `GET /api/v1/voice` for this machine's name (no request, so no origin it came by),
    /// with or without the LAN API. `None` when Voice doesn't run here.
    pub fn voice_info(&self) -> Option<serde_json::Value> {
        let found = self.voice.as_ref()?.found()?;
        Some(crate::voice::info(Some(&found), None, None))
    }

    /// A line for the Site Manager's log (as the program's console lines).
    pub fn log(&self, line: &str) {
        if let Some(p) = &self.api {
            p.log(line);
        }
    }

    /// A backup of the running site (§SM.8), encrypted with `passphrase`: the folder's
    /// files ([`crate::BACKUP_SKIP`] left out) and a consistent copy of its open database.
    /// The way to back up a Site Manager that runs: its database's file, copied as it is
    /// while open, may be caught mid-write. Refused when the state is in Postgres (back up
    /// the database instead).
    pub fn backup(&self, passphrase: &str) -> io::Result<Vec<u8>> {
        let b = crate::backups::make(&self.dir, crate::BACKUP_SKIP, passphrase)?;
        self.log("host: a backup made");
        Ok(b)
    }

    /// Stages the site backup `backup` (as [`backup`](Self::backup) or the panel made it)
    /// to take this Site Manager's place at its next start (§SM.8): stop it and start it
    /// again to finish. As the panel's restore: refused once machines other than this
    /// one have joined the site, and not put in place when one joins before the start,
    /// nor after a week. The backup's API keys and login tokens are switched off when
    /// it is put in place unless kept (`keep_api_keys`, `keep_login_tokens`). What it
    /// holds is given back.
    ///
    /// (`idn_open_protocol::backup::stage` on the folder isn't the way: it holds the
    /// machine list against a file the Site Manager no longer keeps, and its restore is
    /// set aside at the start.)
    pub fn stage_restore(
        &self,
        backup: &[u8],
        passphrase: &str,
        keep_api_keys: bool,
        keep_login_tokens: bool,
    ) -> io::Result<idn_open_protocol::backup::Manifest> {
        crate::backups::only_on_redb(&self.dir, "restore")?;
        if crate::backups::machines_joined(&self.authority, &self.dir) {
            return Err(io::Error::other(crate::backups::MACHINES_JOINED));
        }
        let m = crate::backups::stage(
            &self.dir,
            backup,
            passphrase,
            keep_api_keys,
            keep_login_tokens,
        )?;
        self.log(&format!(
            "host: a backup of {} staged; restart the Site Manager to finish",
            m.created
        ));
        Ok(m)
    }

    /// Stops it: the API, the announcement, the discovery server and the events. Its
    /// database (redb) is closed when this returns, so [`start`] on the same folder works
    /// at once: a part still ending is waited for ([`STORE_CLOSE_MOST`] at most, and
    /// said in the log when it took over a second). A handle only dropped stops the same
    /// without that wait.
    pub fn stop(self) {
        let dir = self.dir.clone();
        let redb = crate::files::store_of(&dir).is_some_and(|s| s.redb().is_some());
        drop(self);
        if redb {
            wait_closed(&dir.join(crate::site_lists::STORE_FILE));
            // Voice's own beside it, where there is one (its tick may hold it a moment
            // longer).
            let voice = dir.join("voice").join("voice.redb");
            if voice.exists() {
                wait_closed(&voice);
            }
        }
    }

    fn end(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Whatever waits for a machine's answer stops waiting: such a wait, on a thread of
        // its own, kept the site's files open for its whole timeout.
        self.authority.close();
        // The link first: its machines' links closed and its store settled while the
        // broker it shares with the API is still there.
        if let Some(l) = self.link.take() {
            l.stop();
        }
        self.voice.take();
        self.api.take();
        self._announcer.take();
        self.server.take();
        if let Some(t) = self.events.take() {
            let _ = t.join();
        }
        // What changed in the folder since the last sync sent to the store, then its last
        // handle here (the link's gone with it): the database closes.
        crate::files::changed(&self.dir);
        crate::files::unregister(&self.dir);
    }
}

/// The most [`Handle::stop`] waits for the database to close.
pub const STORE_CLOSE_MOST: Duration = Duration::from_secs(15);

/// Waits until the stopped Site Manager's database `file` can be opened again (every
/// part that held it has ended), [`STORE_CLOSE_MOST`] at most. Said in the log when it
/// took over a second, with the process's threads then (their names say which part).
fn wait_closed(file: &std::path::Path) {
    let from = std::time::Instant::now();
    let mut said = false;
    loop {
        match idn_store::Store::open_redb(file) {
            Err(e) if e.to_string().contains("already open") => {}
            // Free (or not there, or wrong in another way: the start says that).
            _ => break,
        }
        let waited = from.elapsed();
        if waited >= Duration::from_secs(1) && !said {
            said = true;
            idn_open_protocol::log::log(&format!(
                "site manager: stopped, its database still held after 1 s; waiting (threads: {})",
                thread_names().join(", ")
            ));
        }
        if waited >= STORE_CLOSE_MOST {
            idn_open_protocol::log::log(&format!(
                "site manager: its database still held {} s after the stop; going on",
                STORE_CLOSE_MOST.as_secs()
            ));
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if said {
        idn_open_protocol::log::log(&format!(
            "site manager: its database closed {:.1} s after the stop",
            from.elapsed().as_secs_f64()
        ));
    }
}

/// This process's threads' names (Linux; none elsewhere), sorted, each once with its count.
fn thread_names() -> Vec<String> {
    let mut count = std::collections::BTreeMap::<String, usize>::new();
    if let Ok(tasks) = std::fs::read_dir("/proc/self/task") {
        for t in tasks.flatten() {
            if let Ok(n) = std::fs::read_to_string(t.path().join("comm")) {
                *count.entry(n.trim().to_owned()).or_default() += 1;
            }
        }
    }
    count
        .into_iter()
        .map(|(n, c)| if c > 1 { format!("{n} x{c}") } else { n })
        .collect()
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.end();
    }
}

/// Starts the Site Manager in this process. `say` gets its lines (what it did, the
/// authority's events: join requests, approvals, refusals), as the program prints them.
pub fn start(cfg: Config, say: impl Fn(String) + Send + Sync + 'static) -> io::Result<Handle> {
    let say: Arc<dyn Fn(String) + Send + Sync> = Arc::new(say);
    // A share of the record of login tokens out of range: refused here, where the host
    // sees it.
    crate::tokens::per_user_from_env()?;
    std::fs::create_dir_all(&cfg.dir)?;
    // A backup the API staged at the last run put in place before anything in the folder
    // is opened (the store included).
    let mut restored = cfg.restored;
    if crate::site_lists::apply_staged(&cfg.dir)? {
        say("restored the backup the panel staged".into());
        restored = true;
    }
    // Restored, and what follows a restore not yet done (the store renewed, the backup's
    // API keys switched off): the folder's mark says so until it is, over restarts and
    // whichever way the backup came (the panel's staged one, `--restore`, `--setup`; kept
    // in memory alone, a renewal that failed once was never tried again, and one restored
    // with `--setup` never renewed at all).
    if cfg.restored && idn_open_protocol::backup::renew_pending(&cfg.dir).is_none() {
        idn_open_protocol::backup::mark_renew(&cfg.dir, "")?;
    }
    let renew = idn_open_protocol::backup::renew_pending(&cfg.dir);
    restored |= renew.is_some();
    // The site's one store first (§SM.2, idn-store.md §ST.6): on Postgres it puts the
    // folder's files back (the site CA's keys and lists, the users, the settings) before
    // the site authority opens them, so a new container on the same database is the same
    // site, not a new CA. What the Site Manager writes there is sent at once
    // (`crate::files::changed`), what libraries write within 30 s.
    let backend =
        idn_store::Backend::from_env(&cfg.dir.join("site.redb"))?.program("idn-site-manager");
    let store = idn_store::Store::open(&backend)?;
    store.files_start(&cfg.dir)?;
    store.files_sync_every(cfg.dir.clone(), Duration::from_secs(30));
    crate::files::register(&cfg.dir, &store);
    // A site moving from the built-in database to Postgres: its `site.redb` copied in now,
    // before the settings and the site authority below write their first rows there. The
    // move only happens into a store with no rows, so done later (by the link component)
    // it found the new site's options there and never ran: the site started with no
    // machines and an empty revocation list.
    match crate::link::server::sidecar::move_redb_into(&store, &cfg.dir) {
        Ok(Some(rows)) => say(format!(
            "the site's store moved into Postgres ({rows} rows)"
        )),
        Ok(None) => {}
        Err(e) => {
            crate::files::unregister(&cfg.dir);
            return Err(e);
        }
    }
    // A backup's store put back (§SM.8; on Postgres the database the application put
    // back and marked restored, idn-store.md §ST.10.3): what a restore renews (a new
    // stream id, unused enrolment tokens voided), as after a snapshot's, with the link
    // component or without. The database's mark is cleared once that is done, so the
    // next start's `files_start` doesn't put the folder back from the database again.
    let db_restored = match store.restored() {
        Ok(r) => r,
        Err(e) => {
            crate::files::unregister(&cfg.dir);
            return Err(e);
        }
    };
    let mut renewed = true;
    if (restored && store.redb().is_some()) || db_restored {
        match crate::link::server::sidecar::renew_after_restore_store(&store) {
            Ok(_) => {
                if db_restored && let Err(e) = store.clear_restored() {
                    say(format!("the database's restore mark not cleared: {e}"));
                }
            }
            Err(e) => {
                renewed = false;
                say(format!(
                    "the restored store not renewed (tried again at the next start): {e}"
                ));
            }
        }
    }
    // The backup's API keys switched off, unless the person restoring kept them: listed
    // as revoked here, stopped when the panel starts (`tokens::mend_revoked_keys`).
    if let Some(note) = &renew {
        // Every person's tokens too, unless kept: marked here, withdrawn below once the
        // site authority is open (`tokens::switch_off_logins`).
        if !crate::tokens::note_has(note, crate::tokens::KEEP_LOGIN_TOKENS)
            && let Err(e) = crate::tokens::mark_logins_off(&cfg.dir)
        {
            renewed = false;
            say(format!(
                "restored: the backup's login tokens not marked to be switched off (tried \
                 again at the next start): {e}"
            ));
        }
        if !crate::tokens::note_has(note, crate::tokens::KEEP_API_KEYS) {
            match crate::tokens::switch_off_api_keys(&cfg.dir) {
                Ok(0) => {}
                Ok(n) => say(format!(
                    "restored: the backup's {n} API keys switched off (make new ones)"
                )),
                Err(e) => {
                    renewed = false;
                    say(format!(
                        "restored: the backup's API keys not switched off (tried again at \
                         the next start): {e}"
                    ));
                }
            }
        }
        if renewed && let Err(e) = idn_open_protocol::backup::renewed(&cfg.dir) {
            say(format!("the restore's mark not cleared: {e}"));
        }
    }
    // The site's one settings store (E6, idn-site-manager.md §SM.5.4), on the store: the
    // site authority keeps its options there from its first moment.
    let settings = match crate::site_settings::SiteSettings::open(&store) {
        Ok(s) => s,
        Err(e) => {
            crate::files::unregister(&cfg.dir);
            return Err(e);
        }
    };
    let a = match open_authority(
        &cfg.dir,
        cfg.passphrase.clone(),
        restored,
        cfg.host.as_ref(),
        &settings,
        &*say,
    ) {
        Ok(a) => a,
        Err(e) => {
            crate::files::unregister(&cfg.dir);
            return Err(e);
        }
    };
    // A site CA made at this start, sent at once.
    crate::files::changed(&cfg.dir);
    // The site password changed while the Site Manager was stopped (the `admin-password`
    // command, a file put in place; with the state in Postgres, its note put in the folder
    // first): the administrator's tokens withdrawn now, before anything is served, as
    // after any change (§SM.3.5).
    take_password_note(&store, &cfg.dir, &*say);
    follow_password(&a, &cfg.dir, &store, &*say);
    // A restore that didn't keep the backup's login tokens: every person's withdrawn now,
    // before anything is served (§SM.8).
    crate::tokens::switch_off_logins_at_start(&a, &cfg.dir, &*say);
    // Login tokens chosen at the command line while stopped (`revoke-token`, the
    // `admin-password` command's advanced choice): revoked now, before anything is
    // served (§SM.3.5).
    crate::tokens::revoke_pending_at_start(&a, &cfg.dir, &store, &*say);
    // The site's one list of users (§SM.3.1), shared by the API, the link and Voice.
    let users = Arc::new(crate::users::Users::new(&cfg.dir));
    let dir = cfg.dir.clone();
    let r = start_with(cfg, say, a, (store, backend, settings), users);
    if r.is_err() {
        crate::files::unregister(&dir);
    }
    r
}

/// [`start`] once the store, the settings on it and the site authority are open. The
/// order, step by step: the discovery server; the parts the API and the link share; the
/// start's own settings (a new site's window, the password); the link component, then
/// the API (it takes the link's broker); the broker's TCP port when the API didn't start;
/// the hooks between the link and the API; Voice; the link's HTTP port (Voice's routes
/// there); the site on mDNS; and last the events thread.
fn start_with(
    cfg: Config,
    say: Arc<dyn Fn(String) + Send + Sync>,
    a: Authority,
    (store, backend, settings): (
        idn_store::Store,
        idn_store::Backend,
        crate::site_settings::SiteSettings,
    ),
    users: Arc<crate::users::Users>,
) -> io::Result<Handle> {
    let server = a.discovery_server(cfg.discovery_port)?;
    let parts = wire_parts(&cfg.dir, &a, &store, &settings, &users)?;
    say(format!(
        "discovery server listening on port {}",
        server.port()
    ));
    start_settings(&cfg, &a, &store, &*say);
    // The link component's Site Manager side, before the API: the API takes its broker
    // (one per site, §SM.6).
    let (mut link, mut link_error) = start_link_part(
        &cfg,
        &a,
        (&store, &backend),
        &users,
        &parts,
        server.port(),
        &*say,
    );
    let (api, api_error) = start_api(
        &cfg,
        &a,
        server.port(),
        link.as_ref(),
        &users,
        &parts,
        &*say,
    );
    serve_mqtt_without_api(&cfg, link.as_ref(), api.as_ref(), &*say);
    if let (Some(l), Some(p)) = (link.as_ref(), api.as_ref()) {
        hook_link_and_api(l, p);
    }
    let voice = if cfg.voice {
        start_voice(
            &cfg,
            &a,
            &users,
            &backend,
            link.as_ref(),
            api.as_ref(),
            &*say,
        )
    } else {
        None
    };
    // The link component's HTTP port, Voice's routes at `/voice` there.
    if let (Some(l), Some(lc)) = (link.as_mut(), &cfg.link)
        && let Err(e) = serve_link_part(l, lc, api.as_ref(), voice.as_ref(), &*say)
    {
        link_error = Some(e);
    }
    let announcer = if cfg.announce {
        match SiteAnnouncer::start(server.port(), &a.ca_fingerprint()) {
            Ok(x) => Some(x),
            Err(e) => {
                say(format!("announcing the site on mDNS: {e}"));
                None
            }
        }
    } else {
        None
    };
    // Its lines also go to the API's log.
    let say_too: Arc<dyn Fn(String) + Send + Sync> = {
        let (say, api) = (say.clone(), api.clone());
        Arc::new(move |line: String| {
            if let Some(p) = &api {
                p.log(&line);
            }
            say(line);
        })
    };
    let stop = Arc::new(AtomicBool::new(false));
    let last_seen = Arc::new(crate::host_api::LastSeen::default());
    let events = EventsThread {
        a: a.clone(),
        stop: stop.clone(),
        say: say_too,
        api: api.clone(),
        journal: parts.journal.clone(),
        seen: last_seen.clone(),
        link_sm: link.as_ref().map(|l| l.sm.downgrade()),
        link_rt: link.as_ref().map(|l| l.rt.handle().clone()),
        dir: cfg.dir.clone(),
        store: store.clone(),
    }
    .spawn()?;
    Ok(Handle {
        authority: a,
        server: Some(server),
        api,
        api_error,
        _announcer: announcer,
        stop,
        events: Some(events),
        dir: cfg.dir,
        journal: parts.journal,
        last_seen,
        keys_noted: Default::default(),
        users,
        settings,
        link,
        link_error,
        voice,
    })
}

/// The parts the API and the link share: the site's one event log, on its one store
/// (§SM.6.2), and its one update manager (§SM.9; its audit the site's until the link
/// takes it over), with the settings store.
fn wire_parts(
    dir: &std::path::Path,
    a: &Authority,
    store: &idn_store::Store,
    settings: &crate::site_settings::SiteSettings,
    users: &Arc<crate::users::Users>,
) -> io::Result<crate::SiteParts> {
    let journal = crate::journal::Journal::open(store)?;
    let updates = crate::updates::Updates::new(dir, a.clone(), store.clone());
    {
        let u = users.clone();
        updates.set_audit(Arc::new(
            move |by: &str, fp: &str, action: &str, detail: serde_json::Value| {
                let mut detail = detail;
                if !fp.is_empty() {
                    detail["machine"] = fp.into();
                }
                u.audit(by, "", action, &detail, None);
            },
        ));
    }
    Ok(crate::SiteParts {
        journal,
        updates,
        settings: settings.clone(),
    })
}

/// At the start, before [`follow_password`]: a site password reset from the command line
/// into the Postgres store put in the folder (`crate::take_password_note`), what went
/// wrong said with `say`.
pub(crate) fn take_password_note(
    store: &idn_store::Store,
    dir: &std::path::Path,
    say: &(dyn Fn(String) + Send + Sync),
) {
    if let Err(e) = crate::take_password_note(store, dir) {
        say(format!(
            "the site password reset from the command line: {e}"
        ));
    }
}

/// The site password's hash checked at the start against the one the site's store last
/// saw ([`crate::users::follow_site_password`]); what was done said. Not checked (the
/// store can't be read or written): said, and tried again at the next start.
pub(crate) fn follow_password(
    a: &Authority,
    dir: &std::path::Path,
    store: &idn_store::Store,
    say: &(dyn Fn(String) + Send + Sync),
) {
    match crate::users::follow_site_password(a, dir, store) {
        Ok(true) => say(
            "the site password was changed while stopped: the administrator's tokens withdrawn"
                .into(),
        ),
        Ok(false) => {}
        Err(e) => say(format!(
            "the site password not checked for a change (tried again at the next start): {e}"
        )),
    }
}

/// What the command line leaves for a running Site Manager without its panel (a sidecar,
/// a tenant, one started without the panel), looked at every 5 seconds ([`Self::look`]):
/// a site password reset followed as at a start ([`crate::users::follow_site_password`]:
/// the administrator's tokens withdrawn unless the reset kept them; with the state in
/// Postgres its note put in the folder first, [`crate::take_password_note`]), and login
/// tokens chosen to be revoked (the folder's file, `tokens::apply_pending_revokes`; the
/// notes in Postgres, `tokens::apply_revoke_notes`). With the panel, its own look does
/// this and ends the sessions too (`State::follow_command_line`). Before,
/// nothing followed until a panel request, or the next start.
#[derive(Default)]
pub(crate) struct CommandLineFollow {
    /// The password file as last followed (`None`: not yet).
    password: Option<Option<Vec<u8>>>,
    /// What went wrong at the last look, as said (said again only when it changes).
    said: String,
}

impl CommandLineFollow {
    /// One look: the password file read, the file of tokens to revoke looked for, and in
    /// Postgres the notes read once. What was done said; what went wrong said once.
    pub(crate) fn look(&mut self, a: &Authority, dir: &std::path::Path, store: &idn_store::Store) {
        let say = |line: String| idn_open_protocol::log::log(&format!("site manager: {line}"));
        let mut wrong = Vec::new();
        let notes = if store.is_postgres() {
            match store.notes("") {
                Ok(n) => n,
                Err(e) => {
                    wrong.push(format!("the command line's notes not read: {e}"));
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };
        if notes.iter().any(|(k, _)| k == crate::PASSWORD_NOTE)
            && let Err(e) = crate::take_password_note(store, dir)
        {
            wrong.push(format!(
                "the site password reset from the command line: {e}"
            ));
        }
        let now = std::fs::read(dir.join(crate::PASSWORD_FILE)).ok();
        if self.password.as_ref() != Some(&now) {
            match crate::users::follow_site_password(a, dir, store) {
                Ok(changed) => {
                    if changed {
                        say("the site password was changed: the administrator's tokens \
                             withdrawn"
                            .into());
                    }
                    self.password = Some(now);
                }
                Err(e) => wrong.push(format!(
                    "the site password not checked for a change (tried again): {e}"
                )),
            }
        }
        match crate::tokens::apply_pending_revokes(a, dir) {
            Ok(0) => {}
            Ok(n) => say(format!(
                "{n} login token(s) chosen at the command line revoked (every machine refuses them)"
            )),
            Err(e) => wrong.push(format!(
                "login tokens chosen at the command line not revoked (tried again): {e}"
            )),
        }
        if notes
            .iter()
            .any(|(k, _)| k.starts_with(crate::tokens::REVOKE_NOTE))
        {
            match crate::tokens::apply_revoke_notes(a, store) {
                Ok(0) => {}
                Ok(n) => say(format!(
                    "{n} login token(s) chosen at the command line revoked (every machine \
                     refuses them)"
                )),
                Err(e) => wrong.push(format!(
                    "login tokens chosen at the command line not all revoked (tried again): {e}"
                )),
            }
        }
        let wrong = wrong.join("; ");
        if wrong != self.said {
            if !wrong.is_empty() {
                say(wrong.clone());
            }
            self.said = wrong;
        }
    }
}

/// What the start itself sets: a new site's window for machines, the site password.
fn start_settings(
    cfg: &Config,
    a: &Authority,
    store: &idn_store::Store,
    say: &(dyn Fn(String) + Send + Sync),
) {
    // A new site run by the IDN Node (the installer's, idn-site-manager.md §SM.2.2) opens
    // its window for machines by itself: its own computer's Node, the first to ask,
    // waited for a window no one had opened yet. Each still needs approving.
    if let Some(t) = cfg.open_new_site
        && a.devices().is_empty()
    {
        a.open_pairing(t);
        say(format!(
            "a new site: the window for machines is open for {} minutes",
            t.as_secs() / 60
        ));
    }
    // A password refused (too short) is said, not a reason to stop: a service would only
    // start again and again (a bug run; the program said so and kept serving). Set the
    // one way: a changed password withdraws the administrator's tokens, the same one given
    // again nothing (§SM.3.5).
    if let Some(p) = &cfg.password {
        let replaced = crate::users::replaces_another(&cfg.dir, p);
        match crate::users::set_site_password(a, &cfg.dir, store, p) {
            Ok(()) => say(crate::users::env_password_set_line(replaced).into()),
            Err(e) => say(format!("site password not taken: {e}")),
        }
    }
}

/// The link component's Site Manager side ([`Config::link`]), and why it doesn't run
/// when it was asked for and didn't start. Without it the audit still goes into the
/// store's table (F2): one audit, read the same way either way.
fn start_link_part(
    cfg: &Config,
    a: &Authority,
    (store, backend): (&idn_store::Store, &idn_store::Backend),
    users: &Arc<crate::users::Users>,
    parts: &crate::SiteParts,
    discovery_port: u16,
    say: &(dyn Fn(String) + Send + Sync),
) -> (Option<LinkRunning>, Option<String>) {
    match &cfg.link {
        Some(l) => match start_link(
            l,
            &cfg.dir,
            a,
            cfg.api_port.is_some(),
            (store, backend),
            users,
            parts,
            std::net::SocketAddr::from(([127, 0, 0, 1], discovery_port)),
        ) {
            Ok(r) => (Some(r), None),
            Err(e) => {
                say(format!("IDN Site Manager link: {e}"));
                (None, Some(e.to_string()))
            }
        },
        None => {
            users
                .audit_store()
                .set_sink(Arc::new(crate::link::server::TableAudit(store.clone())));
            (None, None)
        }
    }
}

/// The Site Manager's API on the network ([`Config::api_port`]), on the link's broker
/// when the link runs; and why it doesn't run when it was asked for and didn't start.
fn start_api(
    cfg: &Config,
    a: &Authority,
    discovery_port: u16,
    link: Option<&LinkRunning>,
    users: &Arc<crate::users::Users>,
    parts: &crate::SiteParts,
    say: &(dyn Fn(String) + Send + Sync),
) -> (Option<Arc<crate::SiteManagerPanel>>, Option<String>) {
    let Some(port) = cfg.api_port else {
        return (None, None);
    };
    match crate::SiteManagerPanel::start_on(
        a.clone(),
        &cfg.dir,
        discovery_port,
        port,
        link.map(|l| l.sm.broker().clone()),
        Some(users.clone()),
        parts.clone(),
    ) {
        Ok(p) => {
            say(format!(
                "IDN Site Manager API on https://{}:{}/ (certificate SHA-256 {})",
                idn_open_protocol::discovery::hostname().to_lowercase(),
                p.port,
                p.fingerprint
            ));
            (Some(Arc::new(p)), None)
        }
        Err(e) => {
            say(format!("IDN Site Manager API: {e}"));
            (None, Some(e.to_string()))
        }
    }
}

/// The broker's TCP port (`IDN_MQTT`): the API's to keep (its MQTT settings) when it
/// runs; the API asked for but not started, the link serves it as set rather than
/// nobody.
fn serve_mqtt_without_api(
    cfg: &Config,
    link: Option<&LinkRunning>,
    api: Option<&Arc<crate::SiteManagerPanel>>,
    say: &(dyn Fn(String) + Send + Sync),
) {
    if cfg.api_port.is_some()
        && api.is_none()
        && let (Some(l), Some(lc)) = (link, cfg.link.as_ref())
        && let Some(addr) = lc.server.mqtt
    {
        match l.rt.block_on(l.sm.serve_mqtt_tcp(addr)) {
            Ok(()) => say(format!(
                "MQTT on TCP {addr} served by the link (the API didn't start)"
            )),
            Err(e) => say(format!("MQTT on TCP {addr}: {e}")),
        }
    }
}

/// The link and the API as one Site Manager: named keys and tokens on the link's API
/// note their use in the API's key list; the broker's machine topics and events
/// through the link's records and journal (§SM.6.2).
fn hook_link_and_api(l: &LinkRunning, p: &Arc<crate::SiteManagerPanel>) {
    let weak = Arc::downgrade(&p.state);
    l.sm.on_key_used(Arc::new(move |id: &str| {
        if let Some(s) = weak.upgrade() {
            s.key_used(id, &idn_open_protocol::discovery::hostname());
        }
    }));
    // A user changed or removed on the link's API: their LAN sessions end, as a
    // change on the LAN API ends them (§SM.3.1).
    let weak = Arc::downgrade(&p.state);
    l.sm.on_user_changed(Arc::new(move |name: &str| {
        if let Some(s) = weak.upgrade() {
            s.sessions.end_user(name);
        }
    }));
    // One revoke (§SM.4.5): the LAN API's and the console's take the link's rule
    // (listed for good, a machine that left the site included).
    let (w, rt) = (l.sm.downgrade(), l.rt.handle().clone());
    *p.state.revoker.lock_ok() = Some(Arc::new(move |fp: &str, by: &str| {
        let sm = w
            .upgrade()
            .ok_or_else(|| io::Error::other("the link isn't running"))?;
        let _in = rt.enter();
        sm.revoke_machine(fp, by)
    }));
    // The site's commands (identify, restart, logs; `crate::machine_ops`): a machine
    // reached only on the link is sent them there.
    *p.state.link_side.lock_ok() = Some(l.sm.link_side());
    // The link's side of the machines (§SM.7): one list of them with the trust
    // connection's, and a machine connected on the link is reporting (the roll-up's
    // `offline`), its first report still to come right after a token join.
    let w = l.sm.downgrade();
    p.state.watch.linked.set(Arc::new(move || {
        w.upgrade().map(|sm| sm.link_sides()).unwrap_or_default()
    }));
    // The tags of the machines on the LAN only, kept with the link's records (§SM.4.5).
    let w = l.sm.downgrade();
    p.state.watch.linked.set_lan_tags(Arc::new(move || {
        w.upgrade().map(|sm| sm.lan_tags()).unwrap_or_default()
    }));
    // One update manager (E7): the API's LAN way and the link's way are both its
    // (`crate::updates`, set as each starts), so one rollout reaches either.
    if let Some(m) = &p.state.mqtt {
        let w = l.sm.downgrade();
        m.set_link(Arc::new(move |fp: &str| w.upgrade()?.topic_of(fp)));
    }
}

/// IDN Voice: one per Site Manager (§SM.12), its users the site's, at `/voice` on the
/// link's HTTP port too when that runs; where it is told to both APIs.
fn start_voice(
    cfg: &Config,
    a: &Authority,
    users: &Arc<crate::users::Users>,
    backend: &idn_store::Backend,
    link: Option<&LinkRunning>,
    api: Option<&Arc<crate::SiteManagerPanel>>,
    say: &(dyn Fn(String) + Send + Sync),
) -> Option<crate::voice::Running> {
    let (caller, audit): (Option<crate::voice::Caller>, crate::voice::Audit) =
        match (link, &cfg.link) {
            (Some(l), Some(lc)) => {
                let (c, a) = crate::link::http::voice::hooks(&l.sm, Arc::new(lc.api_key.clone()));
                (Some(c), a)
            }
            _ => {
                let u = users.clone();
                let a: crate::voice::Audit =
                    Arc::new(move |who: &str, action: &str, detail: serde_json::Value| {
                        u.audit(who, "", action, &detail, None)
                    });
                (None, a)
            }
        };
    let v = crate::voice::start(crate::voice::Parts {
        dir: cfg.dir.clone(),
        users: users.clone(),
        authority: a.clone(),
        logins: api.map_or_else(Default::default, |p| p.state.logins.clone()),
        broker: link
            .map(|l| l.sm.broker().clone())
            .or_else(|| api.and_then(|p| p.state.mqtt.as_ref().map(|m| m.broker().clone()))),
        backend: Some(backend.clone()),
        caller,
        sessions: api.map(|p| Arc::downgrade(&p.state)),
        audit,
        trust: Arc::new(idn_web::TrustedProxies::from_env()),
        api_port: api.map(|p| p.port),
        door: link.and_then(|l| l.sm.door()),
        public_urls: link.map(|l| {
            let w = l.sm.downgrade();
            Arc::new(move || w.upgrade().map(|sm| sm.public_urls()).unwrap_or_default())
                as crate::voice::PublicUrls
        }),
    });
    if let Some(port) = v.as_ref().and_then(|v| v.port) {
        say(format!(
            "IDN Voice on https://{}:{port}/voice/",
            idn_open_protocol::discovery::hostname().to_lowercase()
        ));
    }
    // Where it is, for phones asking either API (`/api/v1/voice`, `/api/voice`).
    let found = v.as_ref().and_then(crate::voice::Running::found);
    if let Some(p) = api {
        *p.state.voice.lock_ok() = found.clone();
    }
    if let Some(l) = link {
        l.sm.set_voice_found(found);
    }
    v
}

/// The link component's HTTP port served, Voice's routes at `/voice` there; the error
/// for [`Handle::link_error`] when the port can't be served.
fn serve_link_part(
    l: &mut LinkRunning,
    lc: &LinkComponent,
    api: Option<&Arc<crate::SiteManagerPanel>>,
    voice: Option<&crate::voice::Running>,
    say: &(dyn Fn(String) + Send + Sync),
) -> Result<(), String> {
    // The broker's TCP port asked for (`IDN_MQTT`, a container's): the API keeps it,
    // so it is turned on there (and stays on, as on the API).
    if let (Some(at), Some(m)) = (lc.server.mqtt, api.and_then(|p| p.state.mqtt.as_ref()))
        && let Err(e) = m.set(true, &at.to_string())
    {
        say(format!("site MQTT: {e}"));
    }
    match serve_link(l, lc, voice.and_then(|v| v.router())) {
        Ok(at) => {
            say(format!(
                "IDN Site Manager link: HTTP {at}, QUIC {}, site CA {}",
                lc.server.quic.map_or("off".into(), |q| q.to_string()),
                l.sm.ca_fingerprint()
            ));
            Ok(())
        }
        Err(e) => {
            say(format!("IDN Site Manager link: HTTP {}: {e}", lc.http));
            Err(format!("HTTP {}: {e}", lc.http))
        }
    }
}

/// Starts the link component's Site Manager side on a runtime of its own, with the site
/// authority `a` and the Site Manager's folder `dir`. With the API (`api`), the broker's
/// TCP port is the API's to keep (its MQTT settings, §SM.6.1): none here ([`start`] has
/// the link serve it when the API then doesn't start).
#[allow(clippy::too_many_arguments)]
fn start_link(
    l: &LinkComponent,
    dir: &std::path::Path,
    a: &Authority,
    api: bool,
    (store, backend): (&idn_store::Store, &idn_store::Backend),
    users: &Arc<crate::users::Users>,
    parts: &crate::SiteParts,
    discovery: std::net::SocketAddr,
) -> io::Result<LinkRunning> {
    // (At most `DEFAULT_WORKERS_MOST` workers: it waits on the network, never computes.)
    let rt = idn_common::runtime::build("idn-site-link", None)?;
    let mut c = l.server.clone();
    c.data_dir = dir.to_owned();
    c.authority = Some(a.clone());
    c.store = Some((store.clone(), backend.clone()));
    c.users = Some(users.clone());
    c.journal = Some(parts.journal.clone());
    c.updates = Some(parts.updates.clone());
    c.discovery = Some(discovery);
    if api {
        c.mqtt = None;
    }
    // (A sidecar runs on its own, never inside: `idn-site-manager` with `IDN_SIDECAR`.)
    c.sidecar = None;
    let sm = rt.block_on(crate::link::server::SiteManager::start(c))?;
    Ok(LinkRunning {
        rt,
        sm,
        http: None,
        http_stop: None,
    })
}

/// Serves the link component's routes on its HTTP port (on its runtime); the address
/// bound.
fn serve_link(
    l: &mut LinkRunning,
    lc: &LinkComponent,
    voice: Option<axum::Router>,
) -> io::Result<std::net::SocketAddr> {
    let (sm, key) = (l.sm.clone(), lc.api_key.clone());
    let (at, go) = l.rt.block_on(async {
        // (The router is built on the runtime.)
        let router = crate::link::http::router_opts(
            sm,
            key,
            crate::link::http::RouterOptions {
                voice: false,
                voice_routes: voice,
                trust: idn_web::TrustedProxies::from_env(),
            },
        );
        let listener = tokio::net::TcpListener::bind(lc.http).await?;
        let at = listener.local_addr()?;
        let (go, served) = crate::link::http::serve(listener, router);
        tokio::spawn(async move {
            if let Ok(Err(e)) = served.await {
                idn_open_protocol::log::log(&format!("site manager: link HTTP: {e}"));
            }
        });
        Ok::<_, io::Error>((at, go))
    })?;
    l.http = Some(at);
    l.http_stop = Some(go);
    Ok(at)
}

/// The site's keys opened, with what the start does before: a backup the API staged at the
/// last run (idn-site-manager.md §SM.8) put in place first, and after a restore (that one, or
/// `restored`) this machine's certificate from the restored keys, left beside the folder
/// for its Node to take in. For [`start`] and the program's `--setup`.
pub(crate) fn open_authority(
    dir: &std::path::Path,
    passphrase: Option<String>,
    restored: bool,
    host: Option<&(String, String)>,
    settings: &crate::site_settings::SiteSettings,
    say: &(dyn Fn(String) + Send + Sync),
) -> io::Result<Authority> {
    // (Already done by `start`, before the store opened: here for `--setup`.)
    let mut restored = restored;
    if crate::site_lists::apply_staged(dir)? {
        say("restored the backup the panel staged".into());
        restored = true;
    }
    // A new site takes machines by code or approval (extensions §E.10.10); a site made
    // before keeps what it has. New: no options kept in the settings store yet (not "no
    // CA key": a Node that makes a site makes its keys first).
    let new_site = idn_open_protocol::trust::OptionsStore::load(settings)?.is_none();
    // Its options in the site's one settings store (E6, §SM.5.4), never a file of its own.
    // Its lists there too, each change one transaction.
    let lists = crate::site_lists::SiteLists::open(settings.store(), dir)?;
    let a = Authority::open_with_stores(
        AuthorityConfig {
            state_dir: dir.to_owned(),
            passphrase,
        },
        Arc::new(settings.clone()),
        lists,
    )?;
    if new_site {
        a.set_join_mode(idn_open_protocol::trust::JoinMode::CodeOrApproval)?;
    }
    say(format!(
        "site authority: CA fingerprint {}",
        a.ca_fingerprint()
    ));
    let machine = match host {
        Some((spki, name)) => match idn_common::hex::unhex(spki.trim()) {
            Some(k) => Some((k, name.clone())),
            None => {
                say("restored: this machine's key isn't hex; no certificate made for it".into());
                None
            }
        },
        None => idn_open_protocol::backup::site_host(),
    };
    // (For a restore later: this machine, in the site already, doesn't stop it.)
    crate::backups::note_this_machine(
        dir,
        machine
            .as_ref()
            .map(|(spki, _)| idn_open_protocol::trust::pki::fingerprint(spki))
            .as_deref(),
    )?;
    // A host that named this machine: in the site from its first start, as the site's
    // own (never again by itself once it was in: one that left or was revoked stays so).
    let first = host.is_some()
        && machine.as_ref().is_some_and(|(spki, _)| {
            !a.ever_enrolled(&idn_open_protocol::trust::pki::fingerprint(spki))
        });
    // The site's CA beside it at every start of a host that named this machine: its Node
    // finds the site by it, and takes this start's address for it.
    if machine.is_some() && (host.is_some() || restored) {
        idn_common::fsutil::write_private(
            &dir.join(idn_open_protocol::backup::HOST_CA),
            &a.ca_der(),
        )?;
    }
    if (restored || first)
        && let Some((spki, name)) = machine
    {
        let (cert, _) = a.enrol_approved(&spki, &name, "app")?;
        idn_common::fsutil::write_private(&dir.join(idn_open_protocol::backup::HOST_CERT), &cert)?;
        say(if restored {
            "restored: this machine's certificate from the restored keys, for its Node".into()
        } else {
            "this machine's certificate, for its Node: in the site as its own".into()
        });
    }
    Ok(a)
}
