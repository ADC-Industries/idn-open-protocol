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
use idn_common::sync::LockOk as _;
use idn_open_protocol::discovery::DiscoveryServer;
use idn_open_protocol::discovery::site::SiteAnnouncer;
use idn_open_protocol::trust::{Authority, AuthorityConfig, AuthorityEvent};
pub use idn_open_protocol::trust::{KeyGrant, KeyRequest};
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
    /// This machine, for that certificate after a restore: its device key's SPKI (hex) and
    /// its name (`NodeCore::device_spki_hex`); `None`: from `IDN_SITE_HOST_SPKI` /
    /// `IDN_SITE_HOST_NAME` (as the Node sets them for the Site Manager it runs).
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

impl LinkRunning {
    /// Its links closed and its store settled (4 s at most), then its HTTP server, then
    /// its runtime. Inside an async context (an embedder's runtime, where nothing may
    /// block on another runtime) the stop runs on a thread of its own that keeps the
    /// runtime until the stop is done: waited for on a multi-thread runtime (the task
    /// moved off its worker meanwhile), left to finish on a current-thread one.
    fn stop(mut self) {
        let sm = self.sm.clone();
        let http_stop = self.http_stop.take();
        let stopping = async move {
            let _ = tokio::time::timeout(Duration::from_secs(4), sm.shutdown()).await;
            if let Some(tx) = http_stop {
                let _ = tx.send(true);
            }
        };
        let Ok(outer) = tokio::runtime::Handle::try_current() else {
            self.rt.block_on(stopping);
            return;
        };
        let t = std::thread::Builder::new()
            .name("idn-sm-link-stop".into())
            .spawn(move || {
                self.rt.block_on(stopping);
                // Outside any runtime here: dropped with its tasks given their 1 s.
                drop(self);
            });
        match t {
            Ok(t) if outer.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
                tokio::task::block_in_place(|| {
                    let _ = t.join();
                });
            }
            Ok(_) => {}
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
        crate::users::set_site_password(&self.authority, &self.dir, password)?;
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
            .map(|p| p.state.updates.state()["job"].clone())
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
                crate::tokens::issue_on(&self.authority, user, &a)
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
                admin_code: None,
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
        let mut opened = false;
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
                    if let Err(x) = a.approve(req.id) {
                        break Err(x);
                    }
                    approved = true;
                } else if !was_open && !opened {
                    a.open_pairing(Duration::from_secs(30));
                    opened = true;
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        if opened {
            a.close_pairing();
        }
        r.map(|()| e)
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

    /// Stops it: the API, the announcement, the discovery server and the events.
    pub fn stop(mut self) {
        self.end();
    }

    fn end(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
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

impl Drop for Handle {
    fn drop(&mut self) {
        self.end();
    }
}

/// Starts the Site Manager in this process. `say` gets its lines (what it did, the
/// authority's events: join requests, approvals, refusals), as the program prints them.
pub fn start(cfg: Config, say: impl Fn(String) + Send + Sync + 'static) -> io::Result<Handle> {
    let say: Arc<dyn Fn(String) + Send + Sync> = Arc::new(say);
    std::fs::create_dir_all(&cfg.dir)?;
    // A backup the API staged at the last run put in place before anything in the folder
    // is opened (the store included).
    let mut restored = cfg.restored;
    if idn_open_protocol::backup::apply_staged(&cfg.dir)? {
        say("restored the backup the panel staged".into());
        restored = true;
    }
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
    if (restored && store.redb().is_some()) || db_restored {
        match crate::link::server::sidecar::renew_after_restore_store(&store) {
            Ok(_) => {
                if db_restored && let Err(e) = store.clear_restored() {
                    say(format!("the database's restore mark not cleared: {e}"));
                }
            }
            Err(e) => say(format!("the restored store not renewed: {e}")),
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
    // The site's one list of users (§SM.3.1), shared by the API, the link and Voice.
    let users = Arc::new(crate::users::Users::new(&cfg.dir));
    let dir = cfg.dir.clone();
    let r = start_with(cfg, say, a, (store, backend, settings), users);
    if r.is_err() {
        crate::files::unregister(&dir);
    }
    r
}

/// [`start`] once the store, the settings on it and the site authority are open.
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
    let server = DiscoveryServer::start(cfg.discovery_port, Some(a.clone()))?;
    // The site's one event log, on its one store (§SM.6.2), and its one update manager
    // (§SM.9; its audit the site's until the link takes it over).
    let journal = crate::journal::Journal::open(&store)?;
    let updates = crate::updates::Updates::new(&cfg.dir, a.clone(), Some(store.clone()));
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
    let parts = crate::SiteParts {
        journal: journal.clone(),
        updates: updates.clone(),
        settings: settings.clone(),
    };
    say(format!(
        "discovery server listening on port {}",
        server.port()
    ));
    // A new site run by the IDN Node (the installer's, idn-site-manager.md §SM.2.2) opens its window for
    // machines by itself: its own computer's Node, the first to ask, waited for a window
    // no one had opened yet. Each still needs approving.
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
    // start again and again (bug run O-M4; the program said so and kept serving).
    if let Some(p) = &cfg.password {
        match crate::set_password(&cfg.dir, p) {
            Ok(()) => say("site password set".into()),
            Err(e) => say(format!("site password not taken: {e}")),
        }
    }
    // The link component's Site Manager side, before the API: the API takes its broker
    // (one per site, §SM.6).
    let mut link_error = None;
    let mut link = match &cfg.link {
        Some(l) => match start_link(
            l,
            &cfg.dir,
            &a,
            cfg.api_port.is_some(),
            (&store, &backend),
            &users,
            &parts,
            std::net::SocketAddr::from(([127, 0, 0, 1], server.port())),
        ) {
            Ok(r) => Some(r),
            Err(e) => {
                say(format!("IDN Site Manager link: {e}"));
                link_error = Some(e.to_string());
                None
            }
        },
        // Without the link the audit still goes into the store's table (F2): one audit,
        // read the same way either way.
        None => {
            users
                .audit_store()
                .set_sink(Arc::new(crate::link::server::TableAudit(store.clone())));
            None
        }
    };
    let mut api_error = None;
    let api = match cfg.api_port {
        Some(port) => {
            match crate::SiteManagerPanel::start_on(
                a.clone(),
                &cfg.dir,
                server.port(),
                port,
                link.as_ref().map(|l| l.sm.broker().clone()),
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
                    Some(Arc::new(p))
                }
                Err(e) => {
                    say(format!("IDN Site Manager API: {e}"));
                    api_error = Some(e.to_string());
                    None
                }
            }
        }
        None => None,
    };
    // The broker's TCP port (`IDN_MQTT`): the API's to keep (its MQTT settings) when it
    // runs; the API asked for but not started, the link serves it as set rather than
    // nobody.
    if cfg.api_port.is_some()
        && api.is_none()
        && let (Some(l), Some(lc)) = (link.as_ref(), cfg.link.as_ref())
        && let Some(addr) = lc.server.mqtt
    {
        match l.rt.block_on(l.sm.serve_mqtt_tcp(addr)) {
            Ok(()) => say(format!(
                "MQTT on TCP {addr} served by the link (the API didn't start)"
            )),
            Err(e) => say(format!("MQTT on TCP {addr}: {e}")),
        }
    }
    // The link and the API as one Site Manager: named keys and tokens on the link's API
    // note their use in the API's key list; the broker's machine topics and events
    // through the link's records and journal (§SM.6.2).
    if let (Some(l), Some(p)) = (link.as_ref(), api.as_ref()) {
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
        // One update manager (E7): the API's LAN way and the link's way are both its
        // (`crate::updates`, set as each starts), so one rollout reaches either.
        if let Some(m) = &p.state.mqtt {
            let w = l.sm.downgrade();
            m.set_link(Arc::new(move |fp: &str| w.upgrade()?.topic_of(fp)));
        }
    }
    // IDN Voice: one per Site Manager (§SM.12), its users the site's, at `/voice` on the
    // link's HTTP port too when that runs.
    let voice = if cfg.voice {
        let (caller, audit): (Option<crate::voice::Caller>, crate::voice::Audit) =
            match (link.as_ref(), &cfg.link) {
                (Some(l), Some(lc)) => {
                    let (c, a) =
                        crate::link::http::voice::hooks(&l.sm, Arc::new(lc.api_key.clone()));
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
            logins: api
                .as_ref()
                .map_or_else(Default::default, |p| p.state.logins.clone()),
            broker: link.as_ref().map(|l| l.sm.broker().clone()).or_else(|| {
                api.as_ref()
                    .and_then(|p| p.state.mqtt.as_ref().map(|m| m.broker().clone()))
            }),
            backend: Some(backend.clone()),
            caller,
            sessions: api.as_ref().map(|p| Arc::downgrade(&p.state)),
            audit,
            trust: Arc::new(idn_open_protocol::web::TrustedProxies::from_env()),
            api_port: api.as_ref().map(|p| p.port),
            door: link.as_ref().and_then(|l| l.sm.door()),
            public_urls: link.as_ref().map(|l| {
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
        if let Some(p) = &api {
            *p.state.voice.lock_ok() = found.clone();
        }
        if let Some(l) = &link {
            l.sm.set_voice_found(found);
        }
        v
    } else {
        None
    };
    // The link component's HTTP port, Voice's routes at `/voice` there.
    if let (Some(l), Some(lc)) = (link.as_mut(), &cfg.link) {
        // The broker's TCP port asked for (`IDN_MQTT`, a container's): the API keeps it,
        // so it is turned on there (and stays on, as on the API).
        if let (Some(at), Some(m)) = (
            lc.server.mqtt,
            api.as_ref().and_then(|p| p.state.mqtt.as_ref()),
        ) && let Err(e) = m.set(true, &at.to_string())
        {
            say(format!("site MQTT: {e}"));
        }
        match serve_link(l, lc, voice.as_ref().and_then(|v| v.router())) {
            Ok(at) => say(format!(
                "IDN Site Manager link: HTTP {at}, QUIC {}, site CA {}",
                lc.server.quic.map_or("off".into(), |q| q.to_string()),
                l.sm.ca_fingerprint()
            )),
            Err(e) => {
                say(format!("IDN Site Manager link: HTTP {}: {e}", lc.http));
                link_error = Some(format!("HTTP {}: {e}", lc.http));
            }
        }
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
    // The authority's events, as they happen (looked at each second for the stop); and
    // the devices' comings and goings, and their reports kept.
    let events = {
        let (a, stop, say, api) = (a.clone(), stop.clone(), say_too, api.clone());
        let (ev, seen) = (journal.clone(), last_seen.clone());
        let link_sm = link.as_ref().map(|l| l.sm.downgrade());
        let link_rt = link.as_ref().map(|l| l.rt.handle().clone());
        let dir = cfg.dir.clone();
        std::thread::Builder::new()
            .name("idn-site-events".into())
            .spawn(move || {
                let mut online = online_now(&a);
                // Machines that typed a join code, until their join is told (its method).
                let mut by_code = std::collections::BTreeSet::new();
                // The site's options' version as last sent: on a change (from the API, the
                // console or a host) every machine is sent its settings again, each the way
                // it is connected (one push, §SM.5.3: they carry unattended remote support,
                // and over the link the options, which a machine with no trust connection
                // checks tokens with; idn-link.md §L.4.8).
                let mut options_v = a.options().version;
                // The Nodes reporting on their trust connection as last looked at.
                let mut reporting = std::collections::BTreeSet::new();
                while !stop.load(Ordering::Relaxed) {
                    let e = a.recv(Duration::from_secs(1));
                    let reports = a.node_reports();
                    seen.note(&reports);
                    let now: std::collections::BTreeSet<String> =
                        reports.into_iter().map(|r| r.fingerprint).collect();
                    if let (Some(sm), Some(rt)) =
                        (link_sm.as_ref().and_then(|w| w.upgrade()), &link_rt)
                    {
                        let v = a.options().version;
                        if v != options_v {
                            options_v = v;
                            let sm = sm.clone();
                            rt.spawn(async move { sm.push_site_settings().await });
                        }
                        // A Node that started reporting on the LAN: its settings there (one
                        // on the link gets them at its hello).
                        for fp in now.difference(&reporting) {
                            let (sm, fp) = (sm.clone(), fp.clone());
                            rt.spawn(async move { sm.push_machine_settings(&fp).await });
                        }
                    }
                    reporting = now;
                    // Relayed pairings past their life: their relays told, the host too.
                    a.expire_key_requests();
                    // Keys made for pairings taken back as they were sent: nobody holds
                    // them, so they go (bug run 2026-11-24).
                    for key in a.take_unclaimed_keys() {
                        if let Some(p) = &api {
                            let r = p.state.api_key_revoke(&serde_json::json!({"id": key}));
                            p.state.users.audit_store().write(
                                "site",
                                "",
                                "",
                                "key_request/unclaimed",
                                &serde_json::json!({"key": key}),
                                r.as_ref().err().map(String::as_str),
                            );
                            say(format!("API key {key} revoked: its pairing was taken back as it was approved"));
                        }
                    }
                    online_events(&a, &ev, &mut online);
                    if let Some(e) = e {
                        // A machine asking for its newest release: answered (§N.42).
                        if let AuthorityEvent::UpdateCheck {
                            fingerprint,
                            product,
                            ..
                        } = &e
                        {
                            if let Some(p) = &api {
                                p.state.answer_update_check(fingerprint, product);
                            }
                            continue;
                        }
                        // A named API key's use: its `last_used`, not a log line.
                        if let AuthorityEvent::KeyUsed { key, machine } = &e {
                            if let Some(p) = &api {
                                p.state.key_used(key, machine);
                            }
                            continue;
                        }
                        if let Some(p) = &api {
                            code_audit(p, &e);
                        }
                        // Every join gives the machine its record (§SM.4.5), so it may
                        // also open the link; a revoke here marks it (the CRL is shared).
                        machine_record(
                            &a,
                            &e,
                            link_sm.as_ref().and_then(|w| w.upgrade()).as_ref(),
                            api.as_deref(),
                            &mut by_code,
                        );
                        // The site CA's lists changed (a join, a revoke, a leave from any
                        // side): sent to the store's copy of the folder at once.
                        if matches!(
                            e,
                            AuthorityEvent::Approved(_)
                                | AuthorityEvent::Revoked(_)
                                | AuthorityEvent::Left { .. }
                        ) {
                            crate::files::changed(&dir);
                        }
                        typed_event(&ev, api.as_deref(), &e);
                        say(event_line(e));
                    }
                }
            })?
    };
    Ok(Handle {
        authority: a,
        server: Some(server),
        api,
        api_error,
        _announcer: announcer,
        stop,
        events: Some(events),
        dir: cfg.dir,
        journal,
        last_seen,
        keys_noted: Default::default(),
        users,
        settings,
        link,
        link_error,
        voice,
    })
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
                trust: idn_open_protocol::web::TrustedProxies::from_env(),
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
/// for its Node to take in (F6-4). For [`start`] and the program's `--setup`.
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
    if idn_open_protocol::backup::apply_staged(dir)? {
        say("restored the backup the panel staged".into());
        restored = true;
    }
    // A new site takes machines by code or approval (extensions §E.10.10); a site made
    // before keeps what it has. New: no options kept in the settings store yet (not "no
    // CA key": a Node that makes a site makes its keys first, bug run 2026-12-08-2a-2).
    let new_site = idn_open_protocol::trust::OptionsStore::load(settings)?.is_none();
    // Its options in the site's one settings store (E6, §SM.5.4), never a file of its own.
    let a = Authority::open_with_options(
        AuthorityConfig {
            state_dir: dir.to_owned(),
            passphrase,
        },
        Arc::new(settings.clone()),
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
    if restored && let Some((spki, name)) = machine {
        let (cert, _) = a.enrol_approved(&spki, &name, "app")?;
        idn_open_protocol::trust::pki::write_private(
            &dir.join(idn_open_protocol::backup::HOST_CA),
            &a.ca_der(),
        )?;
        idn_open_protocol::trust::pki::write_private(
            &dir.join(idn_open_protocol::backup::HOST_CERT),
            &cert,
        )?;
        say("restored: this machine's certificate from the restored keys, for its Node".into());
    }
    if let Some(code) = a.admin_code() {
        say(format!("site authority: one-time admin code {code}"));
    }
    Ok(a)
}
