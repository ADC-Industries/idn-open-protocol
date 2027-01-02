//! IDN Voice (spec/extensions/idn-voice.md): voice channels (IEM, Walkie-Talkie), calls and
//! instant talk between users, text messages and recordings, for both Site Managers. The
//! server forwards each talker's Opus packets to the others, unchanged (it never mixes),
//! over the control WebSocket, or over IDN's link (QUIC on the site's door,
//! [`Voice::serve_link`]).
//!
//! A Site Manager embeds it: [`Voice::start`] with its folder and a [`Host`] (its users,
//! logins, audit, MQTT), or [`Voice::start_with_store`] to keep its tables in a store the
//! Site Manager gives it (a schema of its Postgres), then mounts [`Voice::router`] (at `/voice` on the link's HTTP
//! port, and over HTTPS on a port of its own).
//!
//! Recorded sound stays in Voice's folder, or goes to a bucket the host gives it
//! ([`VoiceConfig::recordings`], [`ClipStore`]).

pub mod analyse;
pub mod clips;
pub mod data;
#[cfg(feature = "opus")]
pub mod export;
pub mod feeds;
pub mod http;
pub mod hub;
pub mod link;
pub mod model;
pub mod ogg;
mod pushes;
pub mod record;
mod session;
pub mod store;
pub mod transcripts;
mod web;
pub mod ws;

pub use clips::{
    ClipFuture, ClipPlaces, ClipSettings, ClipSize, ClipStatus, ClipStore, ClipsConfig,
    MemoryClips, Recordings,
};
pub use data::{
    DataAnswer, DataDelivery, DataFrom, DataHost, DataPushed, DataReply, DataRequest, PushState,
    SessionEvent,
};
pub use link::{LinkName, LinkOffer, VoiceLink};
pub use store::ClipPlace;
pub use transcripts::{
    OpenPcm, Pcm, TranscribeJob, Transcriber, TranscriberModel, Transcript, TranscriptSegment,
};

use idn_common::code::Refusal;
use idn_common::switches;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// A site user as the Site Manager knows them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct User {
    pub name: String,
    pub roles: Vec<String>,
    pub admin: bool,
}

impl User {
    /// A site user with one role (`role` as the edition names it), an administrator when
    /// `admin`: how both Site Managers' hosts make theirs (refactor 2026-12-02).
    pub fn with_role(name: &str, role: &str, admin: bool) -> User {
        User {
            name: name.to_owned(),
            roles: vec![role.to_owned()],
            admin,
        }
    }
}

/// The site's users for [`Host::users`]: each of `list` (name, role) as `user` makes it,
/// and the built-in administrator (`admin_role`) added when none is named `admin` (it
/// can log in without being listed). Both Site Managers' hosts had this copy (refactor
/// 2026-12-02); each keeps its own role mapping in `user`.
pub fn site_users<R>(
    list: impl IntoIterator<Item = (String, R)>,
    admin_role: R,
    user: impl Fn(&str, R) -> User,
) -> Vec<User> {
    let mut out: Vec<User> = list.into_iter().map(|(n, r)| user(&n, r)).collect();
    if !out.iter().any(|u| u.name == "admin") {
        out.push(user("admin", admin_role));
    }
    out
}

/// Why [`Host::login`] refused: core's, as the Site Managers' limiters give it
/// (`Logins::check_as`; refactor 2026-12-02).
pub use idn_web::LoginRefused;

/// What Voice asks of the Site Manager it runs in. Handsets (§V.13) need nothing more of
/// it: their records and credentials are Voice's own.
pub trait Host: Send + Sync + 'static {
    /// The site user a request's own Site Manager session (its cookie) belongs to.
    fn session_user(&self, headers: &axum::http::HeaderMap) -> Option<User>;
    /// A site user's name and password checked, from `from` (counted as a login): the
    /// user, or why not.
    fn login(
        &self,
        name: &str,
        password: &str,
        from: std::net::IpAddr,
    ) -> Result<User, LoginRefused>;
    /// The site's users (Auth lists, the people to call).
    fn users(&self) -> Vec<User>;
    /// Into the Site Manager's audit.
    fn audit(&self, who: &str, action: &str, detail: serde_json::Value);
    /// Onto the site's MQTT under `idn/site/voice/` (§V.10): `presence` (retained),
    /// `messages/CHANNEL`, `events`. Nothing by default.
    fn publish(&self, _topic: &str, _body: &serde_json::Value, _retain: bool) {}
    /// Whether a plain-HTTP connection from `peer` is a proxy of this Site Manager's (its
    /// tunnel), whose `X-Forwarded-Proto: https` is then believed: handset credentials
    /// cross only HTTPS (§V.13.2). None by default.
    fn trusted_proxy(&self, _peer: std::net::IpAddr) -> bool {
        false
    }
    /// Whether a request's credential is the site's program (the Site Manager's API key), not
    /// a person's sign-in: its session is then not ended for a user missing from
    /// [`Host::users`] (the program's user, e.g. `api`, is no site account). None by
    /// default.
    fn is_program(&self, _headers: &axum::http::HeaderMap) -> bool {
        false
    }
    /// Whether the host's own session a person signed in with
    /// ([`session_user`](Self::session_user), the same headers) still holds: asked every few
    /// seconds while their Voice session lasts, which ends once it doesn't (logged out, past
    /// its time). A host that may be unable to tell for a moment (its users unreadable)
    /// answers for the session alone. By default: whether it still signs somebody in.
    fn still_signed_in(&self, headers: &axum::http::HeaderMap) -> bool {
        self.session_user(headers).is_some()
    }
    /// A stamp of a site user's password as stored now ([`password_stamp`] of its hash),
    /// `None` for no such user or no password: Voice's own logins and the live sessions of
    /// a signed-in user end when it changes (a password changed or reset in the Site
    /// Manager; they outlasted it, wide run 2026-12-03). `None` for everyone by default.
    fn password_stamp(&self, _name: &str) -> Option<u64> {
        None
    }
    /// The site user a Site Manager site token (`idn1.…`, audience engine `app:voice`,
    /// any machine) signs in, as the site has them now (their current roles); `None` for
    /// a token not valid now (malformed, another site's or engine's, expired, withdrawn)
    /// or whose user is gone. Asked when a session signs in with one (the link's `auth`
    /// frame, the WebSocket's `Authorization: Bearer`) and again every few seconds while
    /// it lasts: `None` then ends the session. None by default.
    fn site_token(&self, _token: &str) -> Option<User> {
        None
    }
    /// Whether what the host says of the site's users still holds. `false`: it couldn't ask the
    /// site for longer than it may be believed (Voice as a program of its own, the Site
    /// Manager away): the sessions of site users and of the site's program end, their logins
    /// are kept for when it is there again. Handsets and a program's people are Voice's own:
    /// they stay. `true` by default.
    fn vouches(&self) -> bool {
        true
    }
    /// Why nobody new can sign in with what only the site can check (a name and password, a
    /// program's key), while it can't be asked; `None`: it can. None by default.
    fn sign_in_closed(&self) -> Option<Refusal> {
        None
    }
    /// Why it can't be told now whose a request's credentials are, after
    /// [`session_user`](Self::session_user) or [`is_program`](Self::is_program) said nobody's:
    /// the site can't be asked, or didn't answer in time. Whoever comes with them keeps them and
    /// tries again. `None`: they are nobody's. None by default.
    fn unanswered(&self, _headers: &axum::http::HeaderMap) -> Option<Refusal> {
        None
    }
    /// How the host stands with the site, for the state (`GET /api/status`'s `site`); `None`:
    /// it is the site's own Site Manager. None by default.
    fn site_state(&self) -> Option<serde_json::Value> {
        None
    }
    /// This server's addresses for handsets the host knows now, after
    /// [`VoiceConfig::urls`] (the Site Manager's public addresses and its tunnel's, as
    /// `https://HOST/voice`): asked each time handsets are told. None by default.
    fn public_urls(&self) -> Vec<String> {
        Vec::new()
    }
    /// Where the door Voice's link is served on is reached from outside now (`host:port`,
    /// the port as forwarded, which may not be the door's own: the Site Manager's public
    /// QUIC addresses and the router's mapping, as machines are told them): among the
    /// link's addresses handsets are told (§V.14), in place of a configured host's at the
    /// door's port. Asked each second and when handsets are told. None by default.
    fn link_addrs(&self) -> Vec<String> {
        Vec::new()
    }
}

/// Whether `t` has the form of a Site Manager site token (`idn1.…`), for
/// [`Host::site_token`].
pub(crate) fn is_site_token(t: &str) -> bool {
    t.starts_with(idn_open_protocol::trust::token::PREFIX)
}

/// A stamp of a stored password (its hash, or the file holding it) for
/// [`Host::password_stamp`]: equal while it stays, different once it is set again (a new
/// salt each time). Never shown; kept in memory, and by a Voice server of its own in a file
/// of its account's alone.
pub fn password_stamp(stored: &[u8]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    stored.hash(&mut h);
    h.finish()
}

/// Where Voice keeps things and listens.
#[derive(Debug, Clone)]
pub struct VoiceConfig {
    /// Its folder (`voice/` in the Site Manager's).
    pub dir: PathBuf,
    /// The path the router is mounted at (`/voice`), for links in the page.
    pub base: String,
    /// `idn-codec` for IEM feeds (§V.9), if this Site Manager has it.
    pub codec: Option<PathBuf>,
    /// How feeds reach this server (e.g. `ws://127.0.0.1:8080/voice/ws`).
    pub feed_url: Option<String>,
    /// The endpoint of the IDN Node the feeds and talk sources use (their `IDN_NODE`), when
    /// it isn't where programs look by themselves: a Node in the same program, on an
    /// endpoint of its own. `None`: as this program's environment says.
    pub node: Option<String>,
    /// The SHA-256 of the certificate clients see (`AA:BB:…`), told to handsets at
    /// enrolment and in their QR code to pin (§V.13): the host's own certificate (IDN
    /// Media: the panel's), else `IDN_VOICE_CERT_SHA256` (a proxy's in front); `None`:
    /// plain HTTP or a certificate from a public authority (a tunnel's).
    pub cert_sha256: Option<String>,
    /// Addresses of this server for handsets (`https://voice.example.com/voice`): in
    /// their enrolment answer after the one they came by, and the first is the QR code's
    /// unless the request names one. `IDN_VOICE_URLS`, comma-separated.
    pub urls: Vec<String>,
    /// Other origins whose pages may use this Voice (`https://app.example.com`): a request
    /// or a WebSocket with an `Origin` header is taken from the site's own pages and these
    /// alone; one without (an app, a handset, a program) as ever. Changed while Voice runs
    /// by [`Voice::set_origins`]. `IDN_VOICE_ORIGINS`, comma-separated.
    pub origins: Vec<String>,
    /// The name its log lines start with (`[name] voice: …`), when several Voices run in
    /// one process; `None`: no prefix.
    pub log_name: Option<String>,
    /// Where recorded sound is kept: in its folder's `rec/` (the default), or sent to a
    /// bucket once each talk has ended.
    pub recordings: Recordings,
    /// How the places earlier recordings were put in are opened, with any
    /// [`recordings`](Self::recordings): each is read and removed where it lies. `None`:
    /// only the bucket in use is known.
    pub places: Option<ClipPlaces>,
    /// The longest time range one export of recordings may cover ([`EXPORT_MAX_RANGE`]).
    pub export_max_range: Duration,
    /// The longest sound one export may make ([`EXPORT_MAX_SOUND`]): in `real` mode the
    /// range's first talk to its last talk's end, gaps and all.
    pub export_max_sound: Duration,
    /// The most recordings one export may name by their ids ([`EXPORT_MAX_IDS`]).
    pub export_max_ids: usize,
    /// How messages, recordings' entries and SOS records the store can't take now are
    /// kept and tried again.
    pub writes: store::WriteSettings,
    /// While the site's settings can't be read, they are tried again this often
    /// ([`SETTINGS_RETRY`]).
    pub settings_retry: Duration,
}

/// [`VoiceConfig::settings_retry`]'s default: 30 seconds.
pub const SETTINGS_RETRY: Duration = Duration::from_secs(30);

/// [`VoiceConfig::export_max_range`]'s default: 4 hours.
pub const EXPORT_MAX_RANGE: Duration = Duration::from_secs(4 * 3600);
/// [`VoiceConfig::export_max_sound`]'s default: 2 hours.
pub const EXPORT_MAX_SOUND: Duration = Duration::from_secs(2 * 3600);
/// [`VoiceConfig::export_max_ids`]'s default.
pub const EXPORT_MAX_IDS: usize = 1000;

/// One log line of a Voice, after its name when it has one ([`VoiceConfig::log_name`]).
pub(crate) fn log_as(name: Option<&str>, msg: &str) {
    idn_open_protocol::log::log(&idn_open_protocol::log::named_line(name, msg));
}

impl VoiceConfig {
    pub fn new(dir: PathBuf) -> Self {
        VoiceConfig {
            dir,
            base: "/voice".into(),
            codec: None,
            feed_url: None,
            node: None,
            cert_sha256: switches::value("IDN_VOICE_CERT_SHA256")
                .and_then(|v| model::cert_fingerprint_text(&v)),
            urls: urls_setting(switches::value("IDN_VOICE_URLS").as_deref()),
            origins: switches::value("IDN_VOICE_ORIGINS")
                .unwrap_or_default()
                .split(',')
                .map(|o| o.trim().to_owned())
                .filter(|o| !o.is_empty())
                .collect(),
            log_name: None,
            recordings: Recordings::Database,
            places: None,
            export_max_range: EXPORT_MAX_RANGE,
            export_max_sound: EXPORT_MAX_SOUND,
            export_max_ids: EXPORT_MAX_IDS,
            writes: store::WriteSettings::default(),
            settings_retry: SETTINGS_RETRY,
        }
    }
}

/// Guests from other origins: refused. A guest's WebSocket opened by a page of an origin
/// that is neither the site's own nor in [`VoiceConfig::origins`] is refused, as a signed-in
/// one is. (Any web page a visitor of the site's network opened could join its guest
/// channels.) `false`: guests are taken from any page.
pub const GUESTS_FROM_OTHER_ORIGINS_REFUSED: bool = true;

/// An origin as it is compared: `scheme://host[:port]` in lower case, without a trailing
/// `/` or the scheme's own port. `None`: it isn't one (`null`, a path, no scheme).
pub fn origin_form(o: &str) -> Option<String> {
    let o = o.trim().to_ascii_lowercase();
    let o = o.strip_suffix('/').unwrap_or(&o);
    let (scheme, host) = o.split_once("://")?;
    let bad = |c: char| c.is_whitespace() || matches!(c, '/' | '*' | '?' | '#' | '@');
    if scheme.is_empty() || host.is_empty() || o.contains(['*', ',']) || host.contains(bad) {
        return None;
    }
    let own_port = match scheme {
        "https" => ":443",
        "http" => ":80",
        _ => "",
    };
    let host = match own_port {
        "" => host,
        p => host.strip_suffix(p).unwrap_or(host),
    };
    Some(format!("{scheme}://{host}"))
}

/// `IDN_VOICE_URLS` as set: each `http://` or `https://` address, without a trailing `/`.
pub fn urls_setting(v: Option<&str>) -> Vec<String> {
    v.unwrap_or_default()
        .split(',')
        .map(|u| u.trim().trim_end_matches('/').to_owned())
        .filter(|u| u.starts_with("https://") || u.starts_with("http://"))
        .collect()
}

/// Voice's own HTTPS (handsets on the site's network, one WebSocket each): connections at
/// once in all, and from one address (IPv6: one /64).
pub const HTTPS_CONNECTIONS: usize = 1024;
pub const HTTPS_PER_ADDRESS: usize = 32;
/// A TLS handshake not finished by then: dropped.
pub const HTTPS_HANDSHAKE: Duration = Duration::from_secs(10);
/// A request's headers not whole by then (from the connection's start, or the last answer):
/// its connection closed. (Its body has a time of its own, at whatever port Voice is:
/// `http::BODY_WITHIN`.)
pub const HTTPS_HEADERS: Duration = Duration::from_secs(10);
/// A connection with no byte read or written for this long is closed, its slot free
/// again: one that finished TLS and then sent nothing, or sat idle between requests, held
/// it for ever. A WebSocket leaves this watch once upgraded, so a live
/// session is never cut by it.
pub const HTTPS_IDLE: Duration = Duration::from_secs(60);

/// When a connection's bytes last moved, either way (ms since `start`).
struct Seen {
    start: tokio::time::Instant,
    last_ms: AtomicU64,
}

impl Seen {
    fn new() -> Arc<Seen> {
        Arc::new(Seen {
            start: tokio::time::Instant::now(),
            last_ms: AtomicU64::new(0),
        })
    }

    fn moved(&self) {
        let ms = self.start.elapsed().as_millis() as u64;
        self.last_ms.store(ms, Ordering::Relaxed);
    }

    fn last(&self) -> tokio::time::Instant {
        self.start + Duration::from_millis(self.last_ms.load(Ordering::Relaxed))
    }

    /// Returns once nothing has moved for `idle`.
    async fn quiet(&self, idle: Duration) {
        loop {
            let at = self.last() + idle;
            if tokio::time::Instant::now() >= at {
                return;
            }
            tokio::time::sleep_until(at).await;
        }
    }
}

/// `io` with each byte read or written noted in `seen`.
struct Watched<T> {
    io: T,
    seen: Arc<Seen>,
}

impl<T: AsyncRead + Unpin> AsyncRead for Watched<T> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        let before = buf.filled().len();
        let r = Pin::new(&mut this.io).poll_read(cx, buf);
        if buf.filled().len() > before {
            this.seen.moved();
        }
        r
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for Watched<T> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        let r = Pin::new(&mut this.io).poll_write(cx, buf);
        if matches!(&r, Poll::Ready(Ok(n)) if *n > 0) {
            this.seen.moved();
        }
        r
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        let r = Pin::new(&mut this.io).poll_write_vectored(cx, bufs);
        if matches!(&r, Poll::Ready(Ok(n)) if *n > 0) {
            this.seen.moved();
        }
        r
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_shutdown(cx)
    }
}

/// A running Voice server. Cheap to clone.
#[derive(Clone)]
pub struct Voice {
    pub hub: Arc<hub::Hub>,
    pub cfg: Arc<VoiceConfig>,
    pub(crate) logins: Arc<http::Logins>,
    pub(crate) feeds: Arc<feeds::Feeds>,
    /// The certificate made after the start ([`Voice::set_cert_sha256`]).
    pub(crate) late_cert: Arc<std::sync::OnceLock<String>>,
}

impl Voice {
    /// The SHA-256 of the certificate clients see: [`VoiceConfig::cert_sha256`], or the one
    /// said since ([`set_cert_sha256`](Self::set_cert_sha256)).
    pub fn cert_sha256(&self) -> Option<&str> {
        let late = self.late_cert.get().map(String::as_str);
        late.or(self.cfg.cert_sha256.as_deref())
    }

    /// The certificate clients see has the SHA-256 `fp` (`AA:BB:…`): for a host that couldn't
    /// make it before Voice started. Once: a later call changes nothing.
    pub fn set_cert_sha256(&self, fp: &str) {
        let _ = self.late_cert.set(fp.to_owned());
    }

    /// Pages of these origins may use this Voice from now on, in place of those of
    /// [`VoiceConfig::origins`]. `Err`: one of them isn't an origin
    /// (`https://app.example.com`), nothing changed.
    pub fn set_origins(&self, origins: &[String]) -> Result<(), String> {
        self.hub.list_origins(origins)
    }

    /// The addresses handsets are told: [`VoiceConfig::urls`], then the host's
    /// ([`Host::public_urls`]), each once.
    pub fn urls(&self) -> Vec<String> {
        let mut out = self.cfg.urls.clone();
        for u in self.hub.host.public_urls() {
            if !out.contains(&u) {
                out.push(u);
            }
        }
        out
    }

    /// Opens its store (`voice.redb` in its folder) and starts the quarter-second tick,
    /// the clean-up and the IEM feeds.
    pub fn start(cfg: VoiceConfig, host: Arc<dyn Host>) -> std::io::Result<Voice> {
        let store = store::Store::open_with(&cfg.dir, cfg.log_name.clone(), cfg.writes.clone())?;
        Voice::start_on(cfg, store, host)
    }

    /// [`start`](Self::start) keeping what Voice keeps in a store the host program gives
    /// it (its Postgres: `Backend::sibling(…, "voice")`, idn-store.md §ST.8); the
    /// recordings stay files in `cfg.dir` (or go to the bucket [`VoiceConfig::recordings`]
    /// names).
    pub fn start_with_store(
        cfg: VoiceConfig,
        kv: idn_store::Store,
        host: Arc<dyn Host>,
    ) -> std::io::Result<Voice> {
        let store = store::Store::open_store_with(
            kv,
            Some(&cfg.dir),
            cfg.log_name.clone(),
            cfg.writes.clone(),
        )?;
        Voice::start_on(cfg, store, host)
    }

    fn start_on(
        cfg: VoiceConfig,
        store: store::Store,
        host: Arc<dyn Host>,
    ) -> std::io::Result<Voice> {
        let hub = hub::Hub::with_recordings(
            store,
            cfg.dir.clone(),
            host,
            cfg.log_name.clone(),
            cfg.recordings.clone(),
            cfg.places.clone(),
        )?;
        hub.set_origins(
            cfg.origins
                .iter()
                .filter_map(|o| {
                    let form = origin_form(o);
                    if form.is_none() {
                        log_as(
                            cfg.log_name.as_deref(),
                            &format!("voice: not an origin, left out: {o}"),
                        );
                    }
                    form
                })
                .collect(),
        );
        let cfg = Arc::new(cfg);
        let v = Voice {
            feeds: feeds::Feeds::new(cfg.clone()),
            hub,
            cfg,
            logins: Arc::new(http::Logins::default()),
            late_cert: Arc::default(),
        };
        // (Threads, not tasks: a Site Manager may build its routes before its runtime runs.)
        // (Weak: the thread ends once the Site Manager lets Voice go.)
        let weak = Arc::downgrade(&v.hub);
        let feeds = Arc::downgrade(&v.feeds);
        let settings_retry = v.cfg.settings_retry;
        std::thread::Builder::new()
            .name("idn-voice-tick".into())
            .spawn(move || {
                let mut n = 0u64;
                let mut settings_tried = std::time::Instant::now();
                loop {
                    std::thread::sleep(Duration::from_millis(250));
                    let Some(h) = weak.upgrade() else { return };
                    h.guarded("the tick", || h.tick());
                    // Each second: where the host's door is reached from outside.
                    if n.is_multiple_of(4) {
                        h.guarded("the host's addresses", || h.follow_link_addrs());
                    }
                    if h.settings_error().is_some() && settings_tried.elapsed() >= settings_retry {
                        settings_tried = std::time::Instant::now();
                        h.guarded("reading the settings again", || {
                            h.read_settings_again();
                            // (Read now: they may have voice off.)
                            if h.settings_error().is_none()
                                && let Some(f) = feeds.upgrade()
                            {
                                f.sync(|| h.feed_channels());
                            }
                        });
                    }
                    n += 1;
                }
            })?;
        v.hub.start_cleaner()?;
        v.sync_feeds();
        Ok(v)
    }

    /// The transcriber recordings' transcripts are made with from now on (§V.7), none for
    /// none (the calls that make one then answer 501). Jobs in Voice's queue go to it;
    /// those handed to the one before run to their end there. It may wait on Voice's store:
    /// call it off the runtime's threads (at the start, or in `spawn_blocking`).
    pub fn set_transcriber(&self, transcriber: Option<Arc<dyn Transcriber>>) {
        self.hub.transcripts.set(transcriber);
    }

    /// The HTTP routes: the WebSocket, logins, the administration and program API.
    pub fn router(&self) -> axum::Router {
        http::router(self.clone())
    }

    /// Serves the routes at their base path over plain HTTP on `listener`, on `rt`: for
    /// programs on this machine (IEM feeds) where the HTTPS port's certificate is the
    /// site's own. Bind it to loopback.
    pub fn serve_local(
        &self,
        listener: std::net::TcpListener,
        rt: &tokio::runtime::Handle,
    ) -> std::io::Result<()> {
        listener.set_nonblocking(true)?;
        let app = axum::Router::new().nest_service(&self.cfg.base, self.router());
        rt.spawn(async move {
            let Ok(l) = tokio::net::TcpListener::from_std(listener) else {
                return;
            };
            use axum::serve::ListenerExt;
            let l = l.tap_io(|tcp| {
                let _ = tcp.set_nodelay(true);
            });
            let _ = axum::serve(
                l,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await;
        });
        Ok(())
    }

    /// Serves the routes at their base path over HTTPS on `listener` (IDN Site Manager:
    /// port 29203 with its own certificate), on `rt`. HTTP/1.1 (WebSockets upgrade there).
    /// At most [`HTTPS_CONNECTIONS`] connections at once, [`HTTPS_PER_ADDRESS`] from one
    /// address (IPv6: one /64); the TLS handshake within [`HTTPS_HANDSHAKE`], a request's
    /// headers within [`HTTPS_HEADERS`]; closed after
    /// [`HTTPS_IDLE`] with nothing either way.
    pub fn serve_tls(
        &self,
        listener: std::net::TcpListener,
        tls: Arc<rustls::ServerConfig>,
        rt: &tokio::runtime::Handle,
    ) -> std::io::Result<()> {
        let base = &self.cfg.base;
        let app = axum::Router::new()
            .nest_service(base, self.router())
            .layer(axum::Extension(http::OverTls));
        serve_https(
            listener,
            tls,
            app,
            (HTTPS_CONNECTIONS, HTTPS_PER_ADDRESS),
            rt,
        )
    }
}

/// Serves `app` over HTTPS on `listener`, on `rt`, with Voice's limits of time
/// ([`Voice::serve_tls`]): at most `most` connections at once and `per_address` from one
/// address (`(most, per_address)`). Each request carries its connection's
/// [`ConnectInfo`](axum::extract::ConnectInfo).
pub fn serve_https(
    listener: std::net::TcpListener,
    tls: Arc<rustls::ServerConfig>,
    app: axum::Router,
    (most, per_address): (usize, usize),
    rt: &tokio::runtime::Handle,
) -> std::io::Result<()> {
    use tower::ServiceExt;
    let mut cfg = (*tls).clone();
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(cfg));
    listener.set_nonblocking(true)?;
    let slots = idn_web::limits::ConnSlots::new(most, per_address);
    rt.spawn(async move {
        let Ok(l) = tokio::net::TcpListener::from_std(listener) else {
            return;
        };
        loop {
            let (tcp, peer) = match l.accept().await {
                Ok(x) => x,
                Err(_) => {
                    // (Out of descriptors: no busy spin.)
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            };
            let Some(slot) = slots.take(peer.ip()) else {
                continue;
            };
            // Each packet at once (Nagle held them up to 40 ms).
            let _ = tcp.set_nodelay(true);
            let (acceptor, app) = (acceptor.clone(), app.clone());
            tokio::spawn(async move {
                let _slot = slot;
                let Ok(Ok(tls)) = tokio::time::timeout(HTTPS_HANDSHAKE, acceptor.accept(tcp)).await
                else {
                    return;
                };
                let svc = hyper::service::service_fn(
                    move |mut req: hyper::Request<hyper::body::Incoming>| {
                        req.extensions_mut()
                            .insert(axum::extract::ConnectInfo(peer));
                        app.clone().oneshot(req.map(axum::body::Body::new))
                    },
                );
                let seen = Seen::new();
                let io = Watched {
                    io: tls,
                    seen: seen.clone(),
                };
                let conn = hyper::server::conn::http1::Builder::new()
                    .timer(hyper_util::rt::TokioTimer::new())
                    .header_read_timeout(HTTPS_HEADERS)
                    .serve_connection(hyper_util::rt::TokioIo::new(io), svc)
                    .with_upgrades();
                // (Upgraded to a WebSocket, `conn` ends and its socket goes on there.)
                tokio::select! {
                    _ = conn => {}
                    _ = seen.quiet(HTTPS_IDLE) => {}
                }
            });
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bytes moving either way on an HTTPS connection put its idle end off; with nothing
    /// moving the wait ends (the connection is closed then).
    #[tokio::test]
    async fn an_https_connection_idle_is_noticed_and_one_in_use_is_not() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (a, mut b) = tokio::io::duplex(64);
        let seen = Seen::new();
        let mut w = Watched {
            io: a,
            seen: seen.clone(),
        };
        let first = seen.last();
        tokio::time::sleep(Duration::from_millis(10)).await;
        w.write_all(b"x").await.unwrap();
        let wrote = seen.last();
        assert!(wrote > first);
        tokio::time::sleep(Duration::from_millis(10)).await;
        b.write_all(b"y").await.unwrap();
        let mut got = [0u8; 1];
        w.read_exact(&mut got).await.unwrap();
        assert!(seen.last() > wrote);
        // Nothing more: the wait ends (bounded generously, whatever the host's load).
        tokio::time::timeout(
            Duration::from_secs(30),
            seen.quiet(Duration::from_millis(50)),
        )
        .await
        .expect("idle noticed");
    }

    /// Origins are compared as browsers give them; what is none is left out.
    #[test]
    fn origins_have_one_form() {
        for (given, form) in [
            ("https://App.Example.com/", Some("https://app.example.com")),
            (
                "https://app.example.com:443",
                Some("https://app.example.com"),
            ),
            ("http://10.0.0.5:8080", Some("http://10.0.0.5:8080")),
            ("capacitor://localhost", Some("capacitor://localhost")),
            ("null", None),
            ("*", None),
            ("https://*.example.com", None),
            ("https://app.example.com/page", None),
            ("app.example.com", None),
        ] {
            assert_eq!(origin_form(given).as_deref(), form, "{given}");
        }
    }

    /// A password set again (a new hash) has another stamp; the same hash the same one.
    #[test]
    fn password_stamps_follow_the_stored_hash() {
        let a = password_stamp(b"$argon2id$v=19$m=19456,t=2,p=1$c2FsdA$aGFzaA");
        assert_eq!(
            a,
            password_stamp(b"$argon2id$v=19$m=19456,t=2,p=1$c2FsdA$aGFzaA")
        );
        assert_ne!(
            a,
            password_stamp(b"$argon2id$v=19$m=19456,t=2,p=1$b3RoZXI$aGFzaA")
        );
    }

    #[test]
    fn site_users_add_the_built_in_administrator_once() {
        let user = |n: &str, admin: bool| {
            User::with_role(n, if admin { "admin" } else { "operator" }, admin)
        };
        let list = site_users(vec![("sam".to_owned(), false)], true, user);
        assert_eq!(
            list,
            vec![
                User {
                    name: "sam".into(),
                    roles: vec!["operator".into()],
                    admin: false
                },
                User {
                    name: "admin".into(),
                    roles: vec!["admin".into()],
                    admin: true
                },
            ]
        );
        // Listed already: not again.
        let list = site_users(
            vec![("admin".to_owned(), true), ("lee".to_owned(), false)],
            true,
            user,
        );
        assert_eq!(list.len(), 2);
        assert!(list[0].admin && !list[1].admin);
    }
}
