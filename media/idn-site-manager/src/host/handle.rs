//! The running Site Manager's [`Handle`]: what it tells and does, and its stop.

use super::*;
use crate::{Code, SiteError};
use std::time::Instant;

/// The API isn't there to run it.
fn no_api() -> SiteError {
    Code::NotRunning.why("the Site Manager's API isn't running")
}

/// The Site Manager running in this process; stopped with [`Handle::stop`] or when dropped.
pub struct Handle {
    pub(super) authority: Authority,
    pub(super) server: Option<DiscoveryServer>,
    pub(super) api: Option<Arc<crate::SiteManagerPanel>>,
    /// Why the API asked for didn't start.
    pub(super) api_error: Option<String>,
    pub(super) _announcer: Option<SiteAnnouncer>,
    pub(super) stop: Arc<AtomicBool>,
    pub(super) events: Option<std::thread::JoinHandle<()>>,
    pub(super) dir: PathBuf,
    /// The site's one event log (`crate::journal`): the API's push channel's, the link's
    /// stream's, the broker's `idn/site/events`.
    pub(super) journal: crate::journal::Journal,
    /// Each machine's last report, for its health after it goes offline.
    pub(super) last_seen: Arc<crate::host_api::LastSeen>,
    /// When each API key checked here was last noted as used (at most once a minute).
    pub(super) keys_noted: crate::tokens::KeyUse,
    /// The site's users (the role a token's subject has).
    pub(super) users: Arc<crate::users::Users>,
    /// The site's one settings store (§SM.5.4): options, module files, templates.
    pub(super) settings: crate::site_settings::SiteSettings,
    /// The link component, when it runs ([`Config::link`]).
    pub(super) link: Option<LinkRunning>,
    /// Why the link component asked for doesn't run, or its HTTP port isn't served.
    pub(super) link_error: Option<String>,
    /// IDN Voice, when it was asked for ([`Config::voice_options`]): running, or tried again.
    pub(super) voice: Option<crate::voice::Kept>,
    /// The name its log lines start with ([`Config::log_name`]), when it has one.
    pub(super) log_name: Option<String>,
    /// Whether this start made the site.
    pub(super) new_site: bool,
    /// The folder's store registered while it runs (`crate::files`); let go last.
    pub(super) store_kept: Option<crate::files::StoreKept>,
}

/// The site's events for a thread of the host's own ([`Handle::events_reader`]): it holds no
/// part of the Site Manager, so the [`Handle`] can be stopped while the thread waits, and the
/// wait then ends.
#[derive(Clone)]
pub struct EventsReader {
    journal: crate::journal::WeakJournal,
    stop: Arc<AtomicBool>,
}

/// How long a reader's wait goes on before it looks for the stop again.
const READER_LOOK: Duration = Duration::from_millis(250);

impl EventsReader {
    /// The events after place `since` ([`Handle::events`]), waiting up to `timeout` for one
    /// when there is none yet; `None` once the Site Manager stops (within a moment), and
    /// from then on.
    pub fn wait(&self, since: u64, timeout: Duration) -> Option<SiteEvents> {
        let until = Instant::now() + timeout;
        loop {
            if self.stop.load(Ordering::Relaxed) {
                return None;
            }
            let left = until.saturating_duration_since(Instant::now());
            // (The journal held for one short wait at a time: it holds the database open.)
            let page = self.journal.upgrade()?.wait(since, left.min(READER_LOOK));
            if !page.0.is_empty() || page.2 || page.1 != since || Instant::now() >= until {
                return Some(SiteEvents::of(page));
            }
        }
    }
}

impl Handle {
    /// Whether this start made a new site: the folder (or the database) held none. A host
    /// that expects its own site says so to its person, or starts with
    /// [`start_existing`](crate::host::start_existing).
    pub fn new_site(&self) -> bool {
        self.new_site
    }

    /// Its API's state, for the tests of the parts behind it.
    #[cfg(test)]
    pub(crate) fn state_of_tests(&self) -> Arc<crate::State> {
        self.api.as_ref().expect("its API serves").state.clone()
    }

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
        let l = self
            .link()
            .ok_or_else(|| Code::NoLink.io("the link component doesn't run"))?;
        l.set_remote_access(ra)
    }

    /// How the site is reached from off site now (§SM.17.2); `None` without the link
    /// component.
    pub fn reach(&self) -> Option<crate::link::server::Reach> {
        self.link().map(|l| l.reach())
    }

    /// IDN Voice's HTTPS port (its API, for handsets), when it runs and serves one.
    pub fn voice_port(&self) -> Option<u16> {
        self.voice.as_ref()?.port()
    }

    /// Why the IDN Voice asked for ([`Config::voice_options`]) doesn't run, or runs without
    /// the HTTPS port asked for (taken by another program) or without IDN's link; `None` when
    /// nothing is wrong now or it wasn't asked for. Each is tried again until it is there; a
    /// Voice that didn't start 5 s to 5 minutes apart
    /// ([`voice_retry_at_ms`](Self::voice_retry_at_ms)), unless a setting is wrong or its
    /// database damaged: only a restart of the Site Manager tries that again. The event
    /// `voice_failed` tells each as it happens.
    pub fn voice_error(&self) -> Option<String> {
        self.voice.as_ref()?.error()
    }

    /// When the IDN Voice that couldn't start is tried again (Unix ms); `None`: it runs, wasn't
    /// asked for, a try is under way, or it isn't tried again.
    pub fn voice_retry_at_ms(&self) -> Option<u64> {
        self.voice.as_ref()?.retry_at_ms()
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
            self.log_name.as_deref(),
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
    ) -> Result<serde_json::Value, SiteError> {
        self.run_from(user, &Caller::default(), c)
    }

    /// [`run`](Self::run) for `caller`: the audit entry has their address and client
    /// (`peer`, `client`), as a change made over HTTP has.
    pub fn run_from(
        &self,
        user: &str,
        caller: &Caller,
        c: &crate::typed::SiteCommand,
    ) -> Result<serde_json::Value, SiteError> {
        self.api.as_ref().ok_or_else(no_api)?.run(user, caller, c)
    }

    /// The status's `cloud` part (§SM.8.2), as `GET /api/v1/status` answers it: the
    /// settings (`on`, `location`: the storage location's id, `folder`, the hours,
    /// `keep_days`, `hold_back_percent`, `overdue_days`, what is copied), `location_error`
    /// (why the location can't be used from here, empty when it can), `machine` (this
    /// machine's folder there), `here` (this machine's own copy, null until it first ran:
    /// its `jobs`, the site's backups, the library served here and Voice's recordings),
    /// `machines` (each other machine by fingerprint: `online`, `folder`, its last `answer`
    /// with its jobs, and when, `at`), `now_at`, `copies`, `verify` (the read-back check)
    /// and `rclone`. `None` without the API ([`Config::api_port`]); change it
    /// with [`run`](Self::run) (`SiteCommand::CloudBackup` and the others).
    pub fn cloud_status(&self) -> Option<serde_json::Value> {
        self.api.as_ref().map(|p| p.state.cloud_state())
    }

    /// How the site's backups do, as `GET /api/v1/status` answers it: its two parts
    /// `{"backups", "cloud"}`. `backups` (§SM.8.1): the schedule, `passphrase_set` (never the
    /// passphrase), the last run (`last_at`, `last_file`, `last_error`), `sent_at`, `unsent`
    /// and the `files` here. `cloud` (§SM.8.2): [`cloud_status`](Self::cloud_status). A read:
    /// nothing is changed or audited. Needs the API ([`Config::api_port`]).
    pub fn backups_status(&self) -> Result<serde_json::Value, SiteError> {
        let state = &self.api.as_ref().ok_or_else(no_api)?.state;
        Ok(serde_json::json!({
            "backups": state.backups_state(),
            "cloud": state.cloud_state(),
        }))
    }

    /// How the restores from the cloud copies do, as the status's `cloud.restore` has it
    /// (§SM.8.2): `{"site": {running, last}, "machines": {FOLDER: {running, last}}}`, the
    /// restore or look (a preview) under way and the last one ended, here and on each machine
    /// that says one. A read: nothing is changed or audited. Needs the API
    /// ([`Config::api_port`]).
    pub fn restore_status(&self) -> Result<serde_json::Value, SiteError> {
        let state = &self.api.as_ref().ok_or_else(no_api)?.state;
        Ok(state.cloud_state()["restore"].take())
    }

    /// The site's typed events after place `since`, oldest first, and the place to ask from
    /// next (0: from the oldest kept). One call gives the newest 500 at most
    /// (`IDN_EVENTS_PAGE`): with more after `since` it gives the newest of them, `missed`.
    /// The older ones (100,000 are kept, `IDN_EVENTS_KEPT`) are read in pages with the link
    /// component's [`journal_after`](crate::link::server::SiteManager::journal_after) or
    /// `GET /api/v1/events/recent`. The events: join requests and their end, devices joined, denied,
    /// refused, removed, online and offline, join codes used, expired, burned and tried
    /// wrong, and the other typed events (a machine needing attention, a version mismatch,
    /// the machines' own: [`SiteEvent::Other`]). The same list as the push channel's.
    /// `missed`: some after `since` aren't in the answer (read the whole state again).
    pub fn events(&self, since: u64) -> SiteEvents {
        SiteEvents::of(self.journal.since(since))
    }

    /// The events for a thread of the host's own, which may wait there while the host keeps
    /// this handle to itself, and stops it.
    pub fn events_reader(&self) -> EventsReader {
        EventsReader {
            journal: self.journal.downgrade(),
            stop: self.stop.clone(),
        }
    }

    /// [`events`](Self::events), waiting up to `timeout` for one when there is none after
    /// `since` yet. A stop doesn't end the wait: a thread of its own takes an
    /// [`events_reader`](Self::events_reader).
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
    ) -> Result<serde_json::Value, SiteError> {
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
    ) -> Result<serde_json::Value, SiteError> {
        // (Not a name of the API keys' nor of Voice's own principals: §SM.3.5.)
        if let Some(why) = crate::tokens::host_name_error(user) {
            return Err(why.into());
        }
        let mut ask = serde_json::json!({"aud": aud, "scope": scope});
        if let Some(t) = ttl {
            ask["ttl_s"] = t.as_secs().into();
        }
        match &self.api {
            Some(p) => p.issue_token_for(user, caller, &ask),
            None => {
                let a = crate::tokens::Ask::parse(&ask)?;
                crate::tokens::issue_on(
                    &self.authority,
                    self.settings.store(),
                    user,
                    &a,
                    self.log_name.as_deref(),
                )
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
    pub fn verify_token(
        &self,
        token: &str,
        app: &str,
    ) -> Result<crate::tokens::SiteToken, SiteError> {
        use idn_open_protocol::trust::token;
        let engine = format!("{}{app}", token::APP_PREFIX);
        if !token::engine_ok(&engine) {
            return Err(format!("{engine:?}: not an app audience (a-z, 0-9, - _ .)").into());
        }
        crate::tokens::verify_site_token(&self.authority, &self.users, token, &engine)
            .inspect(|t| self.key_used(t))
            .map_err(SiteError::from)
    }

    /// A named API key checked here: its `last_used` (and this machine as its
    /// `last_machine`) in the Site Manager's list, as the other machines' Nodes report a
    /// key's use (`Enrollment::report_key_use`); at most once a minute a key.
    pub(super) fn key_used(&self, c: &idn_open_protocol::trust::token::Claims) {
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

    /// What waits for a person's answer, the longest waiting first: machines that asked to
    /// join (`kind` `lan`, or `token` with a waiting enrolment token) and programs that
    /// asked for a key through a machine (`program`), as `GET /api/v1/waiting` lists them.
    /// With or without the API.
    pub fn waiting(&self) -> Result<Vec<serde_json::Value>, SiteError> {
        let asked = match self.link() {
            Some(l) => l.waiting()?,
            None => Vec::new(),
        };
        Ok(crate::waiting::with_tokens(&self.authority, &asked))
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
    ) -> Result<serde_json::Value, SiteError> {
        let p = self.api.as_ref().ok_or_else(no_api)?;
        let r = self
            .key_requests()
            .into_iter()
            .find(|r| r.id == id)
            .ok_or_else(|| Code::NotFound.why(format!("no pairing {id} waiting")))?;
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
                audit(Some(&e.text));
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
            let e = SiteError::from(e);
            audit(Some(&e.text));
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
    ) -> Result<(), SiteError> {
        let r = self
            .authority
            .answer_key_request(id, &KeyGrant::refused(why))
            .map_err(SiteError::from);
        if let Some(p) = &self.api {
            p.state.users.audit_store().write(
                user,
                &caller.address,
                &caller.client,
                "key_request/deny",
                &serde_json::json!({"id": id, "why": why}),
                r.as_ref().err().map(|e| e.text.as_str()),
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
    pub fn withdraw_tokens(&self, user: &str) -> Result<(), SiteError> {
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

    /// IDN Voice's three switches for the site changed while it runs (one not given stays as
    /// it is), as `by`; what is on now. Voice and messaging off: sign-in, presence, SOS and
    /// app data go on. Kept over
    /// a restart with the same [`Config::voice`] and [`Config::messaging`]. `not_running`
    /// when Voice doesn't run here. On a thread that may wait (the store).
    pub fn set_voice_features(
        &self,
        voice: Option<bool>,
        messaging: Option<bool>,
        data: Option<bool>,
        by: &str,
    ) -> Result<crate::VoiceFeatures, SiteError> {
        crate::voice::set_features(self.running_voice(), voice, messaging, data, by)
    }

    /// Pages of these origins (`https://app.example.com`) may use IDN Voice from now on, in
    /// place of those it listed until now, as `by`: for a program whose addresses change while
    /// it runs. Not kept: the next start takes `IDN_VOICE_ORIGINS`'s again. `bad_request`: one
    /// of them isn't an origin, nothing changed; `not_running` when Voice doesn't run here.
    pub fn set_voice_origins(&self, origins: &[String], by: &str) -> Result<(), SiteError> {
        crate::voice::set_origins(self.running_voice(), origins, by)
    }

    fn running_voice(&self) -> Option<crate::voice::Asked> {
        self.voice.as_ref().and_then(crate::voice::Kept::asked)
    }

    /// `payload` pushed under `topic` to every session of the people `keys` connected to IDN
    /// Voice now: how many it was handed to, its id, and how many apps away now it is kept for
    /// ([`SiteManager::send_data`](crate::link::server::SiteManager::send_data)).
    /// `not_running` when Voice doesn't run here.
    pub fn send_data(
        &self,
        keys: &[String],
        topic: &str,
        payload: &str,
    ) -> Result<idn_voice::DataPushed, SiteError> {
        crate::voice::send_data(self.running_voice(), keys, topic, payload)
    }

    /// What became of push `push` for each session it was for. `not_found`: no such push, or
    /// longer ago than Voice's `data_state_s`; `not_running` when Voice doesn't run here.
    pub fn data_state(&self, push: u64) -> Result<Vec<idn_voice::DataDelivery>, SiteError> {
        crate::voice::data_state(self.running_voice(), push)
    }

    /// The answer to a session's request, which came to the link component's event stream
    /// as `voice.data` ([`SiteManager::answer_data`](crate::link::server::SiteManager::answer_data)).
    /// `not_running` without Voice or the link component.
    pub fn answer_data(
        &self,
        request: u64,
        status: &str,
        payload: Option<String>,
    ) -> Result<(), SiteError> {
        self.link()
            .ok_or_else(crate::voice::not_running)?
            .answer_data(request, status, payload)
    }

    /// IDN Voice's sessions now, those waiting to resume too. `not_running` when Voice
    /// doesn't run here.
    pub fn voice_sessions(&self) -> Result<Vec<crate::VoiceSession>, SiteError> {
        crate::voice::sessions(self.running_voice())
    }

    /// A line for the Site Manager's log: the process's, as its own lines, and the one its
    /// API shows (`/api/v1/log`) when that runs. (Without the API it went nowhere.)
    pub fn log(&self, line: &str) {
        crate::link::server::log_as(self.log_name.as_deref(), line);
        if let Some(p) = &self.api {
            p.log(line);
        }
    }

    /// A backup of the running site (§SM.8), encrypted with `passphrase`: the folder's
    /// files ([`crate::backup_skip`] left out) and a consistent copy of its open database.
    /// The way to back up a Site Manager that runs: its database's file, copied as it is
    /// while open, may be caught mid-write. Refused when the state is in Postgres (back up
    /// the database instead).
    pub fn backup(&self, passphrase: &str) -> io::Result<Vec<u8>> {
        let b = crate::backups::make(&self.dir, &crate::backup_skip(), passphrase)?;
        self.log("host: a backup made");
        Ok(b)
    }

    /// Stages the site backup `backup` (as [`backup`](Self::backup) or the panel made it)
    /// to take this Site Manager's place at its next start (§SM.8): stop it and start it
    /// again to finish. As the panel's restore: refused once machines other than this
    /// one have joined the site, and not put in place when one joins before the start,
    /// nor after a week. The backup's API keys and login tokens are switched off when
    /// it is put in place unless kept (`keep_api_keys`, `keep_login_tokens`). What it
    /// holds is given back, and what else to stop before that start
    /// ([`Staged::stop_first`]: a Voice server in a program of its own; the log says it too).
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
    ) -> io::Result<Staged> {
        crate::backups::only_on_redb(&self.dir, "restore")?;
        if crate::backups::machines_joined(&self.authority, &self.dir) {
            return Err(Code::Conflict.io(crate::backups::MACHINES_JOINED));
        }
        let m = crate::backups::stage(
            &self.dir,
            backup,
            passphrase,
            keep_api_keys,
            keep_login_tokens,
        )?;
        self.log(&format!(
            "host: a backup of {} staged; restart the Site Manager to finish{}",
            m.created,
            m.but_first()
        ));
        Ok(m)
    }

    /// Stops it: the API, the announcement, the discovery server and the events. Its
    /// database (redb) is closed when this returns, so [`start`] on the same folder works
    /// at once: a part still ending is waited for ([`STORE_CLOSE_MOST`] at most, and
    /// said in the log when it took over a second). A handle only dropped stops the same
    /// without that wait.
    ///
    /// The parts of the stop are waited for [`PARTS_MOST`] in all, the link's too: one
    /// held up, by a database that doesn't answer or a call to another program, is said in
    /// the log and left to end by itself. A database that gives no answer within
    /// [`STORE_ANSWER_MOST`] isn't asked again.
    pub fn stop(self) {
        let dir = self.dir.clone();
        let name = self.log_name.clone();
        let redb = crate::files::store_of(&dir).is_some_and(|s| !s.is_postgres());
        // (Another program's store isn't waited for: it goes on.)
        let apart = self.voice.as_ref().is_some_and(crate::voice::Kept::apart);
        drop(self);
        if redb {
            // (One wait for both.)
            let until = Instant::now() + STORE_CLOSE_MOST;
            wait_closed(
                &dir.join(crate::site_lists::STORE_FILE),
                until,
                name.as_deref(),
            );
            // Voice's own beside it, where there is one (its tick may hold it a moment
            // longer).
            let voice = dir.join("voice").join("voice.redb");
            if voice.exists() && !apart {
                wait_closed(&voice, until, name.as_deref());
            }
        }
    }

    pub(super) fn end(&mut self) {
        // (One deadline for all of it. Each part had a wait of its own after the ones
        // before it: with a database gone they added up past the stop's limit.)
        let until = Instant::now() + PARTS_MOST;
        self.stop.store(true, Ordering::Relaxed);
        self.stores_closing(until);
        // Whatever waits for a machine's answer stops waiting: such a wait, on a thread of
        // its own, kept the site's files open for its whole timeout.
        self.authority.close();
        // The API and the cloud copy told now: they end while the link does.
        if let Some(p) = &self.api {
            p.tell_stop();
        }
        // The link first: its machines' links closed and its store settled while the
        // broker it shares with the API is still there.
        let name = self.log_name.clone();
        // (A part that took its time is named: a slow stop says what it waited for.)
        let slow = |what: &str, began: Instant| {
            let took = began.elapsed();
            if took >= PART_SLOW {
                crate::link::server::log_as(
                    name.as_deref(),
                    &format!(
                        "site manager: stopping: {what} took {:.1} s to end",
                        took.as_secs_f32()
                    ),
                );
            }
        };
        if let Some(l) = self.link.take() {
            let began = Instant::now();
            l.stop();
            slow("the link", began);
        }
        // (`after`: how many parts come after this one, each with its least time kept.)
        let part = |what: &str, after: u32, f: Box<dyn FnOnce() + Send>| {
            let began = Instant::now();
            if done_by(until - PART_LEAST * after, f) {
                slow(what, began);
            } else {
                crate::link::server::log_as(
                    name.as_deref(),
                    &format!(
                        "site manager: stopping: {what} still not ended; going on (it ends \
                         by itself)"
                    ),
                );
            }
        };
        // (Its writer finishes what it was handed.)
        if let Some(v) = self.voice.take() {
            part("Voice", 2, Box::new(move || drop(v)));
        }
        self._announcer.take();
        self.server.take();
        // (The events thread holds the API too: whichever lets go of it last waits for its
        // connections and the cloud copy. That thread may be in a call to the store.)
        let (api, events) = (self.api.take(), self.events.take());
        part(
            "the API and the events",
            1,
            Box::new(move || {
                drop(api);
                if let Some(t) = events {
                    let _ = t.join();
                }
            }),
        );
        // What changed in the folder since the last sync sent to the store, then its last
        // handle here (the link's gone with it): the database closes. (A little less
        // than the part has: one out of time says so itself.)
        let dir = self.dir.clone();
        let sent_by = until.max(Instant::now() + PART_LEAST) - LAST_SYNC_WORD;
        part(
            "the folder's last changes sent to the store",
            0,
            Box::new(move || crate::files::last(&dir, sent_by)),
        );
        self.store_kept.take();
    }

    /// The site's databases told that they close by `until`: its own store, Voice's and the
    /// broker's.
    fn stores_closing(&self, until: Instant) {
        let own = crate::files::store_of(&self.dir);
        let voice = crate::files::voice_store_of(&self.dir.join("voice"));
        for s in [own, voice].into_iter().flatten() {
            s.closing(until, STORE_ANSWER_MOST);
        }
        if let Some(l) = &self.link {
            l.sm.broker().store_closing(until, STORE_ANSWER_MOST);
        } else if let Some(m) = self.api.as_ref().and_then(|p| p.state.mqtt.as_ref()) {
            m.broker().store_closing(until, STORE_ANSWER_MOST);
        }
    }
}

/// The most a stop waits for its parts (the link, Voice, the API with the cloud copy, the
/// events, the folder's last sync), together, whatever the database does: the link has 4 s,
/// a web connection 3 s and the cloud copy 5 s of their own in it.
pub const PARTS_MOST: Duration = Duration::from_secs(10);

/// The most a stop waits for one answer of a Postgres database (longer by a second for each
/// megabyte of a file sent); after one that didn't come that connection isn't asked again.
pub const STORE_ANSWER_MOST: Duration = Duration::from_secs(2);

/// A part of the stop that took this long or longer is named in the log.
const PART_SLOW: Duration = Duration::from_secs(1);

/// The least each part gets, the parts before it having used up [`PARTS_MOST`].
const PART_LEAST: Duration = Duration::from_millis(500);

/// How long before its part's time is over the folder's last sync begins no other file.
const LAST_SYNC_WORD: Duration = Duration::from_millis(200);

/// Runs `f` on a thread of its own and waits for its end until `until` ([`PART_LEAST`] at
/// least); whether it ended. One that didn't goes on by itself.
pub(super) fn done_by(until: Instant, f: Box<dyn FnOnce() + Send>) -> bool {
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let started = std::thread::Builder::new()
        .name("idn-sm-stop".into())
        .spawn(move || {
            // (Dropped as it ends, by a panic too: that ends the wait.)
            let _ended = tx;
            f();
        });
    // (No thread to be had: what `f` held was let go of with it, here.)
    if started.is_err() {
        return true;
    }
    let most = until
        .saturating_duration_since(Instant::now())
        .max(PART_LEAST);
    !matches!(
        rx.recv_timeout(most),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout)
    )
}

/// The most [`Handle::stop`] waits for its databases to close, together.
pub const STORE_CLOSE_MOST: Duration = Duration::from_secs(15);

/// Waits until the stopped Site Manager's database `file` can be opened again (every
/// part that held it has ended), until `until` at most. Said in the log when it took over
/// a second, with the process's threads then (their names say which part), after
/// `log_name` when there is one.
pub(super) fn wait_closed(file: &std::path::Path, until: Instant, log_name: Option<&str>) {
    let say = |msg: &str| crate::link::server::log_as(log_name, msg);
    let from = Instant::now();
    let mut said = false;
    loop {
        // (Opened only when it is there: a start that makes the file missing would leave a
        // new, empty store beside the site's keys.)
        match idn_store::snapshot::ensure_closed(file) {
            Err(e) if e.to_string().contains("already open") => {}
            // Free (or not there, or wrong in another way: the start says that).
            _ => break,
        }
        let waited = from.elapsed();
        if waited >= Duration::from_secs(1) && !said {
            said = true;
            say(&format!(
                "site manager: stopped, its database still held after 1 s; waiting (threads: {})",
                thread_names().join(", ")
            ));
        }
        if Instant::now() >= until {
            say(&format!(
                "site manager: its database still held {:.1} s after the stop; going on",
                waited.as_secs_f64()
            ));
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if said {
        say(&format!(
            "site manager: its database closed {:.1} s after the stop",
            from.elapsed().as_secs_f64()
        ));
    }
}

/// This process's threads' names (Linux; none elsewhere), sorted, each once with its count.
pub(super) fn thread_names() -> Vec<String> {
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
