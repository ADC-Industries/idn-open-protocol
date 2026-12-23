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

use crate::link::server::{RecordingsStore, S3Settings};
use crate::users::{Role, Users};
use axum::http::HeaderMap;
use idn_authority::Authority;
use idn_voice::{ClipFuture, ClipStore, Host, LoginRefused, User, Voice, VoiceConfig};
use idn_web::{Logins, TrustedProxies};
use std::path::PathBuf;
use std::sync::{Arc, Weak};

/// Who a request's bearer token is (the API key, a named key or an access token): its
/// role and name.
pub(crate) type Caller = Arc<dyn Fn(&HeaderMap) -> Option<(Role, String)> + Send + Sync>;

/// Into the site's audit: (who, action, detail).
pub(crate) type Audit = Arc<dyn Fn(&str, &str, serde_json::Value) + Send + Sync>;

/// What Voice takes from the Site Manager it runs in.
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
    /// Where its recordings are kept ([`crate::link::server::VoiceRecordings`]).
    pub recordings: RecordingsStore,
    /// How transcripts of them are made ([`crate::link::server::VoiceTranscripts`]).
    pub transcripts: crate::link::server::VoiceTranscripts,
}

/// The site's public addresses now (`wss://hub.example.com/idn/link`, …).
pub(crate) type PublicUrls = Arc<dyn Fn() -> Vec<String> + Send + Sync>;

/// Where Voice's publications go beside the broker: (its topic under `idn/site/voice/`,
/// the body). Never waits.
pub(crate) type Notices = Arc<dyn Fn(&str, &serde_json::Value) + Send + Sync>;

/// Voice's view of the Site Manager. (The API's state only weakly: Voice's tasks never
/// hold it up, or the last of it could go on Voice's own threads as Voice shut down.)
struct SiteHost(
    Parts,
    std::sync::Mutex<std::collections::HashMap<String, User>>,
);

fn user(name: &str, role: Role) -> User {
    User::with_role(name, role.as_str(), role == Role::Admin)
}

impl SiteHost {
    fn site_hash(&self) -> Option<String> {
        crate::site_password_hash(&self.0.dir)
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

/// Tokens a sign-in was last answered for, kept so a moment the users can't be read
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

    fn site_token(&self, token: &str) -> Option<User> {
        use idn_common::sync::LockOk;
        let found = token_user(&self.0.authority, &self.0.users, token);
        let mut kept = self.1.lock_ok();
        match found {
            Ok(Some(u)) => {
                if kept.len() >= TOKENS_KEPT && !kept.contains_key(token) {
                    kept.clear();
                }
                kept.insert(token.to_owned(), u.clone());
                Some(u)
            }
            Ok(None) => {
                kept.remove(token);
                None
            }
            // As last answered (a token never answered: not now).
            Err(()) => kept.get(token).cloned(),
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
        // counts as one through the API does.
        let site = self.site_hash();
        let (n, r) = self.0.logins.check_as(from, shown, || {
            self.0.users.verify(name, password, site.as_deref())
        })?;
        Ok(user(&n, r))
    }

    fn users(&self) -> Vec<User> {
        idn_voice::site_users(self.0.users.list(), Role::Admin, user)
    }

    fn audit(&self, who: &str, action: &str, detail: serde_json::Value) {
        (self.0.audit)(who, action, detail);
    }

    fn trusted_proxy(&self, peer: std::net::IpAddr) -> bool {
        self.0.trust.trusts(peer)
    }

    fn is_program(&self, h: &HeaderMap) -> bool {
        // The API key's user (`api`) and a named key's (`key:…`) are no site accounts:
        // their sessions aren't signed out for missing from the users.
        self.caller(h)
            .is_some_and(|(_, n)| self.0.users.role(&n).is_none())
    }

    fn password_stamp(&self, name: &str) -> Option<u64> {
        // The built-in administrator's is the site password; anyone else's their own hash.
        let hash = if name == crate::users::ADMIN {
            self.site_hash()?
        } else {
            self.0.users.password_hash(name)?
        };
        Some(idn_voice::password_stamp(hash.as_bytes()))
    }

    fn publish(&self, topic: &str, body: &serde_json::Value, retain: bool) {
        if let Some(b) = &self.0.broker {
            let msg = idn_mqtt::Msg::new(
                &format!("idn/site/voice/{topic}"),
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

/// Voice running: its runtime, its link listener and its HTTPS port. Stops when dropped.
pub(crate) struct Running {
    /// Its store kept for the site's backups while it runs.
    _kept: Option<crate::files::VoiceStoreKept>,
    voice: Option<Voice>,
    /// Voice over IDN's link (§V.14) on the site's door: leaves it when dropped.
    _link: Option<idn_voice::VoiceLink>,
    /// Held: Voice's tasks run on it and end with it. (Dropped last.)
    _rt: idn_common::runtime::OwnedRuntime,
    /// Its HTTPS port, when it serves one.
    pub port: Option<u16>,
    /// What tells when its store (`voice.redb`, or its Postgres schema) has closed.
    pub store: Option<idn_store::Probe>,
}

impl Running {
    /// Its routes (the API and the WebSocket), to mount at `/voice` on the HTTP port.
    pub(crate) fn router(&self) -> Option<axum::Router> {
        self.voice.as_ref().map(Voice::router)
    }

    /// Where it is, for the API's `GET /api/v1/voice` ([`info`]); not keeping it running.
    pub(crate) fn found(&self) -> Option<Found> {
        let v = self.voice.as_ref()?;
        Some(Found {
            hub: Arc::downgrade(&v.hub),
            https: self.port.map(|p| (p, v.cfg.cert_sha256.clone())),
            urls: v.cfg.urls.clone(),
        })
    }
}

/// Where Voice is, as the API tells phones ([`info`]): its hub held weakly (Voice stopped,
/// it reads as off).
#[derive(Clone)]
pub(crate) struct Found {
    hub: Weak<idn_voice::hub::Hub>,
    /// Its HTTPS port and that certificate's SHA-256, when it serves one.
    https: Option<(u16, Option<String>)>,
    /// Its configured addresses (`IDN_VOICE_URLS`: `https://hub.example.com/voice`); the
    /// site's public ones are asked of the Site Manager each time (`Host::public_urls`).
    urls: Vec<String>,
}

impl Found {
    /// Where its recordings are kept and how sending them is going; `None`: Voice
    /// stopped.
    pub(crate) fn recordings(&self) -> Option<idn_voice::ClipStatus> {
        self.hub.upgrade().map(|h| h.recordings_status())
    }

    /// How it keeps its messages, entries and settings; `None`: Voice stopped.
    pub(crate) fn health(&self) -> Option<crate::link::server::sidecar::VoiceHealth> {
        self.hub.upgrade().map(|h| {
            crate::link::server::sidecar::VoiceHealth::of(
                &h.store.write_status(),
                h.settings_error().is_some(),
                h.set_aside(),
                h.recordings_cut_short(),
            )
        })
    }
}

/// `GET /api/v1/voice`, `GET /api/voice` (§SM.12): where phones find Voice, for a request
/// that reached the Site Manager by `host` (its `Host` header; the machine's name when none
/// or unusable) and, on the link component's HTTP port where Voice is at `/voice`, by
/// origin `reached` (`https://hub.example.com`, [`reached_origin`]).
/// `{"enabled": true, "urls": [base addresses], "https", "cert_sha256", "link": {port,
/// addrs, cert_sha256}, "latency", "talkback": [channel names]}`: `urls` the address it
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
    if let Some((port, cert)) = &f.https {
        let origin = format!("https://{}", with_port(&host, *port));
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
    out["latency"] = json!(hub.settings().latency.as_str());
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

/// Starts Voice; `None` if it can't (logged).
pub(crate) fn start(parts: Parts) -> Option<Running> {
    let name = parts.log_name.clone();
    match start_inner(parts) {
        Ok(r) => Some(r),
        Err(e) => {
            crate::link::server::log_as(name.as_deref(), &format!("site manager: Voice off: {e}"));
            None
        }
    }
}

/// Voice's runtime's worker threads (its latency was tuned on two of its own).
const VOICE_WORKERS: usize = 2;

fn start_inner(mut parts: Parts) -> std::io::Result<Running> {
    // (Taken: held by the link alone, never by Voice's host, so a stopped Voice keeps no
    // door open.)
    let parts_door = parts.door.take();
    let (transcripts, state_dir) = (parts.transcripts.clone(), parts.dir.clone());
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
        None => crate::config::voice_https(parts.api_port)?,
    };
    let (tls, pin) = if https.is_some() || parts_door.is_some() {
        match idn_web::self_signed(&cfg.dir, "IDN Site Manager (Voice)") {
            Ok((tls, fp)) => (Some(tls), idn_voice::model::fingerprint_text(&fp)),
            Err(e) => {
                say(&format!(
                    "site manager: Voice's HTTPS and link off (its certificate: {e})"
                ));
                (None, None)
            }
        }
    } else {
        (None, None)
    };
    // The HTTPS port's pin, told to handsets for it (never where it isn't served: theirs
    // is then another's certificate, a tunnel's or the host program's).
    if https.is_some()
        && let Some(p) = &pin
    {
        cfg.cert_sha256 = Some(p.clone());
    }
    // Where its recordings go: a bucket's failure to be made fails the start (said), as
    // recordings kept on disk unasked for would fill it.
    cfg.recordings = recordings(&parts.recordings, &parts.authority, &cfg.dir)?;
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
    #[cfg(feature = "transcripts")]
    match transcriber(&transcripts, &state_dir) {
        Ok(t) => v.set_transcriber(Some(t)),
        Err(e) => say(&format!("site manager: Voice's transcripts off ({e})")),
    }
    #[cfg(not(feature = "transcripts"))]
    let _ = (&transcripts, &state_dir);
    v.serve_local(local, rt.handle())?;
    let mut port = None;
    let tls_certs = tls.as_ref().map(|t| t.cert_resolver.clone());
    if let (Some(addr), Some(tls)) = (https, tls) {
        match bind_tcp(addr).and_then(|l| {
            let p = l.local_addr()?.port();
            v.serve_tls(l, tls, rt.handle()).map(|()| p)
        }) {
            Ok(p) => {
                say(&format!(
                    "site manager: Voice over HTTPS on {} (certificate SHA-256 {})",
                    std::net::SocketAddr::new(addr.ip(), p),
                    v.cfg.cert_sha256.as_deref().unwrap_or("?")
                ));
                port = Some(p);
            }
            Err(e) => say(&format!(
                "site manager: Voice HTTPS off ({addr}: {e}); handsets need the HTTP port's \
                 tunnel"
            )),
        }
    }
    // The link on the site's door, with the same certificate (one pin), whether or not
    // the HTTPS port is served.
    let link = match (&parts_door, &pin) {
        (Some(door), Some(fp)) => {
            serve_link(&v, door, tls_certs, fp, &link_name, rt.handle(), &say)
        }
        _ => None,
    };
    Ok(Running {
        _kept: Some(kept),
        voice: Some(v),
        _link: link,
        _rt: rt,
        port,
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
        .unwrap_or_else(|| dir.join(crate::link::server::MODELS_FOLDER));
    let mut cfg = idn_captions::TranscribeConfig::new(models);
    cfg.engine.worker = set.worker.clone();
    cfg.engine.threads = set.threads;
    if set.in_process {
        cfg.engine.priority = idn_captions::Priority::Normal;
    }
    idn_captions::Transcriber::start(cfg).map(idn_captions::voice::for_voice)
}

/// The bucket Voice's recordings go to for `set`: `None` for the stores that keep them in
/// the state folder. For [`RecordingsStore::S3`], the S3-compatible client ([`idn_s3`])
/// made from the settings (endpoint, region, bucket, keys, path style, and `ca`, the
/// authority's PEM file; the tries are Voice's own, [`idn_voice::ClipSettings`]). Only the
/// settings are checked here: the bucket is first asked at the first upload.
///
/// For [`RecordingsStore::Remote`]: a folder written directly ([`InFolder`]), no rclone
/// program; a Drive or a share as rclone serves it on this machine ([`Served`]), its work
/// files in `dir`'s `rec-store` folder: rclone is first started at the first upload, so
/// a Drive that can't be reached holds up no start.
fn clip_store(
    set: &RecordingsStore,
    dir: &std::path::Path,
) -> std::io::Result<Option<Arc<dyn idn_voice::ClipStore>>> {
    match set {
        RecordingsStore::Database | RecordingsStore::Folder => Ok(None),
        RecordingsStore::Remote(r) if matches!(r.to, idn_rclone::Remote::Folder { .. }) => {
            let store = idn_rclone::FolderPlace::bucket(&r.to, &r.sending.bucket)?;
            Ok(Some(Arc::new(InFolder(Arc::new(store)))))
        }
        RecordingsStore::Remote(r) => Ok(Some(Arc::new(Served(Arc::new(ServedInner {
            work: dir.join("rec-store"),
            to: r.to.clone(),
            bucket: r.sending.bucket.clone(),
            timeout: r.sending.timeout,
            up: std::sync::Mutex::new(None),
        }))))),
        RecordingsStore::S3(s) => {
            let client = idn_s3::Client::new(idn_s3::Settings {
                endpoint: s.endpoint.clone(),
                region: s.region.clone(),
                bucket: s.bucket.clone(),
                access_key: s.access_key.clone(),
                secret_key: s.secret_key.clone(),
                path_style: s.path_style,
                ca: s.ca.clone(),
                timeout: s.timeout,
                ..Default::default()
            })?;
            Ok(Some(Arc::new(Bucket(Arc::new(client)))))
        }
    }
}

/// The S3-compatible client as Voice's bucket. The client waits on the network, so each
/// call runs where waiting is allowed (the calls come from Voice's own sender runtime,
/// never from the hub's or the sound's threads).
struct Bucket(Arc<idn_s3::Client>);

impl Bucket {
    fn off<T: Send + 'static>(
        &self,
        call: impl FnOnce(&idn_s3::Client) -> std::io::Result<T> + Send + 'static,
    ) -> idn_voice::ClipFuture<'_, T> {
        let client = self.0.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || call(&client))
                .await
                .map_err(std::io::Error::other)?
        })
    }
}

impl idn_voice::ClipStore for Bucket {
    fn put(&self, key: &str, body: Vec<u8>, content_type: &str) -> idn_voice::ClipFuture<'_, ()> {
        let (key, content_type) = (key.to_owned(), content_type.to_owned());
        self.off(move |c| c.put(&key, &body, &content_type))
    }

    fn get(&self, key: &str) -> idn_voice::ClipFuture<'_, Option<Vec<u8>>> {
        let key = key.to_owned();
        self.off(move |c| c.get(&key))
    }

    fn delete(&self, key: &str) -> idn_voice::ClipFuture<'_, ()> {
        let key = key.to_owned();
        self.off(move |c| c.delete(&key))
    }
}

/// A folder destination as Voice's bucket, written directly with no rclone program
/// ([`idn_rclone::FolderPlace`]). Before every call the folder's mount (if it names one)
/// is asked for and the folder must be there, so nothing lands on the disk under a share
/// that dropped: such a call fails and Voice tries it again later, as with any bucket
/// that can't be reached. The disk waits, so each call runs where waiting is allowed.
struct InFolder(Arc<idn_rclone::FolderPlace>);

impl InFolder {
    fn off<T: Send + 'static>(
        &self,
        call: impl FnOnce(&idn_rclone::FolderPlace) -> std::io::Result<T> + Send + 'static,
    ) -> idn_voice::ClipFuture<'_, T> {
        let store = self.0.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                call(&store)
                    .map_err(|e| std::io::Error::new(e.kind(), store.remote().hide(&e.to_string())))
            })
            .await
            .map_err(std::io::Error::other)?
        })
    }
}

impl idn_voice::ClipStore for InFolder {
    /// (A folder keeps no type.)
    fn put(&self, key: &str, body: Vec<u8>, _content_type: &str) -> idn_voice::ClipFuture<'_, ()> {
        let key = key.to_owned();
        self.off(move |f| f.put_bytes(&key, &body))
    }

    fn get(&self, key: &str) -> idn_voice::ClipFuture<'_, Option<Vec<u8>>> {
        let key = key.to_owned();
        self.off(move |f| f.get(&key))
    }

    fn delete(&self, key: &str) -> idn_voice::ClipFuture<'_, ()> {
        let key = key.to_owned();
        self.off(move |f| idn_rclone::Place::remove(f, &key))
    }
}

/// A Drive or a share rclone serves on this machine, as Voice's bucket. Started at the
/// first call and again after it gave up: while it can't be started or reached a call
/// fails and Voice tries it again later, as with any bucket that can't be reached.
struct Served(Arc<ServedInner>);

struct ServedInner {
    work: std::path::PathBuf,
    to: idn_rclone::Remote,
    bucket: String,
    timeout: std::time::Duration,
    up: std::sync::Mutex<Option<(idn_rclone::ServeS3, Arc<idn_s3::Client>)>>,
}

impl ServedInner {
    /// The client of the served store, rclone started if it isn't up. (One caller
    /// starts it; the others wait for that start.)
    fn client(&self) -> std::io::Result<Arc<idn_s3::Client>> {
        use idn_common::sync::LockOk as _;
        let mut up = self.up.lock_ok();
        if up.as_ref().is_some_and(|(s, _)| s.gave_up()) {
            *up = None;
        }
        if let Some((s, c)) = up.as_ref() {
            // (Its bucket made again when rclone was started again meanwhile.)
            s.ready()
                .map_err(|e| std::io::Error::new(e.kind(), self.to.hide(&e.to_string())))?;
            return Ok(c.clone());
        }
        let served = idn_rclone::ServeS3::start(&self.work, &self.to, &self.bucket)
            .map_err(|e| std::io::Error::new(e.kind(), self.to.hide(&e.to_string())))?;
        let client = Arc::new(idn_s3::Client::new(idn_s3::Settings {
            timeout: self.timeout.max(served.settings().timeout),
            ..served.settings().clone()
        })?);
        *up = Some((served, client.clone()));
        Ok(client)
    }
}

impl Served {
    fn off<T: Send + 'static>(
        &self,
        call: impl FnOnce(&idn_s3::Client) -> std::io::Result<T> + Send + 'static,
    ) -> idn_voice::ClipFuture<'_, T> {
        let inner = self.0.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                let client = inner.client()?;
                call(&client)
                    .map_err(|e| std::io::Error::new(e.kind(), inner.to.hide(&e.to_string())))
            })
            .await
            .map_err(std::io::Error::other)?
        })
    }
}

impl idn_voice::ClipStore for Served {
    fn put(&self, key: &str, body: Vec<u8>, content_type: &str) -> idn_voice::ClipFuture<'_, ()> {
        let (key, content_type) = (key.to_owned(), content_type.to_owned());
        self.off(move |c| c.put(&key, &body, &content_type))
    }

    fn get(&self, key: &str) -> idn_voice::ClipFuture<'_, Option<Vec<u8>>> {
        let key = key.to_owned();
        self.off(move |c| c.get(&key))
    }

    fn delete(&self, key: &str) -> idn_voice::ClipFuture<'_, ()> {
        let key = key.to_owned();
        self.off(move |c| c.delete(&key))
    }
}

/// Voice's recordings setting from the Site Manager's: the bucket ([`clip_store`]), its
/// errors kept free of the secret ([`Scrubbed`]), the keys' site part the one set or the
/// site CA's fingerprint's first 16 hex digits.
fn recordings(
    set: &RecordingsStore,
    a: &Authority,
    dir: &std::path::Path,
) -> std::io::Result<idn_voice::Recordings> {
    let s = match set {
        RecordingsStore::Database => return Ok(idn_voice::Recordings::Database),
        RecordingsStore::Folder => return Ok(idn_voice::Recordings::Folder),
        RecordingsStore::S3(s) => s,
        // (Its errors are cleaned of the sign-in where they are made, [`Served`].)
        RecordingsStore::Remote(r) => &r.sending,
    };
    let store = clip_store(set, dir)
        .map_err(|e| scrub(e, s))?
        .ok_or_else(|| std::io::Error::other("no bucket was made for the S3 setting"))?;
    Ok(idn_voice::Recordings::Bucket(idn_voice::ClipsConfig {
        store: Arc::new(Scrubbed {
            inner: store,
            secret: s.secret_key.clone(),
        }),
        settings: idn_voice::ClipSettings {
            name: set.name(),
            ..clip_settings(s, &a.ca_fingerprint())
        },
    }))
}

/// How recordings go to the bucket `s`, the keys' site part `s.site` or, unset, the first
/// 16 hex digits of the site CA's fingerprint `ca_fp`.
fn clip_settings(s: &S3Settings, ca_fp: &str) -> idn_voice::ClipSettings {
    let site = s.site.clone().unwrap_or_else(|| {
        ca_fp
            .chars()
            .take(16)
            .collect::<String>()
            .to_ascii_lowercase()
    });
    idn_voice::ClipSettings {
        prefix: s.prefix.clone(),
        site,
        retry_first: s.retry_min,
        retry_max: s.retry_max,
        uploads: s.uploads,
        timeout: s.timeout,
        delete_tries: s.delete_tries,
        ..Default::default()
    }
}

/// `e` with the bucket's secret taken out of its text, wherever the client put it.
fn scrub(e: std::io::Error, s: &S3Settings) -> std::io::Error {
    scrub_text(e, &s.secret_key)
}

fn scrub_text(e: std::io::Error, secret: &str) -> std::io::Error {
    if secret.is_empty() {
        return e;
    }
    let text = e.to_string();
    if text.contains(secret) {
        std::io::Error::new(e.kind(), text.replace(secret, "(hidden)"))
    } else {
        e
    }
}

/// A bucket whose errors never carry its secret: they reach the log and the health.
struct Scrubbed {
    inner: Arc<dyn ClipStore>,
    secret: String,
}

impl ClipStore for Scrubbed {
    fn put(&self, key: &str, body: Vec<u8>, content_type: &str) -> ClipFuture<'_, ()> {
        let f = self.inner.put(key, body, content_type);
        Box::pin(async move { f.await.map_err(|e| scrub_text(e, &self.secret)) })
    }

    fn get(&self, key: &str) -> ClipFuture<'_, Option<Vec<u8>>> {
        let f = self.inner.get(key);
        Box::pin(async move { f.await.map_err(|e| scrub_text(e, &self.secret)) })
    }

    fn delete(&self, key: &str) -> ClipFuture<'_, ()> {
        let f = self.inner.delete(key);
        Box::pin(async move { f.await.map_err(|e| scrub_text(e, &self.secret)) })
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

/// Voice over IDN's link (§V.14) on the site's door, presenting `certs` (Voice's
/// certificate, its HTTPS port's too, SHA-256 `fp`), the server name handsets send as
/// `name` says; `None` if it can't (logged: handsets then use the WebSocket).
fn serve_link(
    v: &Voice,
    door: &Arc<idn_nat::door::Door>,
    certs: Option<Arc<dyn rustls::server::ResolvesServerCert>>,
    fp: &str,
    name: &idn_voice::LinkName,
    rt: &tokio::runtime::Handle,
    say: &dyn Fn(&str),
) -> Option<idn_voice::VoiceLink> {
    let r = certs
        .ok_or_else(|| std::io::Error::other("no certificate"))
        .and_then(|c| v.serve_link(door, c, fp, name, rt));
    match r {
        Ok(l) => {
            let door = match name {
                idn_voice::LinkName::Routed(site) => format!("the shared door as {site}"),
                _ => "the door".to_owned(),
            };
            say(&format!(
                "site manager: Voice over IDN's link on {door}, UDP {} (certificate SHA-256 {})",
                l.port(),
                l.cert_sha256()
            ));
            Some(l)
        }
        Err(e) => {
            say(&format!(
                "site manager: Voice's link off ({e}); handsets use the WebSocket"
            ));
            None
        }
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
