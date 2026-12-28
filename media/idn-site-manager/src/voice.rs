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
use idn_common::code::{Code, Refusal};
use idn_common::sync::LockOk as _;
use idn_voice::{Host, LoginRefused, User, Voice, VoiceConfig};
use idn_web::{Logins, TrustedProxies};
use std::path::PathBuf;
use std::sync::{Arc, Weak};

mod keep;
mod ports;
mod rec_store;
pub(crate) use keep::{Kept, Off, Told};
use ports::{Doors, Ports};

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
    /// How transcripts of them are made ([`crate::link::server::VoiceTranscripts`]).
    pub transcripts: crate::link::server::VoiceTranscripts,
    /// The site's event log, for what of Voice doesn't run ([`FAILED`]).
    pub journal: Option<crate::journal::Journal>,
}

/// The event of a part of Voice that doesn't run (`part`: `start`, `https`, `link`), and with
/// `over` that it does again.
pub(crate) const FAILED: &str = "voice_failed";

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

/// Voice running: its runtime, its link listener and its HTTPS port (either of them tried
/// again while it can't be had, [`Doors`]). Stops when dropped.
pub(crate) struct Running {
    /// Its store kept for the site's backups while it runs.
    _kept: Option<crate::files::VoiceStoreKept>,
    voice: Option<Voice>,
    /// Its HTTPS port and its link on the site's door (§V.14), or why it has them not.
    ports: Arc<Ports>,
    /// Held: Voice's tasks run on it and end with it. (Dropped last.)
    _rt: idn_common::runtime::OwnedRuntime,
    /// What tells when its store (`voice.redb`, or its Postgres schema) has closed.
    pub store: Option<idn_store::Probe>,
}

impl Drop for Running {
    /// Its recordings finished first, whoever else still holds its hub (its routes in an
    /// HTTP server that stops later): the state folder's files are sent to the store a last
    /// time once this is dropped. The program is told nothing more: this may be dropped in a
    /// call to it.
    fn drop(&mut self) {
        if let Some(v) = &self.voice {
            v.clear_data_host();
            v.hub.finish_recordings();
        }
        self.ports.stop();
    }
}

/// What is switched on for the site in IDN Voice (its settings `voice_on`, `messaging_on`
/// and `data_on`), as `GET /api/voice` and the health tell it. (The napi binding's
/// `VoiceFeatures`, held to its index.d.ts by `crate::dts`.)
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
pub struct VoiceFeatures {
    /// Talks, calls, feeds and recordings.
    pub voice: bool,
    /// Text messages.
    pub messaging: bool,
    /// App data: requests of people's sessions to the site's program, and its pushes.
    pub data: bool,
}

impl VoiceFeatures {
    fn of(s: &idn_voice::model::Settings) -> VoiceFeatures {
        VoiceFeatures {
            voice: s.voice_on,
            messaging: s.messaging_on,
            data: s.data_on,
        }
    }
}

/// The site's switches of the running Voice `v` changed, one not given left as it is;
/// what is on now. As a change of the settings over HTTP: one edit at a time, refused while
/// the site's own settings can't be read, audited (`voice.settings`, by `by`), the channels'
/// programs following. `not_running` without a Voice. On a thread that may wait.
pub(crate) fn set_features(
    v: Option<Voice>,
    voice: Option<bool>,
    messaging: Option<bool>,
    data: Option<bool>,
    by: &str,
) -> Result<VoiceFeatures, Refusal> {
    let v = v.ok_or_else(not_running)?;
    let hub = &v.hub;
    let now = {
        let _edit = hub.edits.lock_ok();
        hub.read_settings_again();
        let mut s = hub.settings();
        let was = VoiceFeatures::of(&s);
        if voice.is_none() && messaging.is_none() && data.is_none() {
            return Ok(was);
        }
        // (A save now would replace them all with the defaults.)
        if hub.settings_error().is_some() {
            return Err(Code::Conflict.why(
                "the site's Voice settings can't be read now, so none is changed (Voice's \
                 GET /api/settings says why)",
            ));
        }
        s.voice_on = voice.unwrap_or(s.voice_on);
        s.messaging_on = messaging.unwrap_or(s.messaging_on);
        s.data_on = data.unwrap_or(s.data_on);
        let now = VoiceFeatures::of(&s);
        if now == was {
            return Ok(was);
        }
        let told = s.public();
        hub.put_settings(s)?;
        hub.host.audit(by, "voice.settings", told);
        now
    };
    // (Not waited for: a program stopped says goodbye first.)
    std::thread::spawn(move || v.sync_feeds());
    Ok(now)
}

/// Pages of `origins` may use the running Voice `v` from now on, in place of those it listed
/// until now: until it stops, as its next start takes the options' (`IDN_VOICE_ORIGINS`).
/// Audited (`voice.origins`, by `by`). `bad_request`: one of them isn't an origin, nothing
/// changed; `not_running` without a Voice.
pub(crate) fn set_origins(v: Option<Voice>, origins: &[String], by: &str) -> Result<(), Refusal> {
    let v = v.ok_or_else(not_running)?;
    v.set_origins(origins)
        .map_err(|e| Code::BadRequest.why(e))?;
    let told = serde_json::json!({ "origins": origins });
    v.hub.host.audit(by, "voice.origins", told);
    Ok(())
}

/// Why nothing can be asked of a Voice that isn't there.
pub(crate) fn not_running() -> Refusal {
    Code::NotRunning.why("IDN Voice isn't running here")
}

/// One of Voice's sessions ([`Handle::voice_sessions`](crate::host::Handle::voice_sessions);
/// the napi binding's `VoiceSession`, held to its index.d.ts by `crate::dts`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
pub struct VoiceSession {
    /// The person's key.
    pub key: String,
    /// The session's number while Voice runs.
    pub session: u64,
    pub name: String,
    /// `false`: its connection is gone and it may still resume.
    pub connected: bool,
}

/// App data pushed by the running Voice `v` ([`Voice::send_data`]).
pub(crate) fn send_data(
    v: Option<Voice>,
    keys: &[String],
    topic: &str,
    payload: &str,
) -> Result<usize, Refusal> {
    v.ok_or_else(not_running)?.send_data(keys, topic, payload)
}

/// The sessions of the running Voice `v`.
pub(crate) fn sessions(v: Option<Voice>) -> Result<Vec<VoiceSession>, Refusal> {
    let all = v.ok_or_else(not_running)?.data_sessions();
    Ok(all
        .into_iter()
        .map(|(who, connected)| VoiceSession {
            key: who.key,
            session: who.session,
            name: who.name,
            connected,
        })
        .collect())
}

impl Running {
    /// Its HTTPS port, when it serves one now.
    pub(crate) fn port(&self) -> Option<u16> {
        self.ports.https().map(|(p, _)| p)
    }

    /// Why it has no HTTPS port, or isn't on the link, though asked to; `None`: nothing is
    /// wrong now.
    pub(crate) fn error(&self) -> Option<String> {
        self.ports.error()
    }

    /// The Voice itself.
    pub(crate) fn voice(&self) -> Option<Voice> {
        self.voice.clone()
    }

    /// Its routes (the API and the WebSocket).
    pub(crate) fn router(&self) -> Option<axum::Router> {
        self.voice.as_ref().map(Voice::router)
    }

    /// Where it is, for the API's `GET /api/v1/voice` ([`info`]); not keeping it running.
    pub(crate) fn found(&self) -> Option<Found> {
        let v = self.voice.as_ref()?;
        Some(Found {
            hub: Arc::downgrade(&v.hub),
            ports: self.ports.clone(),
            urls: v.cfg.urls.clone(),
        })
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
}

impl Found {
    /// What is wrong with the way to it now, as the health says it ([`trouble`]).
    pub(crate) fn trouble(&self) -> Option<&'static str> {
        // (Stopped: nothing is asked of it.)
        self.hub.upgrade().and_then(|_| self.ports.trouble())
    }

    /// The site's Voice settings now; `None`: Voice stopped.
    pub(crate) fn settings(&self) -> Option<idn_voice::model::Settings> {
        self.hub.upgrade().map(|h| h.settings())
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

    /// How it keeps its messages, entries and settings; `None`: Voice stopped.
    pub(crate) fn health(&self) -> Option<crate::link::server::sidecar::VoiceHealth> {
        self.hub.upgrade().map(|h| {
            crate::link::server::sidecar::VoiceHealth::of(
                VoiceFeatures::of(&h.settings()),
                &h.store.write_status(),
                crate::link::server::sidecar::Unread {
                    settings: h.settings_error().is_some(),
                    records: h.store.records_unread(),
                },
                h.set_aside(),
                h.recordings_cut_short(),
                h.recordings_disk_low(),
                &h.guests_unrecorded_now(),
            )
        })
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
/// when Voice isn't running.
pub(crate) fn info(
    found: Option<&Found>,
    host: Option<&str>,
    reached: Option<&str>,
) -> serde_json::Value {
    use serde_json::json;
    let Some((f, hub)) = found.and_then(|f| Some((f, f.hub.upgrade()?))) else {
        return json!({"enabled": false});
    };
    let named = request_host(host);
    let machine = || idn_open_protocol::discovery::hostname().to_lowercase();
    let host = named.clone().unwrap_or_else(machine);
    let mut out = json!({"enabled": true});
    let mut urls: Vec<String> = Vec::new();
    if let Some(r) = reached.filter(|r| safe_origin(r)) {
        urls.push(format!("{}/voice", r.trim_end_matches('/')));
    }
    if let Some((port, cert)) = f.ports.https() {
        let origin = format!("https://{}", with_port(&host, port));
        urls.push(format!("{origin}/voice"));
        out["https"] = json!(origin);
        if let Some(c) = cert {
            out["cert_sha256"] = json!(c);
        }
    }
    // (The configured ones, then the site's public ones now: a tunnel's included.)
    for u in f.urls.iter().cloned().chain(hub.host.public_urls()) {
        if !urls.contains(&u) {
            urls.push(u);
        }
    }
    out["urls"] = json!(urls);
    if let Some(offer) = hub.link_offer() {
        // The host the phone reached the Site Manager by first, then the offer's (the
        // configured hosts', the door's outside addresses): each host as the door is
        // reached from outside where that names it, else at the door's port. No host
        // named (asked in process): the machine's name last.
        let first = named.as_deref().map(|h| with_port(h, offer.port));
        let last = named.is_none().then(|| with_port(&host, offer.port));
        let hosts = first
            .iter()
            .chain(&offer.addrs)
            .chain(&last)
            .map(String::as_str);
        let addrs = idn_voice::link::addrs_outside(offer.port, hosts, &hub.link_outside());
        out["link"] = json!({"port": offer.port, "addrs": addrs,
            "cert_sha256": offer.cert_sha256});
        // The TLS server name to send there: the site's name, which picks this site's
        // Voice on a door several sites share.
        if let Some(name) = offer.server_name {
            out["link"]["server_name"] = json!(name);
        }
    }
    let settings = hub.settings();
    out["features"] = json!(VoiceFeatures::of(&settings));
    out["latency"] = json!(settings.latency.as_str());
    let mut channels = hub.channels();
    channels.sort_by_key(|c| c.id);
    out["talkback"] = json!(
        channels
            .into_iter()
            .filter(|c| c.talkback)
            .map(|c| c.name)
            .collect::<Vec<_>>()
    );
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
    pub(crate) const NOT_STARTED: &str = "not_started";
    /// It runs, without the HTTPS port asked for.
    pub(crate) const NO_HTTPS: &str = "https_off";
    /// It runs, and isn't on IDN's link though the site has its door.
    pub(crate) const NO_LINK: &str = "link_off";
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

/// Voice's runtime's worker threads (its latency was tuned on two of its own).
const VOICE_WORKERS: usize = 2;

/// One try at starting Voice ([`Kept`] makes them).
fn start_inner(mut parts: Parts) -> std::io::Result<Running> {
    // (Taken: held by the link alone, never by Voice's host, so a stopped Voice keeps no
    // door open.)
    let parts_door = parts.door.take();
    let (transcripts, state_dir) = (parts.transcripts.clone(), parts.dir.clone());
    let sends = parts.recordings.location().is_some();
    let options = parts.options;
    let data = parts.data.take();
    // (Taken too: it holds the site's store, which a stopped Voice's host keeps nothing of.)
    let (log_name, journal) = (parts.log_name.clone(), parts.journal.take());
    // The name handsets send to Voice's QUIC: the site's (idn-link.md §L.4.1), told on a
    // door of its own too; on a shared door the one Voice's connections are picked by.
    let link_name = match (
        parts.door_site.take(),
        idn_link::tls::site_name_of(&parts.authority.ca_der()),
    ) {
        (Some(site), _) => idn_voice::LinkName::Routed(site),
        (None, Ok(name)) => idn_voice::LinkName::Told(name),
        (None, Err(_)) => idn_voice::LinkName::None,
    };
    let rt = idn_common::runtime::build("idn-voice", Some(VOICE_WORKERS))?;
    let mut cfg = VoiceConfig::new(parts.dir.join("voice"));
    cfg.log_name = parts.log_name.clone();
    cfg.node = parts.node.clone();
    let name = parts.log_name.clone();
    let say = move |msg: &str| crate::link::server::log_as(name.as_deref(), msg);
    std::fs::create_dir_all(&cfg.dir)?;
    cfg.codec = idn_common::paths::find_program("idn-codec", false);
    // IEM feeds reach it on loopback, plain HTTP.
    let local = std::net::TcpListener::bind("127.0.0.1:0")?;
    cfg.feed_url = Some(format!("ws://{}/voice/ws", local.local_addr()?));
    // (Handsets (§V.13) are told the site's public addresses too, as Voice's, asked of
    // the Site Manager each time: `SiteHost::public_urls`.)
    // HTTPS of its own for handsets on the site's network (a credential never crosses it
    // in the clear), and the link on the site's door: one self-signed certificate made
    // once in Voice's folder (so the site's backup carries it and its pin outlives
    // restarts), its SHA-256 what handsets pin. Made when either is served: the link
    // needs no HTTPS port (handsets learn its pin from Voice's answers wherever they
    // reach them, `link_cert_sha256`, `link.cert_sha256`).
    let https = match parts.https {
        Some(given) => given,
        // (A setting that is wrong: trying again won't help.)
        None => crate::config::voice_https(parts.api_port)
            .map_err(|e| idn_common::err::invalid_input(e.to_string()))?,
    };
    // (One that can't be made now is tried again once Voice runs.)
    let tls = (https.is_some() || parts_door.is_some()).then(|| ports::certificate(&cfg.dir));
    // The HTTPS port's pin, told to handsets for it (never where it isn't served: theirs
    // is then another's certificate, a tunnel's or the host program's).
    if https.is_some()
        && let Some(Ok((_, pin))) = &tls
    {
        cfg.cert_sha256 = Some(pin.clone());
    }
    // Where its recordings go (a location is opened at the first one sent: one that can't be
    // reached holds up no start).
    cfg.recordings = recordings(
        &parts.recordings,
        &parts.authority.ca_fingerprint(),
        &parts.dir,
    );
    cfg.places = Some(recording_places(&parts.dir));
    // Voice's tables beside the Site Manager's.
    let redb = cfg.dir.join("voice.redb");
    let kv = match &parts.backend {
        Some(b) => idn_store::Store::open(&b.sibling(&redb, "voice")?)?,
        None => idn_store::Store::open_redb(&redb)?,
    };
    if kv.is_postgres() {
        // Voice that ran on `voice.redb` before: moved in at the first start on Postgres.
        idn_store::snapshot::move_from_redb(&kv, &redb, idn_voice::store::TABLES)?;
    }
    // Kept for the site's backups (a consistent copy of the open file, §SM.8).
    let kept = crate::files::keep_voice_store(&cfg.dir, &kv);
    let store = kv.probe();
    let v = {
        let _g = rt.enter();
        Voice::start_with_store(cfg, kv, Arc::new(SiteHost(parts, Default::default())))?
    };
    v.set_data_host(data);
    // Before anyone reaches it: the users removed while it didn't run.
    pay_forgets(&state_dir, &v.hub)?;
    // Before anyone reaches it. (Not kept: it runs on with the switches as they were.)
    if let Err(e) = v.start_options(options) {
        say(&format!(
            "site manager: Voice runs with its switches as they were (what it was started \
             with isn't kept: {e})"
        ));
    }
    #[cfg(feature = "transcripts")]
    match transcriber(&transcripts, &state_dir) {
        Ok(t) => v.set_transcriber(Some(t)),
        Err(e) => say(&format!("site manager: Voice's transcripts off ({e})")),
    }
    #[cfg(not(feature = "transcripts"))]
    let _ = (&transcripts, &state_dir);
    // From now on the store's copy of the folder has the recordings the entries say are here.
    if let Some(s) = crate::files::store_of(&state_dir) {
        let keep = copied(v.hub.store.sounds_here(), sends);
        s.files_keep_if(crate::link::server::VOICE_REC_FOLDER, keep);
    }
    // The files set aside sent as they lie now, at once: the store's copy of the folder had
    // them where they were, and a start wrote them back there from it as long as no later
    // sync had gone through.
    if v.hub.set_aside().moved > 0 {
        crate::files::changed(&state_dir);
    }
    v.serve_local(local, rt.handle())?;
    // Its HTTPS port, and the link on the site's door with the same certificate (one pin),
    // whether or not the HTTPS port is served.
    let ports = Arc::<Ports>::default();
    Doors {
        voice: v.clone(),
        https,
        door: parts_door,
        name: link_name,
        tls: tls.and_then(Result::ok),
        rt: rt.handle().clone(),
        log_name,
        journal,
        ports: ports.clone(),
    }
    .open();
    Ok(Running {
        _kept: Some(kept),
        voice: Some(v),
        ports,
        _rt: rt,
        store: Some(store),
    })
}

/// The transcriber Voice's transcripts are made with as `set` says: whisper at the lowest
/// priority in a worker program, or in this process when asked; the models read from
/// `set`'s folder or `models` under `dir`.
#[cfg(feature = "transcripts")]
fn transcriber(
    set: &crate::link::server::VoiceTranscripts,
    dir: &std::path::Path,
) -> Result<Arc<dyn idn_voice::Transcriber>, String> {
    let models = set
        .models_dir
        .clone()
        .unwrap_or_else(|| idn_common::speech::models_dir(dir));
    let mut cfg = idn_captions::TranscribeConfig::new(models);
    cfg.engine.worker = set.worker.clone();
    cfg.engine.threads = set.threads;
    if set.in_process {
        cfg.engine.priority = idn_captions::Priority::Normal;
    }
    let t = idn_captions::Transcriber::start(cfg)?;
    Ok(Arc::new(t))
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

/// A TCP listener on `addr`: an IPv6 wildcard takes IPv4 too (dual stack, asked for:
/// Windows and the BSDs default to IPv6 only); on a system without IPv6, the IPv4
/// wildcard on the same port.
fn bind_tcp(addr: std::net::SocketAddr) -> std::io::Result<std::net::TcpListener> {
    use socket2::{Domain, Protocol, Socket, Type};
    /// Connections waiting to be accepted.
    const BACKLOG: i32 = 128;
    let dual = |a: std::net::SocketAddr| -> std::io::Result<std::net::TcpListener> {
        let s = Socket::new(Domain::IPV6, Type::STREAM, Some(Protocol::TCP))?;
        s.set_only_v6(false)?;
        #[cfg(unix)]
        s.set_reuse_address(true)?;
        s.bind(&a.into())?;
        s.listen(BACKLOG)?;
        Ok(s.into())
    };
    match addr {
        std::net::SocketAddr::V6(v6) if v6.ip().is_unspecified() => dual(addr).or_else(|e| {
            std::net::TcpListener::bind((std::net::Ipv4Addr::UNSPECIFIED, addr.port()))
                .map_err(|_| e)
        }),
        _ => std::net::TcpListener::bind(addr),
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
