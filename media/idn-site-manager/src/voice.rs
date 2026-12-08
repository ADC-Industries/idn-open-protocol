//! IDN Voice in the Site Manager (idn-site-manager.md §SM.12, idn-voice.md §V.1): one
//! Voice per Site Manager, however it runs. Its HTTP API and WebSocket at `/voice` on the
//! HTTP port when the link component serves one (through a tunnel too), and over HTTPS on
//! a port of its own (`IDN_VOICE_HTTPS`, 29203) with a certificate of its own, for
//! handsets on the site's network (§V.13.2); over IDN's link (QUIC) on the site's door,
//! for handsets that change networks (§V.14); a loopback port of plain HTTP for IEM
//! feeds. No web page (no UIs): the API only. Its users are the site's (§SM.3.1), its audit and MQTT the site's. Its
//! users also sign in with the site's access tokens for [`crate::tokens::VOICE_APP`]
//! (§SM.3.5), and the API tells phones where it is (`GET /api/v1/voice`, [`info`]).

use crate::users::{Role, Users};
use axum::http::HeaderMap;
use idn_open_protocol::trust::Authority;
use idn_open_protocol::web::{Logins, TrustedProxies};
use idn_voice::{Host, LoginRefused, User, Voice, VoiceConfig};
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
    /// The site's door (idn-nat.md §NAT.6), where Voice's link is served (§V.14); `None`:
    /// no QUIC for handsets (they use the WebSocket).
    pub door: Option<Arc<idn_nat::door::Door>>,
    /// The site's public addresses now, as machines are given them (the link
    /// component's: `IDN_PUBLIC_URLS` or the API's, and its tunnel's); handsets are told
    /// Voice's at each ([`voice_urls`]). `None`: no link component, none.
    pub public_urls: Option<PublicUrls>,
}

/// The site's public addresses now (`wss://hub.example.com/idn/link`, …).
pub(crate) type PublicUrls = Arc<dyn Fn() -> Vec<String> + Send + Sync>;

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

    fn session_user(&self, h: &HeaderMap) -> Option<User> {
        // A program (the API key, a named key) or a person with an access token.
        if let Some((role, name)) = self.caller(h) {
            // A person's access token signs in only as one for Voice ([`Host::site_token`],
            // re-checked while the session lasts), never as one for the API.
            let person_token = idn_open_protocol::web::bearer(h)
                .is_some_and(|t| t.starts_with(idn_open_protocol::trust::token::PREFIX))
                && !name.starts_with("key:");
            if person_token {
                return None;
            }
            return Some(user(&name, role));
        }
        // The Site Manager API's session.
        let state = self.0.sessions.as_ref()?.upgrade()?;
        let id = idn_open_protocol::web::cookie(h, "idn_site")?;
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
    let host = request_host(host)
        .unwrap_or_else(|| idn_open_protocol::discovery::hostname().to_lowercase());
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
        // The host the phone reached the Site Manager by first, then the configured ones.
        let mut addrs = vec![with_port(&host, offer.port)];
        for a in offer.addrs {
            if !addrs.contains(&a) {
                addrs.push(a);
            }
        }
        out["link"] = json!({"port": offer.port, "addrs": addrs,
            "cert_sha256": offer.cert_sha256});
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
    match start_inner(parts) {
        Ok(r) => Some(r),
        Err(e) => {
            idn_open_protocol::log::log(&format!("site manager: Voice off: {e}"));
            None
        }
    }
}

/// Voice's runtime's worker threads (its latency was tuned on two of its own).
const VOICE_WORKERS: usize = 2;

fn start_inner(parts: Parts) -> std::io::Result<Running> {
    let parts_door = parts.door.clone();
    let rt = idn_common::runtime::build("idn-voice", Some(VOICE_WORKERS))?;
    let mut cfg = VoiceConfig::new(parts.dir.join("voice"));
    std::fs::create_dir_all(&cfg.dir)?;
    cfg.codec = idn_common::paths::find_program("idn-codec", false);
    // IEM feeds reach it on loopback, plain HTTP.
    let local = std::net::TcpListener::bind("127.0.0.1:0")?;
    cfg.feed_url = Some(format!("ws://{}/voice/ws", local.local_addr()?));
    // (Handsets (§V.13) are told the site's public addresses too, as Voice's, asked of
    // the Site Manager each time: `SiteHost::public_urls`.)
    // HTTPS of its own for handsets on the site's network (a credential never crosses it
    // in the clear): a self-signed certificate made once in Voice's folder (so the site's
    // backup carries it), its SHA-256 what handsets pin.
    let https = crate::config::voice_https(parts.api_port)?;
    let tls = match https {
        Some(_) => {
            match idn_open_protocol::web::self_signed(&cfg.dir, "IDN Site Manager (Voice)") {
                Ok((tls, fp)) => {
                    if let Some(fp) = idn_voice::model::fingerprint_text(&fp) {
                        cfg.cert_sha256 = Some(fp);
                    }
                    Some(tls)
                }
                Err(e) => {
                    idn_open_protocol::log::log(&format!(
                        "site manager: Voice HTTPS off (its certificate: {e})"
                    ));
                    None
                }
            }
        }
        None => None,
    };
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
    let v = {
        let _g = rt.enter();
        Voice::start_with_store(cfg, kv, Arc::new(SiteHost(parts, Default::default())))?
    };
    v.serve_local(local, rt.handle())?;
    let mut port = None;
    let mut link = None;
    let tls_certs = tls.as_ref().map(|t| t.cert_resolver.clone());
    if let (Some(addr), Some(tls)) = (https, tls) {
        match bind_tcp(addr).and_then(|l| {
            let p = l.local_addr()?.port();
            v.serve_tls(l, tls, rt.handle()).map(|()| p)
        }) {
            Ok(p) => {
                idn_open_protocol::log::log(&format!(
                    "site manager: Voice over HTTPS on {} (certificate SHA-256 {})",
                    std::net::SocketAddr::new(addr.ip(), p),
                    v.cfg.cert_sha256.as_deref().unwrap_or("?")
                ));
                port = Some(p);
                // The link on the site's door, with the HTTPS certificate: one pin
                // (`IDN_VOICE_HTTPS=off` turns both off).
                if let (Some(door), Some(fp)) = (&parts_door, v.cfg.cert_sha256.clone()) {
                    link = serve_link(&v, door, tls_certs.clone(), &fp, rt.handle());
                }
            }
            Err(e) => idn_open_protocol::log::log(&format!(
                "site manager: Voice HTTPS off ({addr}: {e}); handsets need the HTTP port's \
                 tunnel"
            )),
        }
    }
    Ok(Running {
        _kept: Some(kept),
        voice: Some(v),
        _link: link,
        _rt: rt,
        port,
    })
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

/// Voice over IDN's link (§V.14) on the site's door, presenting `certs` (Voice's HTTPS
/// certificate, SHA-256 `fp`); `None` if it can't (logged: handsets then use the WebSocket).
fn serve_link(
    v: &Voice,
    door: &Arc<idn_nat::door::Door>,
    certs: Option<Arc<dyn rustls::server::ResolvesServerCert>>,
    fp: &str,
    rt: &tokio::runtime::Handle,
) -> Option<idn_voice::VoiceLink> {
    let r = certs
        .ok_or_else(|| std::io::Error::other("no certificate"))
        .and_then(|c| v.serve_link(door, c, fp, rt));
    match r {
        Ok(l) => {
            idn_open_protocol::log::log(&format!(
                "site manager: Voice over IDN's link on the door, UDP {} (certificate SHA-256 {})",
                l.port(),
                l.cert_sha256()
            ));
            Some(l)
        }
        Err(e) => {
            idn_open_protocol::log::log(&format!(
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
mod tests {
    use super::Running;

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap()
    }

    /// Voice dropped inside async code (a host's `Handle` dropped in a task, or while a
    /// `#[tokio::test]` unwinds) ends without a panic, as from a plain thread.
    #[test]
    fn dropped_inside_async_code_without_a_panic() {
        let outer = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let r = Running {
            voice: None,
            _link: None,
            _rt: idn_common::runtime::OwnedRuntime::new(runtime()),
            port: None,
            _kept: None,
        };
        outer.block_on(async move { drop(r) });
        drop(Running {
            voice: None,
            _link: None,
            _rt: idn_common::runtime::OwnedRuntime::new(runtime()),
            port: None,
            _kept: None,
        });
    }

    #[test]
    fn the_https_port_follows_the_api_on_both_ip_versions() {
        if idn_common::switches::value("IDN_VOICE_HTTPS").is_some() {
            return;
        }
        let a = crate::config::voice_https(None).unwrap().unwrap();
        assert_eq!(a.port(), idn_common::ports::SITE_VOICE);
        assert!(a.ip().is_unspecified() && a.is_ipv6());
        let a = crate::config::voice_https(Some(30000)).unwrap().unwrap();
        assert_eq!(a.port(), 30001);
        let l = super::bind_tcp("[::]:0".parse().unwrap()).unwrap();
        let port = l.local_addr().unwrap().port();
        assert!(
            std::net::TcpStream::connect(("127.0.0.1", port)).is_ok(),
            "IPv4 too"
        );
    }

    /// A site token for Voice signs its user in with their role now; one for another
    /// audience, a stranger's or a withdrawn one doesn't.
    #[test]
    fn site_tokens_sign_in_the_site_user() {
        use crate::users::{Role, Users};
        use idn_open_protocol::trust::token::Scope;
        let dir = idn_common::testing::TempDir::new("idn-sm-voice-token");
        let a =
            idn_open_protocol::trust::Authority::open(idn_open_protocol::trust::AuthorityConfig {
                state_dir: dir.join("authority"),
                passphrase: Some("voice".into()),
            })
            .unwrap();
        let users = Users::new(&dir);
        users
            .set("ann", Some("a long password"), Some(Role::Viewer))
            .unwrap();
        let tok = |sub: &str, engine: &str| {
            a.issue_token(sub, sub, engine, "*", Scope::Read, 600)
                .unwrap()
                .0
        };
        let ann = tok("ann", crate::tokens::VOICE_APP);
        let u = super::token_user(&a, &users, &ann)
            .unwrap()
            .expect("signed in");
        assert_eq!((u.name.as_str(), u.admin), ("ann", false));
        assert_eq!(u.roles, vec!["viewer".to_owned()]);
        // Her role now, at most the token's: a read token never an administrator's.
        users.set("ann", None, Some(Role::Admin)).unwrap();
        assert!(!super::token_user(&a, &users, &ann).unwrap().unwrap().admin);
        let control = a
            .issue_token(
                "ann",
                "ann",
                crate::tokens::VOICE_APP,
                "*",
                Scope::Control,
                600,
            )
            .unwrap()
            .0;
        assert!(
            super::token_user(&a, &users, &control)
                .unwrap()
                .unwrap()
                .admin
        );
        users.set("ann", None, Some(Role::Viewer)).unwrap();
        assert!(
            !super::token_user(&a, &users, &control)
                .unwrap()
                .unwrap()
                .admin
        );
        assert!(
            super::token_user(&a, &users, &tok("ann", crate::SITE_API))
                .unwrap()
                .is_none()
        );
        // A name the host issued it for (a PC's, a phone's): a viewer, or an operator for
        // `control`, never an administrator.
        let phone = super::token_user(&a, &users, &tok("phone:alice", crate::tokens::VOICE_APP))
            .unwrap()
            .expect("a host's name signs in");
        assert_eq!(phone.name, "phone:alice");
        assert_eq!(phone.roles, vec!["viewer".to_owned()]);
        let pc = a
            .issue_token(
                "app:pc1",
                "app:pc1",
                crate::tokens::VOICE_APP,
                "*",
                Scope::Control,
                600,
            )
            .unwrap()
            .0;
        let pc = super::token_user(&a, &users, &pc).unwrap().unwrap();
        assert_eq!((pc.roles[0].as_str(), pc.admin), ("operator", false));
        assert!(super::token_user(&a, &users, "idn1.x.y").unwrap().is_none());
        // An operator with a control token is an operator in Voice (not more); with read,
        // a viewer.
        users
            .set("dan", Some("a long password"), Some(Role::Operator))
            .unwrap();
        let dan = a
            .issue_token(
                "dan",
                "dan",
                crate::tokens::VOICE_APP,
                "*",
                Scope::Control,
                600,
            )
            .unwrap()
            .0;
        let dan = super::token_user(&a, &users, &dan).unwrap().unwrap();
        assert_eq!((dan.roles[0].as_str(), dan.admin), ("operator", false));
        let dan_read = super::token_user(&a, &users, &tok("dan", crate::tokens::VOICE_APP))
            .unwrap()
            .unwrap();
        assert_eq!(dan_read.roles, vec!["viewer".to_owned()]);
        // A name of Voice's own principals (a handset's, a guest's, a program's) or the
        // API key's: no sign-in, whoever signed it.
        for name in [
            "handset:7",
            "driver:D1",
            "Ann (guest)",
            "Stage (feed)",
            "key:link",
        ] {
            assert!(
                super::token_user(&a, &users, &tok(name, crate::tokens::VOICE_APP))
                    .unwrap()
                    .is_none(),
                "{name}"
            );
        }
    }

    #[test]
    fn phones_are_told_the_host_they_came_by() {
        let host = |h: &str| super::request_host(Some(h));
        assert_eq!(host("Site.Example:29202").as_deref(), Some("site.example"));
        assert_eq!(host("10.0.0.5:29202").as_deref(), Some("10.0.0.5"));
        assert_eq!(host("[2001:DB8::5]:29202").as_deref(), Some("2001:db8::5"));
        assert_eq!(host("2001:db8::5").as_deref(), Some("2001:db8::5"));
        // Link-local IPv6 can't be dialled without its zone: the machine's name instead.
        assert_eq!(host("[fe80::1]:29202"), None);
        assert_eq!(host("[FEBF::1]"), None);
        // Neither a name nor an address.
        assert_eq!(host("foo:bar"), None);
        assert_eq!(host("a:b:c"), None);
        assert_eq!(host("[foo:bar]:29202"), None);
        assert_eq!(host("evil/x"), None);
        assert_eq!(host(""), None);
        assert_eq!(super::request_host(None), None);
        assert_eq!(
            super::with_port("2001:db8::5", 29203),
            "[2001:db8::5]:29203"
        );
        assert_eq!(super::with_port("10.0.0.5", 29203), "10.0.0.5:29203");
        // The origin a request came by on the link component's HTTP port.
        assert_eq!(
            super::reached_origin(Some("Hub.Example.com"), true).as_deref(),
            Some("https://hub.example.com")
        );
        assert_eq!(
            super::reached_origin(Some("10.0.0.5:29200"), false).as_deref(),
            Some("http://10.0.0.5:29200")
        );
        assert_eq!(
            super::reached_origin(Some("[2001:db8::5]"), true).as_deref(),
            Some("https://[2001:db8::5]")
        );
        assert_eq!(super::reached_origin(Some("foo:bar"), true), None);
        assert_eq!(super::reached_origin(None, true), None);
        assert_eq!(
            super::info(None, Some("x"), Some("https://x")),
            serde_json::json!({"enabled": false})
        );
    }

    /// The answer with Voice running: the addresses that work (the origin the request came
    /// by, Voice's HTTPS port at the host it came by, the configured ones; HTTPS off, the
    /// others still), the latency, the talkback channels in order; off once Voice stops.
    #[test]
    fn phones_are_told_where_a_running_voice_is() {
        use serde_json::json;
        use std::sync::Arc;
        let dir = idn_common::testing::TempDir::new("idn-sm-voice-info");
        let rt = runtime();
        let _g = rt.enter();
        let a =
            idn_open_protocol::trust::Authority::open(idn_open_protocol::trust::AuthorityConfig {
                state_dir: dir.join("authority"),
                passphrase: Some("voice".into()),
            })
            .unwrap();
        let parts = super::Parts {
            public_urls: None,
            dir: dir.join("sm"),
            users: Arc::new(crate::users::Users::new(&dir)),
            authority: a,
            logins: Default::default(),
            broker: None,
            backend: None,
            caller: None,
            sessions: None,
            audit: Arc::new(|_: &str, _: &str, _: serde_json::Value| {}),
            trust: Default::default(),
            api_port: None,
            door: None,
        };
        let mut cfg = idn_voice::VoiceConfig::new(dir.join("voice"));
        std::fs::create_dir_all(&cfg.dir).unwrap();
        cfg.urls = vec!["https://hub.example.com/voice".into()];
        let v = idn_voice::Voice::start(cfg, Arc::new(super::SiteHost(parts, Default::default())))
            .unwrap();
        let channel = |name: &str, talkback: bool| {
            let c: idn_voice::model::Channel = serde_json::from_value(json!({"id": 0,
                "name": name, "kind": "walkie", "access": "open", "talkback": talkback}))
            .unwrap();
            v.hub.put_channel(c).unwrap();
        };
        channel("Stage", true);
        channel("Crew", false);
        channel("Booth", true);
        let mut set = v.hub.settings();
        set.latency = idn_voice::model::Latency::Low;
        v.hub.put_settings(set).unwrap();
        let found = |https: bool| super::Found {
            hub: Arc::downgrade(&v.hub),
            https: https.then(|| (29203, Some("AA:BB".to_owned()))),
            urls: v.cfg.urls.clone(),
        };
        // On the LAN API: Voice's HTTPS port at the host it came by, then the configured.
        let lan = super::info(Some(&found(true)), Some("10.0.0.5:29202"), None);
        assert_eq!(lan["enabled"], true);
        assert_eq!(lan["https"], "https://10.0.0.5:29203");
        assert_eq!(lan["cert_sha256"], "AA:BB");
        assert_eq!(
            lan["urls"],
            json!([
                "https://10.0.0.5:29203/voice",
                "https://hub.example.com/voice"
            ])
        );
        assert_eq!(lan["latency"], "low");
        assert_eq!(lan["talkback"], json!(["Stage", "Booth"]));
        assert!(lan.get("link").is_none(), "no link served: {lan}");
        // Through the tunnel to the link component's HTTP port: that origin first, no
        // repeat of the configured one.
        let tunnel = super::info(
            Some(&found(true)),
            Some("hub.example.com"),
            Some("https://hub.example.com"),
        );
        assert_eq!(
            tunnel["urls"],
            json!([
                "https://hub.example.com/voice",
                "https://hub.example.com:29203/voice"
            ])
        );
        // `IDN_VOICE_HTTPS=off`: on, with the addresses that work.
        let off = super::info(
            Some(&found(false)),
            Some("hub.example.com"),
            Some("https://hub.example.com"),
        );
        assert_eq!(off["enabled"], true);
        assert!(off.get("https").is_none(), "{off}");
        assert_eq!(off["urls"], json!(["https://hub.example.com/voice"]));
        // The link component's plain HTTP port reached on the network: not told (a phone
        // would send its token there in the clear first), Voice's HTTPS port instead.
        let plain = super::info(
            Some(&found(true)),
            Some("10.0.0.5:29202"),
            Some("http://10.0.0.5:29202"),
        );
        assert_eq!(
            plain["urls"],
            json!([
                "https://10.0.0.5:29203/voice",
                "https://hub.example.com/voice"
            ])
        );
        // ... but on loopback it never leaves the machine: told first.
        let local = super::info(
            Some(&found(false)),
            Some("127.0.0.1:29202"),
            Some("http://127.0.0.1:29202"),
        );
        assert_eq!(
            local["urls"],
            json!([
                "http://127.0.0.1:29202/voice",
                "https://hub.example.com/voice"
            ])
        );
        // An unusable Host: the machine's name, never the header's text.
        let odd = super::info(Some(&found(true)), Some("foo:bar"), None);
        let name = idn_open_protocol::discovery::hostname().to_lowercase();
        assert_eq!(odd["https"], format!("https://{name}:29203"));
        // Voice stopped: off (once its tick thread, which holds it a moment each quarter
        // second, has let go).
        let kept = found(true);
        drop(v);
        let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while super::info(Some(&kept), Some("x"), None)["enabled"] == true {
            assert!(std::time::Instant::now() < end, "Voice let go");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// The "where is Voice" routes take a token for Voice: a site user's valid one; not one
    /// for another audience, a named machine, a withdrawn one; and a token for Voice can't
    /// be asked for a named machine.
    #[test]
    fn a_voice_token_reads_where_voice_is() {
        use crate::users::{Role, Users};
        use idn_open_protocol::trust::token::Scope;
        let dir = idn_common::testing::TempDir::new("idn-sm-voice-token-ok");
        let a =
            idn_open_protocol::trust::Authority::open(idn_open_protocol::trust::AuthorityConfig {
                state_dir: dir.join("authority"),
                passphrase: Some("voice".into()),
            })
            .unwrap();
        let users = Users::new(&dir);
        users
            .set("ann", Some("a long password"), Some(Role::Operator))
            .unwrap();
        let tok = |sub: &str, engine: &str, machine: &str| {
            a.issue_token(sub, sub, engine, machine, Scope::Read, 600)
                .unwrap()
                .0
        };
        let voice = tok("ann", crate::tokens::VOICE_APP, "*");
        assert!(super::voice_token_ok(&a, &users, &voice));
        assert!(!super::voice_token_ok(
            &a,
            &users,
            &tok("ann", crate::SITE_API, "*")
        ));
        assert!(!super::voice_token_ok(&a, &users, &tok("ann", "desk", "*")));
        assert!(!super::voice_token_ok(
            &a,
            &users,
            &tok("ann", crate::tokens::VOICE_APP, "ab12")
        ));
        assert!(!super::voice_token_ok(&a, &users, "not a token"));
        let named = serde_json::json!({"aud": {"engine": crate::tokens::VOICE_APP,
            "machine": "ab12"}, "scope": "read"});
        assert!(crate::tokens::Ask::parse(&named).is_err());
        // Withdrawn (her "not before" set): no longer.
        crate::tokens::withdraw_on(&a, &dir, "ann").unwrap();
        assert!(!super::voice_token_ok(&a, &users, &voice));
    }

    /// Origins a credential may go to: HTTPS anywhere, plain HTTP on loopback only.
    #[test]
    fn credentials_go_to_https_or_loopback_origins() {
        for ok in [
            "https://hub.example.com",
            "https://10.0.0.5:29202",
            "http://127.0.0.1:29202",
            "http://localhost:29202",
            "http://[::1]:29202",
            "http://[::1]",
        ] {
            assert!(super::safe_origin(ok), "{ok}");
        }
        for bad in [
            "http://10.0.0.5:29202",
            "http://hub.example.com",
            "http://[2001:db8::5]:29202",
            "http://localhost.evil.example",
            "ftp://127.0.0.1",
        ] {
            assert!(!super::safe_origin(bad), "{bad}");
        }
    }

    #[test]
    fn handsets_are_told_the_public_addresses() {
        assert_eq!(
            super::voice_urls(
                "wss://hub.example.com/idn/link, idn://hub.example.com:29206,ws://10.0.0.5:8080/idn/link"
            ),
            vec![
                "https://hub.example.com/voice",
                "http://10.0.0.5:8080/voice"
            ]
        );
        assert!(super::voice_urls("").is_empty());
    }
}
