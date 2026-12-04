//! IDN Voice in the Site Manager (idn-site-manager.md §SM.12, idn-voice.md §V.1): one
//! Voice per Site Manager, however it runs. Its HTTP API and WebSocket at `/voice` on the
//! HTTP port when the link component serves one (through a tunnel too), and over HTTPS on
//! a port of its own (`IDN_VOICE_HTTPS`, 29203) with a certificate of its own, for
//! handsets on the site's network (§V.13.2); over IDN's link (QUIC) on UDP at the same
//! address, for handsets that change networks (§V.14); WebRTC on UDP 29207
//! (`IDN_VOICE_UDP`); a loopback port of plain HTTP for IEM feeds. No web page (no UIs):
//! the API only. Its users are the site's (§SM.3.1), its audit and MQTT the site's.

use crate::users::{Role, Users};
use axum::http::HeaderMap;
use idn_common::switches;
use idn_open_protocol::web::{Logins, TrustedProxies};
use idn_voice::{Host, LoginRefused, User, Voice, VoiceConfig};
use std::path::PathBuf;
use std::sync::Arc;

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
}

/// Voice's view of the Site Manager. (The API's state only weakly: Voice's tasks never
/// hold it up, or the last of it could go on Voice's own threads as Voice shut down.)
struct SiteHost(Parts);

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

impl Host for SiteHost {
    fn session_user(&self, h: &HeaderMap) -> Option<User> {
        // A program (the API key, a named key) or a person with an access token.
        if let Some((role, name)) = self.caller(h) {
            return Some(user(&name, role));
        }
        // The Site Manager API's session.
        let state = self.0.sessions.as_ref()?.upgrade()?;
        let id = idn_open_protocol::web::cookie(h, "idn_site")?;
        let name = state.sessions.user(Some(id))?;
        let role = self.0.users.role(&name)?;
        Some(user(&name, role))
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
    /// Voice over IDN's link (§V.14), if its UDP port was free: stops when dropped.
    _link: Option<idn_voice::VoiceLink>,
    /// Held: Voice's tasks run on it and end with it. (Dropped last.)
    _rt: crate::OwnedRuntime,
    /// Its HTTPS port, when it serves one.
    pub port: Option<u16>,
}

impl Running {
    /// Its routes (the API and the WebSocket), to mount at `/voice` on the HTTP port.
    pub(crate) fn router(&self) -> Option<axum::Router> {
        self.voice.as_ref().map(Voice::router)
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

fn start_inner(parts: Parts) -> std::io::Result<Running> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("idn-voice")
        .enable_all()
        .build()?;
    let mut cfg = VoiceConfig::new(parts.dir.join("voice"));
    std::fs::create_dir_all(&cfg.dir)?;
    cfg.udp = idn_voice::udp_setting(switches::value("IDN_VOICE_UDP").as_deref(), cfg.udp);
    // The API and its WebSocket only: no pages (the application is the UI).
    cfg.pages = false;
    cfg.codec = codec();
    // IEM feeds reach it on loopback, plain HTTP.
    let local = std::net::TcpListener::bind("127.0.0.1:0")?;
    cfg.feed_url = Some(format!("ws://{}/voice/ws", local.local_addr()?));
    // Handsets (§V.13) are told the site's public addresses too: those machines are given
    // (`IDN_PUBLIC_URLS`), as Voice's (`wss://hub.example.com/idn/link` →
    // `https://hub.example.com/voice`).
    for u in voice_urls(&switches::value("IDN_PUBLIC_URLS").unwrap_or_default()) {
        if !cfg.urls.contains(&u) {
            cfg.urls.push(u);
        }
    }
    // HTTPS of its own for handsets on the site's network (a credential never crosses it
    // in the clear): a self-signed certificate made once in Voice's folder (so the site's
    // backup carries it), its SHA-256 what handsets pin.
    let https = https_setting(switches::value("IDN_VOICE_HTTPS").as_deref(), parts.api_port);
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
        Voice::start_with_store(cfg, kv, Arc::new(SiteHost(parts)))?
    };
    v.serve_local(local, rt.handle())?;
    let mut port = None;
    let mut link = None;
    if let (Some(addr), Some(tls)) = (https, tls) {
        match std::net::TcpListener::bind(addr).and_then(|l| {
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
                // The link at the HTTPS port's address (the link takes its TCP port's
                // number; `IDN_VOICE_HTTPS=off` turns both off).
                link = serve_link(&v, std::net::SocketAddr::new(addr.ip(), p), rt.handle());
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
        _rt: crate::OwnedRuntime::new(rt),
        port,
    })
}

/// `idn-codec` for IEM feeds: in IDN's programs folder, else beside this program (a Docker
/// image has none).
fn codec() -> Option<PathBuf> {
    let name = if cfg!(windows) {
        "idn-codec.exe"
    } else {
        "idn-codec"
    };
    idn_common::supervisor::programs_dir()
        .map(|d| d.join(name))
        .filter(|p| p.exists())
        .or_else(|| {
            std::env::current_exe()
                .ok()
                .map(|e| e.with_file_name(name))
                .filter(|p| p.exists())
        })
}

/// `IDN_VOICE_HTTPS` as set: `ADDR:PORT`, a bare `PORT` (every address) or off; unset,
/// every address on the API's port plus one (`api_port`; none: 29203).
fn https_setting(v: Option<&str>, api_port: Option<u16>) -> Option<std::net::SocketAddr> {
    let port = api_port
        .and_then(|p| p.checked_add(1))
        .unwrap_or(idn_common::ports::SITE_VOICE);
    let default = std::net::SocketAddr::from(([0, 0, 0, 0], port));
    let Some(v) = v.map(str::trim).filter(|v| !v.is_empty()) else {
        return Some(default);
    };
    if idn_common::switches::says_off(v) {
        return None;
    }
    if let Ok(a) = v.parse() {
        return Some(a);
    }
    if let Ok(p) = v.parse::<u16>() {
        return Some(std::net::SocketAddr::from(([0, 0, 0, 0], p)));
    }
    idn_open_protocol::log::log(&format!(
        "IDN_VOICE_HTTPS={v:?}: not ADDR:PORT, PORT or off; {default} kept"
    ));
    Some(default)
}

/// Voice over IDN's link (§V.14) on UDP `at`, with a link key of Voice's own
/// (`voice/link.key`: made once, the site's backup carries it, so handsets' pins hold);
/// `None` if it can't (logged: handsets then use the WebSocket).
fn serve_link(
    v: &Voice,
    at: std::net::SocketAddr,
    rt: &tokio::runtime::Handle,
) -> Option<idn_voice::VoiceLink> {
    let r = idn_open_protocol::link::LinkConfig::in_dir(&v.cfg.dir)
        .and_then(|link| v.serve_link(at, &link, rt));
    match r {
        Ok(l) => {
            idn_open_protocol::log::log(&format!(
                "site manager: Voice over IDN's link on UDP {} (certificate SHA-256 {})",
                l.port(),
                l.cert_sha256()
            ));
            Some(l)
        }
        Err(e) => {
            idn_open_protocol::log::log(&format!(
                "site manager: Voice's link off (UDP {at}: {e}); handsets use the WebSocket"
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
            _rt: crate::OwnedRuntime::new(runtime()),
            port: None,
            _kept: None,
        };
        outer.block_on(async move { drop(r) });
        drop(Running {
            voice: None,
            _link: None,
            _rt: crate::OwnedRuntime::new(runtime()),
            port: None,
            _kept: None,
        });
    }

    #[test]
    fn the_https_port_is_set_or_off() {
        assert_eq!(
            super::https_setting(None, None).map(|a| a.port()),
            Some(idn_common::ports::SITE_VOICE)
        );
        assert_eq!(super::https_setting(Some("off"), None), None);
        assert_eq!(
            super::https_setting(Some("29230"), Some(30000)).map(|a| a.port()),
            Some(29230)
        );
        assert_eq!(
            super::https_setting(Some("127.0.0.1:9443"), None),
            Some("127.0.0.1:9443".parse().unwrap())
        );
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
