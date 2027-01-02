//! IDN Voice in the Site Manager (idn-site-manager.md §SM.12, idn-voice.md §V.1): one
//! Voice per Site Manager, however it runs. Its HTTP API and WebSocket at `/voice` on the
//! HTTP port when the link component serves one (through a tunnel too), and over HTTPS on
//! a port of its own (`IDN_VOICE_HTTPS`, 29203) with a certificate of its own, for
//! handsets on the site's network (§V.13.2); over IDN's link (QUIC) on the site's door,
//! for handsets that change networks (§V.14), with the same certificate, HTTPS port or
//! none; a loopback port of plain HTTP for IEM
//! feeds. No web page (no UIs): the API only. Its users are the site's (§SM.3.1), its audit and MQTT the site's. Its
//! users also sign in with the site's access tokens for [`crate::tokens::VOICE_APP`]
//! (§SM.3.5), and the API tells phones where it is (`GET /api/v1/voice`, [`info`]).

use crate::link::server::{RecordingsLocation, RecordingsStore};
use crate::users::{Role, Users};
use axum::http::HeaderMap;
use idn_authority::Authority;
use idn_common::code::Refusal;
use idn_common::sync::LockOk as _;
use idn_voice::{DataDelivery, DataPushed, Host, LoginRefused, User, Voice, VoiceConfig};
use idn_web::{Logins, TrustedProxies};
use std::path::PathBuf;
use std::sync::{Arc, Weak};

mod elsewhere;
mod keep;
mod rec_store;
use idn_voice_server::asks;
#[cfg(test)]
use idn_voice_server::ports::bind_tcp;
use idn_voice_server::ports::{DoorAt, Ports};
use idn_voice_server::wire::FeaturesAsk;
use idn_voice_server::{FAILED, Here};
pub(crate) use idn_voice_server::{Off, not_running};
pub(crate) use keep::Kept;

/// One of Voice's sessions ([`Handle::voice_sessions`](crate::host::Handle::voice_sessions);
/// the napi binding's `VoiceSession`, held to its index.d.ts by `crate::dts`).
pub use idn_voice_server::asks::VoiceSession;
/// What is switched on for the site in IDN Voice, as `GET /api/voice` and the health tell it.
/// (The napi binding's `VoiceFeatures`, held to its index.d.ts by `crate::dts`.)
pub use idn_voice_server::here::Features as VoiceFeatures;

/// Told after every try at a start ([`idn_voice_server::Told`]).
pub(crate) type Told = idn_voice_server::Told<Running>;

/// Who a request's bearer token is (the API key, a named key or an access token): its
/// role and name.
pub(crate) type Caller = Arc<dyn Fn(&HeaderMap) -> Option<(Role, String)> + Send + Sync>;

/// Into the site's audit: (who, action, detail).
pub(crate) type Audit = Arc<dyn Fn(&str, &str, serde_json::Value) + Send + Sync>;

/// What Voice takes from the Site Manager it runs in. (Cloned for each try at a start.)
#[derive(Clone)]
pub(crate) struct Parts {
    /// The Site Manager's folder: the site's users and password; Voice's own in `voice/`.
    pub dir: PathBuf,
    /// The site's users and roles.
    pub users: Arc<Users>,
    /// The site authority: its CA checks the access tokens phones sign in with
    /// ([`Host::site_token`]), whether or not the link component runs.
    pub authority: Authority,
    /// The Site Manager's login limits (Voice's sign-ins count in them).
    pub logins: Arc<Logins>,
    /// The site's broker (`idn/site/voice/…`).
    pub broker: Option<idn_mqtt::Broker>,
    /// Voice's publications handed to the link component's event stream too, as live
    /// notices (an application's endpoint has no broker it reads); `None`: the broker
    /// alone.
    pub notices: Option<Notices>,
    /// The program app data goes to and comes from (the link component's event stream);
    /// `None`: nobody listens.
    pub data: Option<Arc<dyn idn_voice::data::DataHost>>,
    /// Where the site's store is kept: Voice's beside it (`voice/voice.redb`, or the
    /// schema `SCHEMA__voice`, idn-store.md §ST.8).
    pub backend: Option<idn_store::Backend>,
    /// A request's caller by its bearer token (the link component's API: the API key,
    /// named keys, access tokens).
    pub caller: Option<Caller>,
    /// The Site Manager API's sessions (its cookie, sent to Voice's port too: same host).
    pub sessions: Option<std::sync::Weak<crate::State>>,
    /// The site's audit.
    pub audit: Audit,
    /// Proxies whose `X-Forwarded-Proto` is believed (the HTTP port's tunnel).
    pub trust: Arc<TrustedProxies>,
    /// The Site Manager API's port, when it serves one: Voice's HTTPS takes the next one
    /// unless `IDN_VOICE_HTTPS` says otherwise (29203 beside the default 29202).
    pub api_port: Option<u16>,
    /// Voice's HTTPS address given by the caller instead: `Some(None)` none, `Some(Some(a))`
    /// that one; `None`: as above.
    pub https: Option<Option<std::net::SocketAddr>>,
    /// The site's door (idn-nat.md §NAT.6), where Voice's link is served (§V.14), with
    /// or without the HTTPS port; `None`: no QUIC for handsets (they use the WebSocket).
    pub door: Option<Arc<idn_nat::door::Door>>,
    /// On a door several sites share, the site's name there
    /// ([`SiteManager::door_site_name`](crate::link::server::SiteManager::door_site_name)):
    /// Voice takes only the connections that name it. `None`: the door is the site's own.
    pub door_site: Option<String>,
    /// Where the door is reached from outside now (`host:port` as forwarded: the public
    /// QUIC addresses and the router's mapping, as machines are offered them); among the
    /// link's addresses handsets are told. `None`: none.
    pub door_addrs: Option<PublicUrls>,
    /// The site's public addresses now, as machines are given them (the link
    /// component's: `IDN_PUBLIC_URLS` or the API's, and its tunnel's); handsets are told
    /// Voice's at each ([`voice_urls`]). `None`: no link component, none.
    pub public_urls: Option<PublicUrls>,
    /// The name its log lines start with (`[name] …`), when several Site Managers run in
    /// one process; `None`: no prefix. Voice's own lines take it too
    /// ([`VoiceConfig::log_name`]).
    pub log_name: Option<String>,
    /// The Node's endpoint for the programs of its channels ([`VoiceConfig::node`]).
    pub node: Option<String>,
    /// Where its recordings are kept ([`crate::link::server::VoiceRecordings`]).
    pub recordings: RecordingsStore,
    /// What it is started with: voice, messaging or both (neither: it isn't run).
    pub options: idn_voice::model::StartOptions,
    /// How transcripts of them are made ([`idn_voice_server::VoiceTranscripts`]).
    pub transcripts: idn_voice_server::VoiceTranscripts,
    /// The site's event log, for what of Voice doesn't run ([`FAILED`]).
    pub journal: Option<crate::journal::Journal>,
}

/// The site's public addresses now (`wss://hub.example.com/idn/link`, …).
pub(crate) type PublicUrls = Arc<dyn Fn() -> Vec<String> + Send + Sync>;

/// Where Voice's publications go beside the broker: (its topic under `idn/site/voice/`,
/// the body). Never waits.
pub(crate) type Notices = Arc<dyn Fn(&str, &serde_json::Value) + Send + Sync>;

/// Voice's view of the Site Manager. (The API's state only weakly: Voice's tasks never
/// hold it up, or the last of it could go on Voice's own threads as Voice shut down.)
struct SiteHost(Parts, std::sync::Mutex<Remembered>);

/// What [`SiteHost`] last read, given while it can't be read: a moment's failure ends
/// nobody's login or session.
#[derive(Default)]
struct Remembered {
    /// Tokens a sign-in was last answered for, with who.
    tokens: std::collections::HashMap<String, User>,
    /// The site's users as last listed.
    users: Option<Vec<(String, Role)>>,
    /// Each name's password stamp as last read.
    stamps: std::collections::HashMap<String, u64>,
}

fn user(name: &str, role: Role) -> User {
    User::with_role(name, role.as_str(), role == Role::Admin)
}

impl SiteHost {
    /// The site password's hash read now, its stamp kept.
    fn site_hash(&self) -> std::io::Result<Option<String>> {
        let hash = crate::read_site_password_hash(&self.0.dir)?;
        self.keep_stamp(crate::users::ADMIN, hash.as_deref());
        Ok(hash)
    }

    /// The stamp of `name`'s password hash as just read, kept (none: forgotten).
    fn keep_stamp(&self, name: &str, hash: Option<&str>) -> Option<u64> {
        let stamp = hash.map(|h| idn_voice::password_stamp(h.as_bytes()));
        let mut kept = self.1.lock_ok();
        match stamp {
            Some(s) => kept.stamps.insert(name.to_owned(), s),
            None => kept.stamps.remove(name),
        };
        stamp
    }

    /// The site's users; as last listed while they can't be read.
    fn listed(&self) -> Vec<(String, Role)> {
        match self.0.users.try_list() {
            Ok(list) => {
                self.1.lock_ok().users = Some(list.clone());
                list
            }
            Err(_) => self.1.lock_ok().users.clone().unwrap_or_default(),
        }
    }

    fn caller(&self, h: &HeaderMap) -> Option<(Role, String)> {
        self.0.caller.as_ref().and_then(|c| c(h))
    }
}

/// Who an access token for Voice ([`crate::tokens::VOICE_APP`], any machine) signed by
/// `a`'s CA signs in, with the role [`crate::tokens::verify_site_token`] gives it (the one
/// rule the API's tokens follow too): a site user their role now, at most the token's;
/// any other name a host issued it for (a PC's, a phone's) a viewer for `read`, an
/// operator for `control`, never an administrator. A named key signs nobody in.
///
/// `Ok(None)`: not such a token, or a named key's (no person). `Err`: the users couldn't
/// be read, so nobody can tell now.
fn token_user(a: &Authority, users: &Users, tok: &str) -> Result<Option<User>, ()> {
    match crate::tokens::verify_site_token(a, users, tok, crate::tokens::VOICE_APP) {
        Ok(t) if t.key || t.sub.starts_with("key:") => Ok(None),
        Ok(t) => Ok(Some(user(&t.claims.sub, t.role))),
        Err(crate::tokens::Refused::Token(_)) => Ok(None),
        Err(crate::tokens::Refused::Unreadable(_)) => Err(()),
    }
}

/// Whether `tok` is a token that signs someone in to Voice now ([`token_user`]): what
/// lets a phone holding only its `app:voice` token ask where Voice is (`GET /api/v1/voice`,
/// `GET /api/voice`). The users unreadable: no.
pub(crate) fn voice_token_ok(a: &Authority, users: &Users, tok: &str) -> bool {
    matches!(token_user(a, users, tok), Ok(Some(_)))
}

/// The most [`Remembered::tokens`]: they are kept so a moment the users can't be read
/// doesn't end every phone's session (the re-check asks again within seconds).
const TOKENS_KEPT: usize = 4096;

impl Host for SiteHost {
    /// The addresses machines are given now (the tunnel's included), as Voice's
    /// (`wss://hub.example.com/idn/link` → `https://hub.example.com/voice`).
    fn public_urls(&self) -> Vec<String> {
        self.0
            .public_urls
            .as_ref()
            .map(|f| voice_urls(&f().join(",")))
            .unwrap_or_default()
    }

    /// Where the site's door is reached from outside now, as machines are offered it.
    fn link_addrs(&self) -> Vec<String> {
        self.0.door_addrs.as_ref().map(|f| f()).unwrap_or_default()
    }

    fn session_user(&self, h: &HeaderMap) -> Option<User> {
        // A program (the API key, a named key) or a person with an access token.
        if let Some((role, name)) = self.caller(h) {
            // A person's access token signs in only as one for Voice ([`Host::site_token`],
            // re-checked while the session lasts), never as one for the API.
            let person_token = idn_web::bearer(h)
                .is_some_and(|t| t.starts_with(idn_open_protocol::trust::token::PREFIX))
                && !name.starts_with("key:");
            if person_token {
                return None;
            }
            return Some(user(&name, role));
        }
        // The Site Manager API's session.
        let state = self.0.sessions.as_ref()?.upgrade()?;
        let id = idn_web::cookie(h, idn_web::guard::SITE.session())?;
        let name = state.sessions.user(Some(id))?;
        let role = self.0.users.role(&name)?;
        Some(user(&name, role))
    }

    fn still_signed_in(&self, h: &HeaderMap) -> bool {
        // (A person's own caller, no program: as it is asked at each request. The Site
        // Manager's session by itself, not the user's role: the users may be unreadable for
        // a moment.)
        let id = idn_web::cookie(h, idn_web::guard::SITE.session());
        let session = self.0.sessions.as_ref().and_then(|s| s.upgrade());
        session.is_some_and(|s| s.sessions.user(id).is_some()) || self.caller(h).is_some()
    }

    fn site_token(&self, token: &str) -> Option<User> {
        let found = token_user(&self.0.authority, &self.0.users, token);
        let mut kept = self.1.lock_ok();
        match found {
            Ok(Some(u)) => {
                if kept.tokens.len() >= TOKENS_KEPT && !kept.tokens.contains_key(token) {
                    kept.tokens.clear();
                }
                kept.tokens.insert(token.to_owned(), u.clone());
                Some(u)
            }
            Ok(None) => {
                kept.tokens.remove(token);
                None
            }
            // As last answered (a token never answered: not now).
            Err(()) => kept.tokens.get(token).cloned(),
        }
    }

    fn login(
        &self,
        name: &str,
        password: &str,
        from: std::net::IpAddr,
    ) -> Result<User, LoginRefused> {
        let name = name.trim();
        let shown = if name.is_empty() {
            crate::users::ADMIN
        } else {
            name
        };
        // The Site Manager's limits (per address and per name): a guess through Voice
        // counts as one through the API does. Its turn is Voice's, so it never waits here
        // for the API's tries (they could hold all of Voice's turns): `Busy` instead. (So
        // is a check that fails to run; taken back here and in Voice's own count.)
        let (n, r) = self.0.logins.check_as(from, shown, || {
            idn_web::limits::caught(|| {
                self.0
                    .users
                    .check_login(name, password, || self.site_hash())
            })
        })?;
        Ok(user(&n, r))
    }

    fn users(&self) -> Vec<User> {
        idn_voice::site_users(self.listed(), Role::Admin, user)
    }

    fn audit(&self, who: &str, action: &str, detail: serde_json::Value) {
        (self.0.audit)(who, action, detail);
    }

    fn trusted_proxy(&self, peer: std::net::IpAddr) -> bool {
        self.0.trust.trusts(peer)
    }

    fn is_program(&self, h: &HeaderMap) -> bool {
        // The API key's user (`key:link`) and a named key's (`key:ID`) are no site accounts:
        // their sessions aren't signed out for missing from the users.
        self.caller(h)
            .is_some_and(|(_, n)| self.0.users.role(&n).is_none())
    }

    fn password_stamp(&self, name: &str) -> Option<u64> {
        // The built-in administrator's is the site password; anyone else's their own hash.
        let admin = name == crate::users::ADMIN;
        // (Asked at each sign-in: the users are listed from the first one on, so a later
        // moment they can't be read has a list to give.)
        if !admin && self.1.lock_ok().users.is_none() {
            self.listed();
        }
        let hash = if admin {
            self.site_hash()
        } else {
            self.0.users.password_hash(name)
        };
        match hash {
            Ok(h) => self.keep_stamp(name, h.as_deref()),
            // As last read.
            Err(_) => self.1.lock_ok().stamps.get(name).copied(),
        }
    }

    fn publish(&self, topic: &str, body: &serde_json::Value, retain: bool) {
        if let Some(b) = &self.0.broker {
            let msg = idn_mqtt::Msg::new(
                &idn_mqtt::topic::site_voice(topic),
                body.to_string().into_bytes(),
                1,
                retain,
            );
            let _ = b.publish(&msg);
        }
        if let Some(n) = &self.0.notices {
            n(topic, body);
        }
    }
}

/// The site's Voice as this Site Manager has it. Stops when dropped.
pub(crate) enum Running {
    /// It runs in this process.
    Here(Box<idn_voice_server::Running>),
    /// It runs in a program of its own, which asks this Site Manager ([`elsewhere`]).
    Elsewhere(Arc<elsewhere::Elsewhere>),
}

/// The Voice of this Site Manager, asked by its program: the one that runs in this process,
/// or the Voice server's ([`elsewhere`]).
pub(crate) enum Asked {
    Here(Voice),
    Elsewhere(Arc<elsewhere::Elsewhere>),
}

/// The site's switches of Voice changed, one not given left as it is; what is on now
/// ([`idn_voice_server::asks::set_features`]). `not_running` without a Voice, `not_reached`
/// when it is a Voice server's that doesn't answer now (these below too). On a thread that
/// may wait.
pub(crate) fn set_features(
    v: Option<Asked>,
    voice: Option<bool>,
    messaging: Option<bool>,
    data: Option<bool>,
    by: &str,
) -> Result<VoiceFeatures, Refusal> {
    let mut ask = FeaturesAsk {
        started_with: None,
        voice,
        messaging,
        data,
        by: by.to_owned(),
    };
    match v.ok_or_else(not_running)? {
        Asked::Here(v) => asks::set_features(v, &ask),
        Asked::Elsewhere(e) => {
            ask.started_with = Some(e.options());
            e.server(elsewhere::WAITS).features(&ask)
        }
    }
}

/// Pages of `origins` may use Voice from now on, in place of those it listed until now
/// ([`asks::set_origins`]): until Voice stops, as its next start takes the options'
/// (`IDN_VOICE_ORIGINS`); a Voice server's, until this Site Manager is started again.
pub(crate) fn set_origins(v: Option<Asked>, origins: &[String], by: &str) -> Result<(), Refusal> {
    match v.ok_or_else(not_running)? {
        Asked::Here(v) => asks::set_origins(&v, origins, by),
        Asked::Elsewhere(e) => e.set_origins(origins, by),
    }
}

/// App data pushed by Voice ([`Voice::send_data`]).
pub(crate) fn send_data(
    v: Option<Asked>,
    keys: &[String],
    topic: &str,
    payload: &str,
) -> Result<DataPushed, Refusal> {
    match v.ok_or_else(not_running)? {
        Asked::Here(v) => v.send_data(keys, topic, payload),
        Asked::Elsewhere(e) => e.server(elsewhere::AT_ONCE).push(keys, topic, payload),
    }
}

/// What became of push `push` ([`asks::data_state`]).
pub(crate) fn data_state(v: Option<Asked>, push: u64) -> Result<Vec<DataDelivery>, Refusal> {
    match v.ok_or_else(not_running)? {
        Asked::Here(v) => asks::data_state(&v, push),
        Asked::Elsewhere(e) => e.server(elsewhere::AT_ONCE).data_state(push),
    }
}

/// Voice's sessions.
pub(crate) fn sessions(v: Option<Asked>) -> Result<Vec<VoiceSession>, Refusal> {
    match v.ok_or_else(not_running)? {
        Asked::Here(v) => Ok(asks::sessions(&v)),
        Asked::Elsewhere(e) => e.server(elsewhere::AT_ONCE).sessions(),
    }
}

impl Running {
    /// Its HTTPS port, when it serves one now (elsewhere: not this program's).
    pub(crate) fn port(&self) -> Option<u16> {
        match self {
            Running::Here(r) => r.port(),
            Running::Elsewhere(_) => None,
        }
    }

    /// Why it has no HTTPS port, or isn't on the link, though asked to; `None`: nothing is
    /// wrong now.
    pub(crate) fn error(&self) -> Option<String> {
        match self {
            Running::Here(r) => r.error(),
            Running::Elsewhere(_) => None,
        }
    }

    /// The Voice itself; `None`: it runs in a program of its own.
    #[cfg(test)]
    pub(crate) fn voice(&self) -> Option<Voice> {
        match self {
            Running::Here(r) => r.voice.clone(),
            Running::Elsewhere(_) => None,
        }
    }

    /// Whom its program asks.
    pub(crate) fn asked(&self) -> Option<Asked> {
        match self {
            Running::Here(r) => r.voice.clone().map(Asked::Here),
            Running::Elsewhere(e) => Some(Asked::Elsewhere(e.clone())),
        }
    }

    /// What tells when its store has closed, for one this program has open.
    pub(crate) fn store(&self) -> Option<idn_store::Probe> {
        match self {
            Running::Here(r) => r.store.clone(),
            Running::Elsewhere(_) => None,
        }
    }

    /// Where it is, for the API's `GET /api/v1/voice` ([`info`]); not keeping it running.
    pub(crate) fn found(&self) -> Option<Found> {
        match self {
            Running::Here(r) => {
                let v = r.voice.as_ref()?;
                Some(Found {
                    hub: Arc::downgrade(&v.hub),
                    ports: r.ports.clone(),
                    urls: v.cfg.urls.clone(),
                    elsewhere: None,
                })
            }
            Running::Elsewhere(e) => Some(Found {
                hub: Weak::new(),
                ports: Default::default(),
                urls: Vec::new(),
                elsewhere: Some(Arc::downgrade(e)),
            }),
        }
    }
}

impl idn_voice_server::Runs for Running {
    fn routes(&self) -> Option<axum::Router> {
        match self {
            Running::Here(r) => r.router(),
            // (Passed on to the Voice server.)
            Running::Elsewhere(e) => Some(e.routes()),
        }
    }
}

/// Where Voice is, as the API tells phones ([`info`]): its hub held weakly (Voice stopped,
/// it reads as off).
#[derive(Clone)]
pub(crate) struct Found {
    hub: Weak<idn_voice::hub::Hub>,
    /// Its HTTPS port and that certificate's SHA-256, while it serves one.
    ports: Arc<Ports>,
    /// Its configured addresses (`IDN_VOICE_URLS`: `https://hub.example.com/voice`); the
    /// site's public ones are asked of the Site Manager each time (`Host::public_urls`).
    urls: Vec<String>,
    /// Voice in a program of its own: what that one says of itself, the fields above empty.
    elsewhere: Option<Weak<elsewhere::Elsewhere>>,
}

/// Where a Voice is now ([`Found::place`]).
struct Place {
    /// `None`: in a program of its own, which never said.
    here: Option<Here>,
    /// Its addresses at the site's public ones.
    public: Vec<String>,
    elsewhere: bool,
}

impl Found {
    /// Where it is now; `None`: Voice stopped.
    fn place(&self) -> Option<Place> {
        if let Some(e) = &self.elsewhere {
            let e = e.upgrade()?;
            return Some(Place {
                here: e.here(),
                public: e.public_urls(),
                elsewhere: true,
            });
        }
        let hub = self.hub.upgrade()?;
        Some(Place {
            here: Some(Here::of(&hub, self.ports.https(), &self.urls)),
            public: hub.host.public_urls(),
            elsewhere: false,
        })
    }

    /// The Voice server it is at, while this Site Manager answers it.
    fn server(&self) -> Option<Arc<elsewhere::Elsewhere>> {
        self.elsewhere.as_ref()?.upgrade()
    }

    /// What is wrong with it or the way to it now, as the health says it ([`trouble`]).
    pub(crate) fn trouble(&self) -> Option<&'static str> {
        if let Some(e) = self.server() {
            return e.trouble();
        }
        // (Stopped: nothing is asked of it.)
        self.hub.upgrade().and_then(|_| self.ports.trouble())
    }

    /// When a Voice server's Voice that couldn't start is tried again (Unix ms).
    pub(crate) fn retry_at_ms(&self) -> Option<u64> {
        self.server()?.retry_at_ms()
    }

    /// Whether the Voice server is heard; `None`: Voice runs in this process.
    pub(crate) fn elsewhere_health(&self) -> Option<crate::link::server::sidecar::VoiceElsewhere> {
        Some(self.server()?.health())
    }

    /// The site's limits of app data now: how long a request waits for its answer, and the
    /// answer's largest payload. `not_running`: Voice stopped; `not_reached`: its server
    /// doesn't answer.
    pub(crate) fn data_limits(&self) -> Result<(std::time::Duration, usize), Refusal> {
        if self.elsewhere.is_some() {
            return self.server().ok_or_else(not_running)?.data_limits();
        }
        let s = self.hub.upgrade().ok_or_else(not_running)?.settings();
        let within = std::time::Duration::from_secs(s.data_timeout_s.into());
        Ok((within, s.data_max_bytes as usize))
    }

    /// Site user `name` was removed, or is about to be made: nothing of an earlier one of
    /// that name is kept ([`idn_voice::hub::Hub::forget_user`]). `false`: Voice stopped,
    /// nothing was done (it is owed: [`owe_forget`]). On a thread that may wait.
    pub(crate) fn forget_user(&self, name: &str) -> std::io::Result<bool> {
        match self.hub.upgrade() {
            Some(h) => h.forget_user(name).map(|()| true),
            None => Ok(false),
        }
    }

    /// Where its recordings are kept and how sending them is going; `None`: Voice
    /// stopped.
    pub(crate) fn recordings(&self) -> Option<idn_voice::ClipStatus> {
        if let Some(e) = self.server() {
            return e.voice_health().map(|_| idn_voice::ClipStatus {
                // (A Voice server keeps them on this machine.)
                store: "database",
                waiting: 0,
                waiting_bytes: 0,
                last_error: None,
                uploaded: 0,
                delete_failed: 0,
                delete_waiting: 0,
            });
        }
        self.hub.upgrade().map(|h| h.recordings_status())
    }

    /// Voice's hub, when it sends its recordings to a storage location; `None`: it keeps
    /// them, or is stopped.
    fn sending(&self) -> Option<Arc<idn_voice::hub::Hub>> {
        let hub = self.hub.upgrade()?;
        (!matches!(hub.recordings_status().store, "database" | "folder")).then_some(hub)
    }

    /// The files in its recordings' folder that wait to be sent to a storage location, by
    /// their recordings' numbers.
    pub(crate) fn waiting_to_be_sent(&self) -> Vec<u64> {
        self.sending()
            .and_then(|hub| hub.store.clip_uploads().ok())
            .unwrap_or_default()
    }

    /// Whether its recordings' folder holds, or will, recordings that stay there: all, when
    /// it sends them nowhere; else those from before it did, and files with no entry set
    /// aside. `true` too when that can't be told.
    pub(crate) fn keeps_recordings(&self) -> bool {
        let Some(hub) = self.sending() else {
            return true;
        };
        if hub.set_aside().files > 0 {
            return true;
        }
        let files = idn_voice::record::files(&hub.dir);
        let Ok(waiting) = hub.store.clip_uploads() else {
            return true;
        };
        let waiting: std::collections::HashSet<u64> = waiting.into_iter().collect();
        files
            .into_iter()
            .filter(|(id, _)| !waiting.contains(id))
            .any(|(id, _)| match hub.store.transmission(id) {
                // (Ended since the marks were read, it is marked now: its entry and its
                // mark are written together.)
                Ok(Some(t)) => {
                    t.object.is_none() && !hub.store.clip_uploads().is_ok_and(|w| w.contains(&id))
                }
                // Being recorded, or removed since.
                Ok(None) => false,
                Err(_) => true,
            })
    }

    /// How it keeps its messages, entries and settings; `None`: Voice stopped, or its server
    /// isn't heard.
    pub(crate) fn health(&self) -> Option<crate::link::server::sidecar::VoiceHealth> {
        if let Some(e) = self.server() {
            return e.voice_health();
        }
        let hub = self.hub.upgrade()?;
        Some(crate::link::server::sidecar::VoiceHealth::now(&hub))
    }
}

/// `GET /api/v1/voice`, `GET /api/voice` (§SM.12): where phones find Voice, for a request
/// that reached the Site Manager by `host` (its `Host` header; the machine's name when none
/// or unusable) and, on the link component's HTTP port where Voice is at `/voice`, by
/// origin `reached` (`https://hub.example.com`, [`reached_origin`]).
/// `{"enabled": true, "urls": [base addresses], "https", "cert_sha256", "link": {port,
/// addrs, cert_sha256}, "features": {voice, messaging, data}, "latency", "talkback": [channel
/// names]}`: `features` what is on for the site, `urls` the address it
/// came by first (`reached` + `/voice`, only when that is HTTPS or loopback: a phone
/// sends its token to the first address, and plain HTTP on the network would carry it in
/// the clear; else Voice's HTTPS port at `host`), then the configured ones, as handset
/// enrolment gives them (`https` and `link` only where served); `{"enabled": false}`
/// when Voice isn't running. With Voice in a program of its own ([`elsewhere`]) it is where
/// that one last said it is, with `"elsewhere": true` and `local` (where programs on this
/// machine reach it), `{"enabled": false, "elsewhere": true}` before it ever said so; the
/// address the request came by is in it too, as what comes there is passed on.
pub(crate) fn info(
    found: Option<&Found>,
    host: Option<&str>,
    reached: Option<&str>,
) -> serde_json::Value {
    use serde_json::json;
    let Some(at) = found.and_then(Found::place) else {
        return json!({"enabled": false});
    };
    let Some(here) = at.here else {
        return json!({"enabled": false, "elsewhere": true});
    };
    let named = request_host(host);
    let machine = || idn_open_protocol::discovery::hostname().to_lowercase();
    let host = named.clone().unwrap_or_else(machine);
    let mut out = json!({"enabled": true});
    if at.elsewhere {
        out["elsewhere"] = json!(true);
        if let Some(local) = &here.local {
            out["local"] = json!(local);
        }
    }
    let mut urls: Vec<String> = Vec::new();
    if let Some(r) = reached.filter(|r| safe_origin(r)) {
        urls.push(format!("{}/voice", r.trim_end_matches('/')));
    }
    if let Some(https) = &here.https {
        let origin = format!("https://{}", with_port(&host, https.port));
        urls.push(format!("{origin}/voice"));
        out["https"] = json!(origin);
        if let Some(c) = &https.cert_sha256 {
            out["cert_sha256"] = json!(c);
        }
    }
    // (The configured ones, then the site's public ones now: a tunnel's included.)
    for u in here.urls.into_iter().chain(at.public) {
        if !urls.contains(&u) {
            urls.push(u);
        }
    }
    out["urls"] = json!(urls);
    if let Some(link) = &here.link {
        // The host the phone reached the Site Manager by first, then the offer's (the
        // configured hosts', the door's outside addresses): each host as the door is
        // reached from outside where that names it, else at the door's port. No host
        // named (asked in process): the machine's name last.
        let first = named.as_deref().map(|h| with_port(h, link.port));
        let last = named.is_none().then(|| with_port(&host, link.port));
        let hosts = first
            .iter()
            .chain(&link.addrs)
            .chain(&last)
            .map(String::as_str);
        let addrs = idn_voice::link::addrs_outside(link.port, hosts, &link.outside);
        out["link"] = json!({"port": link.port, "addrs": addrs,
            "cert_sha256": link.cert_sha256});
        // The TLS server name to send there: the site's name, which picks this site's
        // Voice on a door several sites share.
        if let Some(name) = &link.server_name {
            out["link"]["server_name"] = json!(name);
        }
    }
    out["features"] = json!(here.features);
    out["latency"] = json!(here.latency);
    out["talkback"] = json!(here.talkback);
    out
}

/// The host part of a request's `Host` header, if it can be dialled: a DNS name (letters,
/// digits, `.`, `-`, `_`; no `:`) of at most 253 characters, an IPv4 address, or an IPv6
/// address that isn't link-local (`fe80::/10`: useless without the zone a `Host` header
/// never carries). Lower case.
fn request_host(h: Option<&str>) -> Option<String> {
    let (host, _) = idn_common::net::split_host(h?);
    if let Ok(ip) = host.parse::<std::net::Ipv6Addr>() {
        let link_local = ip.segments()[0] & 0xffc0 == 0xfe80;
        return (!link_local).then(|| ip.to_string());
    }
    if let Ok(ip) = host.parse::<std::net::Ipv4Addr>() {
        return Some(ip.to_string());
    }
    let ok = !host.is_empty()
        && host.len() <= 253
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
    ok.then(|| host.to_ascii_lowercase())
}

/// The origin a request reached the link component's HTTP port by (`https://NAME[:PORT]`,
/// `http://…`): its `Host` (or HTTP/2 `:authority`), `https` whether it came by HTTPS
/// (its own TLS, or a trusted proxy saying so). `None` when the host can't be dialled
/// ([`request_host`]).
pub(crate) fn reached_origin(host: Option<&str>, https: bool) -> Option<String> {
    let given = host?;
    let name = request_host(Some(given))?;
    let (_, port) = idn_common::net::split_host(given);
    let scheme = if https { "https" } else { "http" };
    Some(match port {
        Some(p) => format!("{scheme}://{}", with_port(&name, p)),
        None if name.contains(':') => format!("{scheme}://[{name}]"),
        None => format!("{scheme}://{name}"),
    })
}

/// Whether a credential may be sent to `origin` ([`reached_origin`]'s): `https://…`, or
/// `http://` to a loopback address (`localhost`, `127.0.0.0/8`, `::1`) that never leaves
/// the machine.
fn safe_origin(origin: &str) -> bool {
    if origin.starts_with("https://") {
        return true;
    }
    let Some(rest) = origin.strip_prefix("http://") else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or("");
    let (host, _) = idn_common::net::split_host(authority);
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// `host:port`, an IPv6 address bracketed.
fn with_port(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// What is wrong with a Voice that was asked for, as the health says it: no text of an
/// error, which may name the database (the log has it, and [`crate::host::Handle::voice_error`]).
pub(crate) mod trouble {
    /// It couldn't start ([`super::Off`] says when it is tried again).
    pub(crate) use idn_voice_server::keep::NOT_STARTED;
    /// It runs, without the HTTPS port asked for, or without IDN's link though the site has
    /// its door: [`Ports::trouble`](super::Ports::trouble)'s own.
    pub(crate) use idn_voice_server::ports::{NO_HTTPS, NO_LINK};
}

/// The file in the Site Manager's folder that names the site users Voice has still to
/// forget: those removed, or made anew, while it didn't run (a name a line).
const FORGET_OWED: &str = "voice-forget";

/// One writer of [`FORGET_OWED`] at a time.
static FORGET_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The names in [`FORGET_OWED`]; none where there is no such file.
fn forgets_owed(dir: &std::path::Path) -> std::io::Result<Vec<String>> {
    match std::fs::read_to_string(dir.join(FORGET_OWED)) {
        Ok(t) => Ok(t
            .lines()
            .filter(|l| !l.is_empty())
            .map(str::to_owned)
            .collect()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

fn forgets_kept(dir: &std::path::Path, names: &[String]) -> std::io::Result<()> {
    let path = dir.join(FORGET_OWED);
    if names.is_empty() {
        return match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    }
    idn_common::fsutil::write_private(&path, (names.join("\n") + "\n").as_bytes())
}

/// Site user `name` was removed, or is made anew, while Voice doesn't run: what Voice
/// keeps under the name is forgotten at its next start, before anyone reaches it
/// ([`pay_forgets`]). (Whoever was given the name next read the direct messages of the
/// user removed.)
pub(crate) fn owe_forget(dir: &std::path::Path, name: &str) -> std::io::Result<()> {
    let _g = FORGET_LOCK.lock_ok();
    let mut names = forgets_owed(dir)?;
    if names.iter().any(|n| n == name) {
        return Ok(());
    }
    names.push(name.to_owned());
    forgets_kept(dir, &names)
}

/// Voice forgot `name` itself: no longer owed. (Left owed, a later start took what a new
/// user of the name had said since.)
pub(crate) fn forget_done(dir: &std::path::Path, name: &str) -> std::io::Result<()> {
    let _g = FORGET_LOCK.lock_ok();
    let mut names = forgets_owed(dir)?;
    let had = names.len();
    names.retain(|n| n != name);
    if names.len() == had {
        return Ok(());
    }
    forgets_kept(dir, &names)
}

/// At a start of Voice, before anyone reaches it: every name owed ([`owe_forget`])
/// forgotten. An error (the list or the store can't be read or written): this start fails
/// and is tried again, since Voice would show a new user what a removed one of the name
/// kept.
fn pay_forgets(dir: &std::path::Path, hub: &idn_voice::hub::Hub) -> std::io::Result<()> {
    let _g = FORGET_LOCK.lock_ok();
    let names = forgets_owed(dir)?;
    for (i, name) in names.iter().enumerate() {
        if let Err(e) = hub.forget_user(name) {
            forgets_kept(dir, &names[i..])?;
            return Err(std::io::Error::other(format!(
                "what Voice kept of removed user {name} can't be removed now: {e}"
            )));
        }
    }
    forgets_kept(dir, &[])
}

/// The name handsets send to Voice's QUIC: the site's (idn-link.md §L.4.1), told on a door of
/// its own too.
fn link_name(a: &Authority) -> Option<String> {
    idn_link::tls::site_name_of(&a.ca_der()).ok()
}

/// Voice's own lines, as the Site Manager `name`'s.
fn say_as(name: Option<String>) -> idn_voice_server::Say {
    Arc::new(move |msg: &str| {
        crate::link::server::log_as(name.as_deref(), &format!("site manager: {msg}"));
    })
}

/// What of Voice doesn't run, into the site's event log.
fn events_to(journal: Option<crate::journal::Journal>) -> idn_voice_server::Events {
    Arc::new(move |level: &str, text: &str, fields: serde_json::Value| {
        if let Some(j) = &journal {
            j.emit(FAILED, level, text, fields);
        }
    })
}

/// One try at starting Voice in this process ([`Kept`] makes them).
fn start_inner(mut parts: Parts) -> std::io::Result<Running> {
    // (Taken: held by the link alone, never by Voice's host, so a stopped Voice keeps no
    // door open.)
    let door = parts.door.take();
    let data = parts.data.take();
    let options = parts.options;
    let say = say_as(parts.log_name.clone());
    // (Taken too: it holds the site's store, which a stopped Voice's host keeps nothing of.)
    let events = events_to(parts.journal.take());
    // On a door of its own the site's name is told; on a shared door it is the one Voice's
    // connections are picked by.
    let link_name = match parts.door_site.take() {
        Some(site) => idn_voice::LinkName::Routed(site),
        None => {
            link_name(&parts.authority).map_or(idn_voice::LinkName::None, idn_voice::LinkName::Told)
        }
    };
    // (Handsets (§V.13) are told the site's public addresses too, as Voice's, asked of
    // the Site Manager each time: `SiteHost::public_urls`.)
    let https = match parts.https {
        Some(given) => given,
        // (A setting that is wrong: trying again won't help.)
        None => crate::config::voice_https(parts.api_port)
            .map_err(|e| idn_common::err::invalid_input(e.to_string()))?,
    };
    let mut cfg = VoiceConfig::new(parts.dir.join("voice"));
    cfg.log_name = parts.log_name.clone();
    cfg.node = parts.node.clone();
    // Where its recordings go (a location is opened at the first one sent: one that can't be
    // reached holds up no start).
    cfg.recordings = recordings(
        &parts.recordings,
        &parts.authority.ca_fingerprint(),
        &parts.dir,
    );
    cfg.places = Some(recording_places(&parts.dir));
    let mut hooks = Starts {
        dir: parts.dir.clone(),
        sends: parts.recordings.location().is_some(),
        transcripts: parts.transcripts.clone(),
        say: say.clone(),
    };
    let how = idn_voice_server::Start {
        cfg,
        backend: parts.backend.clone(),
        host: Arc::new(SiteHost(parts, Default::default())),
        https,
        door: door.map(DoorAt::Given),
        link_name,
        local: std::net::TcpListener::bind(("127.0.0.1", 0))?,
        data,
        options,
        say,
        events,
    };
    let running = idn_voice_server::start(how, &mut hooks)?;
    Ok(Running::Here(Box::new(running)))
}

/// What the Site Manager does itself while Voice starts in its process.
struct Starts {
    /// The Site Manager's folder.
    dir: PathBuf,
    /// Recordings are sent to a storage location.
    sends: bool,
    transcripts: idn_voice_server::VoiceTranscripts,
    say: idn_voice_server::Say,
}

impl idn_voice_server::Hooks for Starts {
    /// Kept for the site's backups (a consistent copy of the open file, §SM.8).
    fn store(&mut self, kv: &idn_store::Store) -> Option<Box<dyn std::any::Any + Send>> {
        let kept = crate::files::keep_voice_store(&self.dir.join("voice"), kv);
        Some(Box::new(kept))
    }

    fn ready(&mut self, v: &Voice) -> std::io::Result<()> {
        // The users removed while it didn't run.
        pay_forgets(&self.dir, &v.hub)?;
        #[cfg(feature = "transcripts")]
        match idn_voice_server::transcripts::transcriber(&self.transcripts, &self.dir) {
            Ok(t) => v.set_transcriber(Some(t)),
            Err(e) => (self.say)(&format!("Voice's transcripts off ({e})")),
        }
        #[cfg(not(feature = "transcripts"))]
        let _ = (&self.transcripts, &self.say);
        // From now on the store's copy of the folder has the recordings the entries say are
        // here.
        if let Some(s) = crate::files::store_of(&self.dir) {
            let keep = copied(v.hub.store.sounds_here(), self.sends);
            s.files_keep_if(crate::link::server::VOICE_REC_FOLDER, keep);
        }
        // The files set aside sent as they lie now, at once: the store's copy of the folder
        // had them where they were, and a start wrote them back there from it as long as no
        // later sync had gone through.
        if v.hub.set_aside().moved > 0 {
            crate::files::changed(&self.dir);
        }
        Ok(())
    }
}

/// Which files under `voice/rec` the store's copy of the state folder has
/// ([`idn_store::Store::files_keep_if`]), wherever recordings go now: the sound of every
/// recording whose entry says it is on this machine (made before the setting changed, or
/// waiting to be sent), and the files set aside. While recordings are kept here, those
/// being made too; not while they are sent to a location (`sends`). With the entries not
/// read, everything. (The whole folder went by the setting: changed to a location, the copy
/// lost the recordings made before, and a start on an empty folder had none of them.)
fn copied(
    here: idn_voice::store::SoundsHere,
    sends: bool,
) -> impl Fn(&str, bool) -> bool + Send + Sync + 'static {
    move |file, there| {
        let id = |end: &str| file.strip_suffix(end)?.parse::<u64>().ok();
        match id(".vfr") {
            Some(id) => here.has(id).unwrap_or(true) || (there && !sends),
            None => there && !(sends && id(".talk").is_some()),
        }
    }
}

/// Voice's recordings setting from the Site Manager's, whose folder is `dir`: the location
/// they go to ([`rec_store`]), said to be used by them, or the database.
fn recordings(set: &RecordingsStore, ca_fp: &str, dir: &std::path::Path) -> idn_voice::Recordings {
    let storage = idn_storage::Storage::at(dir);
    storage.set_use(rec_store::USE, set.location());
    let l = match set {
        RecordingsStore::Database => return idn_voice::Recordings::Database,
        RecordingsStore::Location(l) => l,
    };
    let work = dir.join(crate::link::server::VOICE_REC_WORK);
    // (What a run before left on its way.)
    let _ = std::fs::remove_dir_all(&work);
    idn_voice::Recordings::Bucket(idn_voice::ClipsConfig {
        store: Arc::new(rec_store::InLocation::new(
            storage,
            &l.location,
            &l.folder,
            work,
        )),
        place: Some(idn_voice::ClipPlace {
            location: l.location.clone(),
            folder: l.folder.clone(),
        }),
        settings: idn_voice::ClipSettings {
            name: set.name(),
            ..clip_settings(l, ca_fp)
        },
    })
}

/// How the places earlier recordings were put in are opened, for a Site Manager whose folder
/// is `dir`, wherever recordings go now.
fn recording_places(dir: &std::path::Path) -> idn_voice::ClipPlaces {
    let storage = idn_storage::Storage::at(dir);
    let work = dir.join(crate::link::server::VOICE_REC_WORK);
    idn_voice::ClipPlaces::new(move |p| {
        let (storage, work) = (storage.clone(), work.clone());
        Arc::new(rec_store::InLocation::new(
            storage,
            &p.location,
            &p.folder,
            work,
        ))
    })
}

/// How recordings go to the location `l`, their names' site part `l.site` or, unset, the
/// first 16 hex digits of the site CA's fingerprint `ca_fp`.
fn clip_settings(l: &RecordingsLocation, ca_fp: &str) -> idn_voice::ClipSettings {
    let site = l.site.clone().unwrap_or_else(|| {
        ca_fp
            .chars()
            .take(16)
            .collect::<String>()
            .to_ascii_lowercase()
    });
    idn_voice::ClipSettings {
        // (The folder is the location's place: the names begin with the site.)
        prefix: String::new(),
        site,
        retry_first: l.retry_min,
        retry_max: l.retry_max,
        uploads: l.uploads,
        timeout: l.timeout,
        delete_tries: l.delete_tries,
        ..Default::default()
    }
}

/// Voice's addresses from the machines' WebSocket ones: `wss://H/…` → `https://H/voice`,
/// `ws://H/…` → `http://H/voice` (QUIC ones, `idn://`, aren't HTTP).
fn voice_urls(public: &str) -> Vec<String> {
    public
        .split(',')
        .filter_map(|u| {
            let u = u.trim();
            let (scheme, rest) = match u.strip_prefix("wss://") {
                Some(r) => ("https", r),
                None => ("http", u.strip_prefix("ws://")?),
            };
            let host = rest.split('/').next().filter(|h| !h.is_empty())?;
            Some(format!("{scheme}://{host}/voice"))
        })
        .collect()
}

#[cfg(test)]
mod tests;
