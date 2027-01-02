//! One endpoint: a Site Manager running as an application's own endpoint
//! (the sidecar's mode), on a Tokio runtime of its own, with its state folder, its site
//! CA and a loopback port for the machines' WebSocket link.

use crate::stream::{NativeStream, StreamOptions};
use crate::{guarded, js_err, js_fault};
use axum::body::Body;
use idn_common::code::{Code, code_of, said_as};
use idn_common::sync::LockOk as _;
use idn_site_manager::link::server::{
    Config, Door, FilesSet, InboxSet, LinkSet, Listen, OffSite, SidecarOptions, SiteManager,
    StoreAt, VoiceRecordingsSet,
};
use napi_derive::napi;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The endpoint's store in the application's Postgres (idn-store.md §ST.10) instead of
/// the database file in the state folder.
#[napi(object)]
pub struct StoreOptions {
    /// The database: a `postgres://` URL or libpq's key=value words. Never logged.
    pub url: String,
    /// The endpoint's schema in it: `idn` unless set. Two endpoints never share one.
    pub schema: Option<String>,
    /// The root CA file (PEM) the server is checked against, when the URL's
    /// `sslrootcert` names none.
    pub ca: Option<String>,
    /// Whether the endpoint makes its schema and tables at the start when they are
    /// missing or older; off unless set: the application runs the migrations.
    pub migrate: Option<bool>,
    /// Seals the state folder's files kept in the database (the site CA's keys among
    /// them) under this key: 32 bytes as 64 hex digits. Never logged.
    pub key: Option<String>,
    /// The key they were sealed under before: beside `key`, they are sealed again under
    /// the new one at the start; alone, they are opened and kept unsealed.
    pub key_old: Option<String>,
}

/// What `new NativeEndpoint(options)` takes (index.d.ts `EndpointOptions`).
#[napi(object)]
pub struct EndpointOptions {
    /// The state folder (the volume): site CA, keys, tokens, machines, inbox, journal.
    /// One per endpoint; two endpoints never share one.
    pub data_dir: String,
    /// The addresses tokens give machines: `wss://tenant.example.com/idn/link` (or `ws://`),
    /// `idn://HOST:PORT` for QUIC. Any other is refused.
    pub public_urls: Vec<String>,
    /// Where the machines' WebSocket link is served, for the application to forward
    /// `/idn/link` to: `127.0.0.1:0` unless set (a free port; `info().linkAddress`).
    /// Loopback only (`127.0.0.1` or `[::1]`).
    pub link: Option<String>,
    /// UDP for the link's QUIC upgrade (`0.0.0.0:29206`), or `shared`: the door
    /// `openDoor()` opened for the process, which its machines reach by its site's name;
    /// off unless set.
    pub quic: Option<String>,
    /// Where machines reach the QUIC port: `host:port` addresses (as forwarded, a VPN's),
    /// in the order they try them, at most 8 (sidecar §SC.7). Taken as any value so that
    /// one that isn't a list of texts is refused with a message of its own. Not with
    /// `quic: 'shared'` (the door's are given to `openDoor()`).
    pub quic_public: Option<serde_json::Value>,
    /// STUN servers for hole punching (only with `quic`); empty: none. Not with
    /// `quic: 'shared'` (the door's are given to `openDoor()`).
    pub stun: Option<Vec<String>>,
    /// Machine links wait until the application applies its revocations once after each
    /// start (sidecar §SC.5); on unless set off.
    pub revocations_first: Option<bool>,
    /// Folders snapshots may be written into (sidecar §SC.4.1).
    pub snapshot_dirs: Option<Vec<String>>,
    /// The endpoint runtime's worker threads: 2 unless set (1 to 16).
    pub worker_threads: Option<u32>,
    /// Its threads for disk work at most: 32 unless set (4 to 512).
    pub max_blocking_threads: Option<u32>,
    /// The store in Postgres; the database file in `dataDir` unless set.
    pub store: Option<StoreOptions>,
    /// The proxies (IP addresses) in front of the application whose forwarded-address
    /// headers are believed, beside loopback (the application's own server): a machine's
    /// address is then the one they forwarded. Unless set, loopback and the process's
    /// `IDN_TRUST_PROXY`.
    pub trust_proxy: Option<Vec<String>>,
    /// The name the endpoint's log lines start with (`[name] …`). Unless set, its schema
    /// when its store is in Postgres, else its state folder's name.
    pub name: Option<String>,
    /// IDN Voice for this endpoint's site (its users, audit, folder): served at `/voice`
    /// on the link's loopback port, its API in process too (`/voice/api/…`), and with
    /// `quic` its QUIC on that port too (`idn-voice/1`; on the shared door, for handsets
    /// that send the site's name); off unless set. `'elsewhere'`: Voice runs in a program of
    /// its own (`idn-voice-server`) on the same folder, and `/voice` is passed on to it. Taken
    /// as any value so that a wrong one is refused with a message of its own.
    pub voice: Option<serde_json::Value>,
    /// Text messages in it: as `voice` unless set; on with `voice` off, Voice runs with
    /// messages alone.
    pub messaging: Option<bool>,
    /// The inbox's limits and the dead letters, tokens and downlink retries: an object
    /// with any of `max_items`, `max_mb`, `dead_max_per_machine`, `dead_max_days`,
    /// `downlink_retry_s`, `downlink_tries`, `tokens_kept_days`, `voice_notices` (Voice
    /// notices kept for a slow reader of the stream), `requests_max`, `values_max`; what is
    /// left out keeps its default. Taken as any value so that a bad key is refused with a
    /// message of its own.
    pub inbox: Option<serde_json::Value>,
    /// The large files' limits: an object with any of `max_gb`, `store_max_gb`,
    /// `machine_share`, `rate` (bytes per second; none: no cap) and `fetches`; what is left out keeps its default.
    pub files: Option<serde_json::Value>,
    /// The machine links' limits (`link` is the loopback address): an object with any of
    /// `per_address`, `ipv6_block`, `sample_s`, `test_mb`, `test_ms`, `test_busy_kbps`,
    /// `stream_max` and `stream_idle_s`; what is left out keeps its default.
    pub link_limits: Option<serde_json::Value>,
    /// Where Voice's recordings are kept: `{ store: 'database' | 'location', location }`,
    /// `database` unless set (the state folder's files copied into the store), `location` a
    /// storage location of this endpoint by its id (`addStorageLocation`; it may be added
    /// later), with, if wanted, `folder` in it, `site`, `uploads`, `retryMinS`, `retryMaxS`,
    /// `timeoutS` and `deleteTries`. Taken as any value so that a bad one is refused here
    /// with a message of its own.
    pub voice_recordings: Option<serde_json::Value>,
    /// The folders a storage location made through `request()` (`/api/storage`) may lie in;
    /// none unless set. `addStorageLocation` and `changeStorageLocation`, the application's
    /// own, aren't held to it.
    pub storage_folders: Option<Vec<String>>,
    /// Whether a location made so may be a raw rclone remote (kind `rclone`); off unless set.
    pub storage_raw_rclone: Option<bool>,
}

/// What `setFeatures()` changes (index.d.ts `FeaturesChange`); one left out stays as it is.
#[napi(object)]
pub struct FeaturesChange {
    pub voice: Option<bool>,
    pub messaging: Option<bool>,
    pub data: Option<bool>,
}

/// Where an endpoint is in its life.
const NEW: u8 = 0;
const STARTING: u8 = 1;
const RUNNING: u8 = 2;
const CLOSING: u8 = 3;
const CLOSED: u8 = 4;
/// A start that failed part way: only `close()` is left.
const FAILED: u8 = 5;

/// The endpoint, shared by its JavaScript object, its streams and the calls in flight.
pub(crate) struct Inner {
    config: Config,
    link: SocketAddr,
    /// Whose forwarded-address headers the link's port believes.
    trust: idn_web::TrustedProxies,
    /// The name its log lines start with.
    name: String,
    /// Voice runs with it (`voice` or `messaging` on), at `/voice` on the link's port.
    voice: bool,
    /// `quic: 'shared'`: its QUIC on the process's door, taken at `start()`.
    shared_door: bool,
    /// The process's door while this endpoint uses it (from its start to its close).
    door_use: Mutex<Option<crate::door::DoorUse>>,
    /// The endpoint's own runtime: everything the engine spawns runs on it, so closing
    /// it ends every task that holds the engine, and the database closes. Taken by
    /// `close()`, with no handle to it kept: the endpoint's object, until it is collected,
    /// holds nothing of the runtime (a handle kept its scheduler, timers and I/O driver).
    rt: Mutex<Option<tokio::runtime::Runtime>>,
    phase: AtomicU8,
    running: Mutex<Option<Running>>,
    /// Tells when the engine (and its database) has closed.
    probe: Mutex<Option<idn_site_manager::link::server::sidecar::Closed>>,
    /// Held by `start()` until its engine is running or stopped again, and by `close()`
    /// while it closes: a close waits for a start in progress.
    lifecycle: tokio::sync::Mutex<()>,
    /// The first `close()`'s answer once it has finished: a later `close()` waits for it
    /// and answers the same.
    close_done: tokio::sync::watch::Sender<Option<CloseAnswer>>,
}

/// How a `close()` went.
#[derive(Clone, Default)]
struct CloseAnswer {
    /// Whether every database closed.
    closed: bool,
    /// What didn't stop in its time and was cut (`engine`, `server`), or wasn't sent to the
    /// store (`files`).
    late: Vec<&'static str>,
}

impl CloseAnswer {
    /// `{closed, late?}` (`late` only when something was).
    fn json(&self) -> serde_json::Value {
        let mut v = serde_json::json!({ "closed": self.closed });
        if !self.late.is_empty() {
            v["late"] = serde_json::json!(self.late);
        }
        v
    }
}

/// A running engine.
struct Running {
    sm: SiteManager,
    /// The engine's routes, called in process with the key (never served: the loopback
    /// port serves `/idn/link` and `/healthz` alone).
    api: axum::Router,
    key: Arc<String>,
    link: SocketAddr,
    /// Ends the link server (graceful, after the engine's own stop).
    stop_http: tokio::sync::watch::Sender<bool>,
    served: tokio::task::JoinHandle<()>,
}

impl Inner {
    /// The engine, or why there is none.
    pub(crate) fn sm(&self) -> napi::Result<SiteManager> {
        self.running
            .lock_ok()
            .as_ref()
            .map(|r| r.sm.clone())
            .ok_or_else(|| not_running(self.phase.load(Ordering::Relaxed)))
    }

    fn api(&self) -> napi::Result<(axum::Router, Arc<String>)> {
        self.running
            .lock_ok()
            .as_ref()
            .map(|r| (r.api.clone(), r.key.clone()))
            .ok_or_else(|| not_running(self.phase.load(Ordering::Relaxed)))
    }

    /// The endpoint's runtime, until `close()` has taken it.
    fn handle(&self) -> napi::Result<tokio::runtime::Handle> {
        self.rt
            .lock_ok()
            .as_ref()
            .map(|rt| rt.handle().clone())
            .ok_or_else(|| not_running(self.phase.load(Ordering::Relaxed)))
    }

    /// Runs `f` on the endpoint's runtime (the engine spawns tasks of its own as it goes:
    /// they must live and die with it) and waits for it from napi's.
    pub(crate) async fn on_runtime<T: Send + 'static>(
        &self,
        f: impl std::future::Future<Output = napi::Result<T>> + Send + 'static,
    ) -> napi::Result<T> {
        // (The handle not held while it runs: a close meanwhile lets the runtime go.)
        let task = self.handle()?.spawn(f);
        task.await.map_err(|e| {
            // (A panic was said to come from an endpoint that stopped: the application gave
            // up on one that still ran. The log has its words, which may quote anything.)
            if e.is_panic() {
                js_fault("the endpoint failed on this call (its log says where)")
            } else {
                js_err(Code::NotRunning.why("the endpoint stopped meanwhile"))
            }
        })?
    }

    /// Spawns `f` on the endpoint's runtime, not waited for (nothing once it is closed).
    pub(crate) fn spawn(&self, f: impl std::future::Future<Output = ()> + Send + 'static) {
        if let Ok(h) = self.handle() {
            drop(h.spawn(f));
        }
    }

    /// One line in the log, after the endpoint's name.
    pub(crate) fn log(&self, msg: &str) {
        log_named(&self.name, msg);
    }
}

/// `msg` in the log after the endpoint's `name`, as its engine's lines are.
fn log_named(name: &str, msg: &str) {
    idn_open_protocol::log::log(&format!("[{name}] {msg}"));
}

/// The endpoint's name in the log: `given`, else its schema in Postgres, else its state
/// folder's name (the whole path when it has none).
fn log_name(given: Option<&str>, schema: Option<&str>, data_dir: &std::path::Path) -> String {
    given
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .or(schema)
        .map(str::to_owned)
        .or_else(|| {
            data_dir
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| data_dir.display().to_string())
}

/// `quicPublic` checked: an array of `host:port` texts, in order (blanks and repeats left
/// out, at most 8); anything else (a single text too) refused, saying what is expected.
pub(crate) fn quic_public_option(v: Option<serde_json::Value>) -> napi::Result<Vec<String>> {
    let list = match v {
        None | Some(serde_json::Value::Null) => return Ok(Vec::new()),
        Some(serde_json::Value::String(_)) => {
            return Err(js_err(
                "quicPublic: an array of host:port addresses (one address goes in an array of one)",
            ));
        }
        Some(serde_json::Value::Array(a)) => a
            .into_iter()
            .map(|e| match e {
                serde_json::Value::String(s) => Ok(s),
                other => Err(js_err(format!(
                    "quicPublic: {other}: each entry a host:port text"
                ))),
            })
            .collect::<napi::Result<Vec<String>>>()?,
        Some(other) => {
            return Err(js_err(format!(
                "quicPublic: {other}: an array of host:port addresses"
            )));
        }
    };
    idn_nat::punch::public_list(&list).map_err(|e| js_err(format!("quicPublic: {e}")))
}

/// An option that is an object of limits (`inbox`, `files`, `linkLimits`): `None` when
/// not given, else the object; anything else is refused naming the option.
fn limits_object(
    option: &str,
    v: Option<serde_json::Value>,
) -> napi::Result<Option<serde_json::Value>> {
    match v {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(v @ serde_json::Value::Object(_)) => Ok(Some(v)),
        Some(other) => Err(js_err(format!("{option}: {other}: an object"))),
    }
}

/// The proxies whose forwarded-address headers are believed: loopback and `given`, or
/// unless given, loopback and `IDN_TRUST_PROXY`.
fn trusted_proxies(given: Option<&[String]>) -> napi::Result<idn_web::TrustedProxies> {
    let Some(given) = given else {
        return Ok(idn_web::TrustedProxies::from_env());
    };
    let mut addrs = Vec::new();
    for a in given.iter().map(|a| a.trim()).filter(|a| !a.is_empty()) {
        let ip = a
            .parse::<std::net::IpAddr>()
            .map_err(|_| js_err(format!("trustProxy: {a:?}: an IP address")))?;
        addrs.push(ip);
    }
    Ok(idn_web::TrustedProxies {
        loopback: true,
        addrs,
    })
}

/// The store's place in Postgres from the options. Neither the URL nor a key is repeated
/// in an error.
pub(crate) fn pg_config(st: &StoreOptions) -> napi::Result<idn_store::PgConfig> {
    if !idn_store::is_postgres_conn(st.url.trim()) {
        return Err(js_err(
            "store.url: a postgres:// URL or a key=value connection string",
        ));
    }
    let schema = st.schema.as_deref().map_or("idn", str::trim);
    let mut pg = idn_store::PgConfig::new(st.url.trim(), schema)
        .map_err(|e| js_err(format!("store.schema: {e}")))?
        .migrate(st.migrate.unwrap_or(false));
    if let Some(ca) = st.ca.as_deref().map(str::trim).filter(|c| !c.is_empty()) {
        pg = pg.ca(std::path::Path::new(ca));
    }
    let key = |what: &str, v: &Option<String>| -> napi::Result<Option<[u8; 32]>> {
        let Some(v) = v.as_deref().map(str::trim).filter(|v| !v.is_empty()) else {
            return Ok(None);
        };
        idn_common::hex::unhex(v)
            .and_then(|b| <[u8; 32]>::try_from(b).ok())
            .map(Some)
            .ok_or_else(|| js_err(format!("store.{what}: 32 bytes as 64 hex digits")))
    };
    Ok(match (key("key", &st.key)?, key("keyOld", &st.key_old)?) {
        (Some(k), old) => pg.files_key(k, old),
        (None, Some(old)) => pg.files_key_old(old),
        (None, None) => pg,
    })
}

impl Drop for Inner {
    /// An endpoint dropped without `close()` (its object collected): its tasks stopped
    /// without waiting. The database is closed only as they end; `close()` is the clean way.
    fn drop(&mut self) {
        if let Some(rt) = self.rt.lock_ok().take() {
            rt.shutdown_background();
        }
    }
}

/// The option `voice`: whether Voice runs, and in a program of its own.
fn voice_option(v: Option<serde_json::Value>) -> napi::Result<(bool, bool)> {
    match v {
        None | Some(serde_json::Value::Null) => Ok((false, false)),
        Some(serde_json::Value::Bool(on)) => Ok((on, false)),
        Some(serde_json::Value::String(s)) if s == "elsewhere" => Ok((true, true)),
        Some(_) => Err(js_err("voice: true, false or 'elsewhere'")),
    }
}

fn not_running(phase: u8) -> napi::Error {
    js_err(Code::NotRunning.why(match phase {
        NEW => "the endpoint isn't started (start() first)",
        STARTING => "the endpoint is starting",
        CLOSING | CLOSED => "the endpoint is closed",
        FAILED => "the endpoint failed to start; close() it and make another",
        _ => "the endpoint isn't running",
    }))
}

/// A Site Manager as the application's own endpoint, in process.
#[napi]
pub struct NativeEndpoint {
    inner: Arc<Inner>,
}

impl NativeEndpoint {
    /// The endpoint of the options `o`, each checked.
    fn checked(o: EndpointOptions) -> napi::Result<Self> {
        crate::install_logger();
        if o.data_dir.trim().is_empty() {
            return Err(js_err("dataDir is needed (the endpoint's state folder)"));
        }
        let addr = |what: &str, v: &str| -> napi::Result<SocketAddr> {
            v.trim()
                .parse()
                .map_err(|e| js_err(format!("{what}: {v:?}: {e} (an ip:port)")))
        };
        let link = addr("link", o.link.as_deref().unwrap_or("127.0.0.1:0"))?;
        // The link's port is for the application to forward to on this host, never a
        // listener others reach (§J.6).
        if !link.ip().to_canonical().is_loopback() {
            return Err(js_err(format!(
                "link: {link}: a loopback address only (127.0.0.1 or [::1], with a port)"
            )));
        }
        let shared_door = o
            .quic
            .as_deref()
            .is_some_and(|q| q.trim().eq_ignore_ascii_case("shared"));
        if shared_door && (o.quic_public.as_ref().is_some_and(|v| !v.is_null()) || o.stun.is_some())
        {
            return Err(js_err(
                "quicPublic and stun aren't an endpoint's with quic: 'shared': they are the door's (openDoor())",
            ));
        }
        let quic = match o.quic.as_deref() {
            Some(q) if !shared_door => Some(addr("quic", q)?),
            _ => None,
        };
        let quic_public = quic_public_option(o.quic_public)?;
        let public_urls: Vec<String> = o
            .public_urls
            .iter()
            .map(|u| u.trim().to_owned())
            .filter(|u| !u.is_empty())
            .collect();
        for u in &public_urls {
            idn_link::transport::check_url(u)
                .map_err(|e| js_err(format!("publicUrls: {u:?}: {e}")))?;
        }
        // A key a set doesn't know, or a value of the wrong kind, is refused here, naming
        // the option; a value out of range, at `start()`.
        let inbox = limits_object("inbox", o.inbox)?
            .map(serde_json::from_value::<InboxSet>)
            .transpose()
            .map_err(|e| js_err(format!("inbox: {e}")))?;
        let files = limits_object("files", o.files)?
            .map(serde_json::from_value::<FilesSet>)
            .transpose()
            .map_err(|e| js_err(format!("files: {e}")))?;
        let link_limits = limits_object("linkLimits", o.link_limits)?
            .map(serde_json::from_value::<LinkSet>)
            .transpose()
            .map_err(|e| js_err(format!("linkLimits: {e}")))?;
        let voice_recordings = limits_object("voiceRecordings", o.voice_recordings)?
            .map(serde_json::from_value::<VoiceRecordingsSet>)
            .transpose()
            .map_err(|e| js_err(format!("voiceRecordings: {e}")))?;
        let (voice, voice_elsewhere) = voice_option(o.voice)?;
        let sidecar = SidecarOptions {
            revocations_first: o.revocations_first.unwrap_or(true),
            voice,
            voice_elsewhere,
            messaging: o.messaging,
            // Never a port of its own: Voice is served on the endpoint's (and its QUIC
            // on the door, with `quic`).
            voice_https: Some(None),
        };
        let voice = sidecar.voice_options().runs();
        let mut config = Config {
            data_dir: PathBuf::from(&o.data_dir),
            door: quic.map_or(Door::None, Door::Own),
            listen: Listen {
                public_urls,
                ..Listen::default()
            },
            off_site: OffSite {
                quic_public,
                ..OffSite::default()
            },
            endpoint: Some(sidecar),
            snapshot_dirs: o
                .snapshot_dirs
                .unwrap_or_default()
                .into_iter()
                .map(PathBuf::from)
                .collect(),
            storage_folders: o
                .storage_folders
                .unwrap_or_default()
                .into_iter()
                .map(PathBuf::from)
                .collect(),
            storage_raw_rclone: o.storage_raw_rclone.unwrap_or(false),
            ..Config::default()
        };
        if let Some(f) = config.storage_folders.iter().find(|f| !f.is_absolute()) {
            return Err(js_err(format!(
                "storageFolders: {}: a full path",
                f.display()
            )));
        }
        let mut schema = None;
        if let Some(st) = &o.store {
            let pg = pg_config(st)?;
            schema = Some(pg.schema().to_owned());
            config.store = StoreAt {
                at: Some(idn_store::Backend::Postgres(pg)),
                ..StoreAt::default()
            };
        }
        if let Some(set) = &inbox {
            set.apply(&mut config.inbox);
        }
        if let Some(set) = &files {
            set.apply(&mut config.files);
        }
        if let Some(set) = &link_limits {
            set.apply(&mut config.link);
        }
        // Checked whole here (a location named, the numbers in range): settings the
        // endpoint can't use are refused before anything runs.
        if let Some(set) = &voice_recordings {
            set.apply(&mut config.voice_recordings)
                .and_then(|()| config.voice_recordings.check())
                .map_err(|e| {
                    let e = e.to_string();
                    let e = e.strip_prefix("voice_recordings.").unwrap_or(&e);
                    js_err(format!("voiceRecordings.{e}"))
                })?;
        }
        let trust = trusted_proxies(o.trust_proxy.as_deref())?;
        let name = log_name(o.name.as_deref(), schema.as_deref(), &config.data_dir);
        config.log_name = Some(name.clone());
        if let Some(s) = o.stun {
            config.off_site.stun = s.into_iter().filter(|s| !s.trim().is_empty()).collect();
        }
        let rt = idn_common::runtime::Builder::workers(
            o.worker_threads.unwrap_or(2).clamp(1, 16) as usize
        )
        .max_blocking(o.max_blocking_threads.unwrap_or(32).clamp(4, 512) as usize)
        .name("idn-endpoint")
        .build()
        .map_err(js_err)?;
        Ok(NativeEndpoint {
            inner: Arc::new(Inner {
                config,
                link,
                trust,
                name,
                voice,
                shared_door,
                door_use: Mutex::new(None),
                rt: Mutex::new(Some(rt)),
                phase: AtomicU8::new(NEW),
                running: Mutex::new(None),
                probe: Mutex::new(None),
                lifecycle: tokio::sync::Mutex::new(()),
                close_done: tokio::sync::watch::Sender::new(None),
            }),
        })
    }

    /// `f` on the caller's thread, within the endpoint's runtime (what the engine spawns
    /// lives there).
    fn on_engine<T>(
        &self,
        f: impl FnOnce(&SiteManager) -> Result<T, idn_common::code::Refusal>,
    ) -> napi::Result<T> {
        guarded(|| {
            let sm = self.inner.sm()?;
            let rt = self.inner.handle()?;
            let _in = rt.enter();
            f(&sm).map_err(js_err)
        })
    }
}

#[napi]
impl NativeEndpoint {
    /// Checks the options and makes the endpoint's runtime; nothing runs until `start()`.
    #[napi(constructor)]
    pub fn new(o: EndpointOptions) -> napi::Result<Self> {
        guarded(|| Self::checked(o))
    }

    /// Opens the state folder (making the site CA on the first start), starts the engine
    /// and the link's loopback port. Resolves to `info()`. Closed meanwhile: the engine
    /// just started is stopped again, cleanly, and it rejects.
    #[napi]
    pub async fn start(&self) -> napi::Result<serde_json::Value> {
        let inner = self.inner.clone();
        if let Err(p) =
            inner
                .phase
                .compare_exchange(NEW, STARTING, Ordering::AcqRel, Ordering::Acquire)
        {
            return Err(match p {
                CLOSING | CLOSED => not_running(p),
                FAILED => not_running(p),
                _ => js_err(Code::Conflict.why("start() once per endpoint")),
            });
        }
        let _starting = inner.lifecycle.lock().await;
        // A close() that came first has the runtime already.
        let p = inner.phase.load(Ordering::Acquire);
        if p != STARTING {
            return Err(not_running(p));
        }
        let (mut config, link, trust, voice) = (
            inner.config.clone(),
            inner.link,
            inner.trust.clone(),
            inner.voice,
        );
        // On the process's door: taken now (held until its close), refused when none is
        // open.
        if inner.shared_door {
            match crate::door::take_use() {
                Ok(u) => {
                    config.door = Door::Shared(u.door());
                    *inner.door_use.lock_ok() = Some(u);
                }
                Err(e) => {
                    let _ = inner.phase.compare_exchange(
                        STARTING,
                        FAILED,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    );
                    return Err(e);
                }
            }
        }
        let started = inner
            .on_runtime(async move {
                start_engine(config, link, trust, voice)
                    .await
                    .map_err(js_err)
            })
            .await;
        match started {
            Ok((running, probe)) => {
                *inner.probe.lock_ok() = Some(probe);
                let late = {
                    // Under the lock `sm()` takes, so no call sees RUNNING without the engine.
                    let mut slot = inner.running.lock_ok();
                    match inner.phase.compare_exchange(
                        STARTING,
                        RUNNING,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => {
                            *slot = Some(running);
                            None
                        }
                        Err(_) => Some(running),
                    }
                };
                match late {
                    None => Ok(info(&inner)),
                    // close() was called meanwhile and waits for this: the engine stops
                    // here, before close() shuts the runtime and looks at the database.
                    Some(running) => {
                        stop_engine(&inner, running).await;
                        drop(inner.door_use.lock_ok().take());
                        Err(js_err(
                            Code::NotRunning.why("the endpoint was closed while it started"),
                        ))
                    }
                }
            }
            Err(e) => {
                let _ = inner.phase.compare_exchange(
                    STARTING,
                    FAILED,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
                drop(inner.door_use.lock_ok().take());
                Err(e)
            }
        }
    }

    /// Where the link is served, the site CA, the state folder, and whether it runs.
    #[napi]
    pub fn info(&self) -> napi::Result<serde_json::Value> {
        guarded(|| Ok(info(&self.inner)))
    }

    /// A request to the engine's API, in process (the sidecar's routes, sidecar §SC.2 and
    /// idn-site-manager.md §SM.11; with `voice`, Voice's under `/voice/api/…` too):
    /// `method`, `path` (with its query), and a `body` of JSON text as `JSON.stringify` wrote
    /// it, or `text` sent as plain text (a module's TOML). Resolves to `{status, body}` whatever the status; `body` is the
    /// answer's JSON (null when empty).
    #[napi]
    pub async fn request(
        &self,
        method: String,
        path: String,
        body: Option<String>,
        text: Option<String>,
    ) -> napi::Result<serde_json::Value> {
        let (api, key) = self.inner.api()?;
        let (body, ctype) = match (body, text) {
            (_, Some(t)) => (Body::from(t), Some("text/plain; charset=utf-8")),
            (None, None) => (Body::empty(), None),
            (Some(json), None) => (Body::from(json), Some("application/json")),
        };
        self.inner
            .on_runtime(async move { call(api, &key, &method, &path, body, ctype).await })
            .await
    }

    /// Voice's three switches changed for the site while it runs, one left out as it is, as
    /// the application (audited as a change of Voice's settings with its key is). Resolves to
    /// `{voice, messaging, data}` as they are now; `not_running` while no Voice runs here.
    #[napi]
    pub async fn set_features(&self, given: FeaturesChange) -> napi::Result<serde_json::Value> {
        let sm = self.inner.sm()?;
        self.inner
            .on_runtime(async move {
                // (Off the runtime's workers: the store.)
                let now = tokio::task::spawn_blocking(move || {
                    let by = idn_site_manager::link::http::LINK_KEY_CALLER;
                    sm.set_voice_features(given.voice, given.messaging, given.data, by)
                })
                .await
                .map_err(js_fault)?
                .map_err(js_err)?;
                serde_json::to_value(now).map_err(js_fault)
            })
            .await
    }

    /// The other origins whose pages may use Voice, in place of those listed until now, as the
    /// application (audited as `voice.origins`); until Voice stops. `bad_request`: one of them
    /// isn't an origin, nothing changed; `not_running` while no Voice runs here.
    #[napi]
    pub async fn set_voice_origins(&self, origins: Vec<String>) -> napi::Result<()> {
        let sm = self.inner.sm()?;
        self.inner
            .on_runtime(async move {
                // (Off the runtime's workers: the audit's file.)
                tokio::task::spawn_blocking(move || {
                    let by = idn_site_manager::link::http::LINK_KEY_CALLER;
                    sm.set_voice_origins(&origins, by)
                })
                .await
                .map_err(js_fault)?
                .map_err(js_err)
            })
            .await
    }

    /// The answer to a session's request (a `voice.data` notice's number): refused
    /// `not_found` when it isn't waiting any more. (Not async, like the three below: calls
    /// count in the order they are made. None waits for the store.)
    #[napi]
    pub fn answer_data(
        &self,
        request: i64,
        status: String,
        payload: Option<String>,
    ) -> napi::Result<()> {
        let request = u64::try_from(request)
            .map_err(|_| js_err(format!("{request}: not a request's number")))?;
        self.on_engine(|sm| sm.answer_data(request, &status, payload))
    }

    /// `payload` pushed to every connected session of the people `keys`: `{sessions, push,
    /// kept}`, how many it was handed to, its id, and how many apps away it is kept for.
    #[napi]
    pub fn send_data(
        &self,
        keys: Vec<String>,
        topic: String,
        payload: String,
    ) -> napi::Result<serde_json::Value> {
        let pushed = self.on_engine(|sm| sm.send_data(&keys, &topic, &payload))?;
        serde_json::to_value(pushed).map_err(js_fault)
    }

    /// What became of push `push`: `[{push, key, session, state}]`; refused `not_found` when
    /// it isn't known any more.
    #[napi]
    pub fn data_state(&self, push: i64) -> napi::Result<serde_json::Value> {
        let push =
            u64::try_from(push).map_err(|_| js_err(format!("{push}: not a push's number")))?;
        let all = self.on_engine(|sm| sm.data_state(push))?;
        serde_json::to_value(all).map_err(js_fault)
    }

    /// Voice's sessions now: `[{key, session, name, connected}]`.
    #[napi]
    pub fn voice_sessions(&self) -> napi::Result<serde_json::Value> {
        let all = self.on_engine(SiteManager::voice_sessions)?;
        serde_json::to_value(all).map_err(js_fault)
    }

    /// `request` for the application itself, of its storage locations (`/api/storage…`): not
    /// held to `storageFolders` and `storageRawRclone`. `body`: JSON text.
    #[napi]
    pub async fn storage_request(
        &self,
        method: String,
        path: String,
        body: String,
    ) -> napi::Result<serde_json::Value> {
        if path != "/api/storage" && !path.starts_with("/api/storage/") {
            return Err(js_err(format!("{path:?}: not the storage locations'")));
        }
        let (api, key) = self.inner.api()?;
        let api = api.layer(axum::Extension(idn_site_manager::link::http::HostCall));
        let body = Body::from(body);
        self.inner
            .on_runtime(async move {
                call(api, &key, &method, &path, body, Some("application/json")).await
            })
            .await
    }

    /// A request as bytes both ways (a recording's download, a body that isn't JSON):
    /// `method`, `path` (with its query), the `body`'s bytes, and `headers` of the
    /// caller's (the key's `Authorization` is the endpoint's own). Resolves to
    /// `{status, headers, body}` whatever the status, `body` the answer's bytes (at most
    /// [`ANSWER_MOST`]; a longer one is refused `too_large`).
    #[napi]
    pub async fn request_raw(
        &self,
        method: String,
        path: String,
        body: Option<napi::bindgen_prelude::Buffer>,
        headers: Option<std::collections::HashMap<String, String>>,
    ) -> napi::Result<RawAnswer> {
        let (api, key) = self.inner.api()?;
        let body = body.map(|b| b.to_vec()).unwrap_or_default();
        let headers = headers.unwrap_or_default();
        if headers
            .keys()
            .any(|h| h.eq_ignore_ascii_case("authorization"))
        {
            return Err(js_err(
                "requestRaw: the Authorization header is the endpoint's own",
            ));
        }
        let (status, headers, bytes) = self
            .inner
            .on_runtime(async move {
                call_raw(api, &key, &method, &path, Body::from(body), &headers).await
            })
            .await?;
        Ok(RawAnswer {
            status: u32::from(status),
            headers,
            body: bytes.into(),
        })
    }

    /// A request whose body is a file, streamed from disk (a release, `PUT /api/releases`).
    #[napi]
    pub async fn request_file(
        &self,
        method: String,
        path: String,
        file: String,
    ) -> napi::Result<serde_json::Value> {
        let (api, key) = self.inner.api()?;
        self.inner
            .on_runtime(async move {
                let f = tokio::fs::File::open(&file).await.map_err(|e| {
                    // (The caller's own file: not there is "not found".)
                    let code = match e.kind() {
                        std::io::ErrorKind::NotFound => Code::NotFound,
                        _ => code_of(&e),
                    };
                    js_err(code.why(format!("{file}: {e}")))
                })?;
                let body = Body::from_stream(tokio_util::io::ReaderStream::new(f));
                call(
                    api,
                    &key,
                    &method,
                    &path,
                    body,
                    Some("application/octet-stream"),
                )
                .await
            })
            .await
    }

    /// The event stream (sidecar §SC.3): journal events and inbox items, pulled with
    /// `next()`, items acknowledged with `ack()` or refused with `reject()`. One at a time:
    /// a new one takes over and the one before is sent `closing`.
    #[napi]
    pub fn open_stream(
        &self,
        events_after: Option<i64>,
        stream: Option<String>,
        window: Option<u32>,
    ) -> napi::Result<NativeStream> {
        guarded(|| {
            let sm = self.inner.sm()?;
            Ok(NativeStream::open(
                self.inner.clone(),
                sm,
                StreamOptions {
                    events_after: events_after.and_then(|n| u64::try_from(n).ok()),
                    stream,
                    window: window.map(|w| w as usize),
                },
            ))
        })
    }

    /// Stops cleanly (the sidecar's SIGTERM, §SC.7): no new links or streams, the store's
    /// commit in progress finished, every link closed, Voice's recordings finished, with
    /// `store` the state folder's last changes sent to it, the link server stopped (open
    /// connections cut after 4 s), then the endpoint's runtime and the databases closed.
    /// Within 10 s. The endpoint is closed and of no more use whatever it resolves to.
    /// `{closed}` is about its databases (its store, its broker's, Voice's; files or
    /// Postgres): `true` once all of them are let go of, so an endpoint can be opened on the
    /// same data dir (or schema) at once; `false` when something still held one 9 s after the
    /// call (the log says what): it is let go of a little later, or as the process ends. A database that
    /// refuses connections or doesn't answer is let go of all the same. `late`
    /// too when something ran past its 4 s and was cut: `engine` (its own stop: links
    /// may not have been told, work in progress not finished, the folder's last changes not
    /// sent to the `store`), `server` (the loopback server's connections); and `files` when
    /// the engine stopped but the state folder's last changes didn't all reach the `store`
    /// (it failed, or not in time): the folder has them, a start on an empty one wouldn't.
    /// A `start()` in progress finishes first (its engine stopped again, the start
    /// rejected); a second `close()` waits for the first and resolves the same.
    #[napi]
    pub async fn close(&self) -> napi::Result<serde_json::Value> {
        let inner = self.inner.clone();
        let began = std::time::Instant::now();
        let first = inner
            .phase
            .try_update(Ordering::AcqRel, Ordering::Acquire, |p| {
                (p != CLOSING && p != CLOSED).then_some(CLOSING)
            })
            .is_ok();
        if !first {
            let mut done = inner.close_done.subscribe();
            let answer = done.wait_for(Option::is_some).await.map_err(js_fault)?;
            return Ok(answer.clone().unwrap_or_default().json());
        }
        let _closing = inner.lifecycle.lock().await;
        let running = inner.running.lock_ok().take();
        let late = match running {
            Some(running) => stop_engine(&inner, running).await,
            None => Vec::new(),
        };
        // The process's door no longer used by it (`closeDoor()` may close it now).
        drop(inner.door_use.lock_ok().take());
        // The runtime last: what is still running on it (a link's task, a stream, a disk
        // step) ends with it, and with them the last handles to the engine.
        let rt = inner.rt.lock_ok().take();
        let probe = inner.probe.lock_ok().take();
        let held = tokio::task::spawn_blocking(move || {
            if let Some(rt) = rt {
                rt.shutdown_timeout(Duration::from_secs(1));
            }
            // (The probe sees the Site Manager gone and each of its databases closed to
            // the end, wherever the last of it was let go. On a very slow disk that is
            // seconds after the runtime's end: a wait of its own, shorter than what the
            // close had left, answered that they were held.)
            let held = probe.and_then(|p| {
                let until = (began + CLOSE_BY).max(std::time::Instant::now() + LET_GO_LEAST);
                while !p.is_closed() && std::time::Instant::now() < until {
                    std::thread::sleep(Duration::from_millis(10));
                }
                let still = p.still_open();
                (!still.is_none()).then(|| still.to_string())
            });
            // What the endpoint held, freed now, given back to the system: the
            // allocator keeps freed memory resident in the arenas of the threads that
            // used it (the runtime's, the database's), which have ended. (Here, off the
            // event loop: it walks every arena.)
            idn_common::memory::trim();
            held
        })
        .await
        .unwrap_or_else(|e| Some(format!("not known what ({e})")));
        inner.phase.store(CLOSED, Ordering::Release);
        let answer = CloseAnswer {
            closed: held.is_none(),
            late,
        };
        inner.close_done.send_replace(Some(answer.clone()));
        if let Some(held) = held {
            inner.log(&format!(
                "idn endpoint: closed with something still open, checked at the next start: {held}"
            ));
        }
        Ok(answer.json())
    }
}

/// The most a close waits for the engine's own stop, and then for its link server's.
const STOP_MOST: Duration = Duration::from_secs(4);

/// Until when, from its beginning, a close waits for the databases to be let go of once the
/// runtime has ended, and how long it waits for them at least.
const CLOSE_BY: Duration = Duration::from_secs(9);
const LET_GO_LEAST: Duration = Duration::from_millis(500);

/// What `late` says when the state folder's last changes didn't all reach the store.
const FILES: &str = "files";

/// Stops a running engine cleanly (the sidecar's SIGTERM, §SC.7): the engine's own stop,
/// then the link server's, each 4 s at most. The runtime is left to the caller. What ran
/// past its time (`engine`, `server`) or didn't reach the store (`files`), each said in the
/// log.
async fn stop_engine(inner: &Inner, running: Running) -> Vec<&'static str> {
    let Running {
        sm,
        api,
        stop_http,
        served,
        ..
    } = running;
    drop(api);
    let stopped = inner
        .on_runtime(async move {
            let mut late = Vec::new();
            match tokio::time::timeout(STOP_MOST, sm.shutdown()).await {
                Ok(true) => {}
                // (Said in the log by the engine, with why.)
                Ok(false) => late.push(FILES),
                Err(_) => late.push("engine"),
            }
            let _ = stop_http.send(true);
            if tokio::time::timeout(STOP_MOST, served).await.is_err() {
                late.push("server");
            }
            drop(sm);
            Ok(late)
        })
        .await;
    let late = match stopped {
        Ok(late) => late,
        // The engine's own stop failed part way: nothing says how far it came, so neither
        // its work nor the folder's last changes are called finished. (It was answered as
        // a clean close.)
        Err(_) => {
            inner.log("idn endpoint: closing: the engine's stop failed part way");
            return vec!["engine", FILES];
        }
    };
    for what in late.iter().filter(|w| **w != FILES) {
        inner.log(&format!(
            "idn endpoint: closing: the {what} didn't stop within {} s: cut",
            STOP_MOST.as_secs()
        ));
    }
    late
}

fn info(inner: &Inner) -> serde_json::Value {
    let phase = inner.phase.load(Ordering::Relaxed);
    let r = inner.running.lock_ok();
    let link = r.as_ref().map(|r| r.link);
    serde_json::json!({
        "running": phase == RUNNING,
        "name": inner.name,
        "dataDir": inner.config.data_dir.display().to_string(),
        "publicUrls": inner.config.listen.public_urls,
        "linkAddress": link.map(|a| a.to_string()),
        "linkHost": link.map(|a| a.ip().to_string()),
        "linkPort": link.map(|a| a.port()),
        "caFingerprint": r.as_ref().map(|r| r.sm.ca_fingerprint()),
        "voice": inner.voice,
        "version": env!("CARGO_PKG_VERSION"),
    })
}

/// The engine started, and the loopback server for its link (and Voice's routes, with
/// `voice`). The port is taken first, so a port in use fails before the database is
/// opened.
async fn start_engine(
    config: Config,
    link: SocketAddr,
    trust: idn_web::TrustedProxies,
    voice: bool,
) -> std::io::Result<(Running, idn_site_manager::link::server::sidecar::Closed)> {
    let name = config.log_name.clone().unwrap_or_default();
    let listener = tokio::net::TcpListener::bind(link)
        .await
        .map_err(|e| said_as(&e, format_args!("the link's port {link}: {e}")))?;
    let link = listener.local_addr()?;
    // The volume holds the site CA and token secrets: this user's alone (as the sidecar).
    match idn_common::fsutil::private_dir(&config.data_dir) {
        Ok(_) => {}
        Err(e) => {
            log_named(
                &name,
                &format!(
                    "idn endpoint: {}: not made private: {e}",
                    config.data_dir.display()
                ),
            );
            std::fs::create_dir_all(&config.data_dir)?;
        }
    }
    let public = config.listen.public_urls.join(", ");
    let sm = SiteManager::start(config).await?;
    let probe = sm.closed_probe();
    // A key of this endpoint's own, never shown: the API is called in process only.
    let key = Arc::new(idn_open_protocol::random::token_hex(32));
    // (Voice, with `voice`, is started here, once: the link's port and the calls in
    // process share it.)
    let api = idn_site_manager::link::http::router_opts(
        sm.clone(),
        key.to_string(),
        idn_site_manager::link::http::RouterOptions {
            voice,
            voice_routes: None,
            trust: trust.clone(),
        },
    );
    let link_routes = api
        .clone()
        .layer(axum::middleware::from_fn_with_state(voice, only_link));
    let (stop_http, served) = idn_site_manager::link::http::serve_with(
        listener,
        link_routes,
        idn_site_manager::link::http::HttpLimits {
            trust,
            ..idn_site_manager::link::http::HttpLimits::from_env()
        },
    );
    let served_name = name.clone();
    let served = tokio::spawn(async move {
        if let Ok(Err(e)) = served.await {
            log_named(
                &served_name,
                &format!("idn endpoint: the link's server: {e}"),
            );
        }
    });
    log_named(
        &name,
        &format!(
            "IDN Site Manager {} in process: site CA {}, link on {link}, machines \
             reach it at {public}",
            env!("CARGO_PKG_VERSION"),
            sm.ca_fingerprint(),
        ),
    );
    Ok((
        Running {
            sm,
            api,
            key,
            link,
            stop_http,
            served,
        },
        probe,
    ))
}

/// The loopback port serves the machines' link (and `/healthz`), a screen session's
/// pictures (`/api/screen/{session}/ws`, opened with the one-time ticket `startScreen()`
/// gave), and with `voice` Voice at `/voice`: the rest of the API is the application's, in
/// process, never on a port.
async fn only_link(
    axum::extract::State(voice): axum::extract::State<bool>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let path = req.uri().path();
    if path == idn_link::transport::WS_PATH
        || path == "/healthz"
        || is_screen(path)
        || (voice && is_voice(path))
    {
        return next.run(req).await;
    }
    idn_web::axum::err(
        axum::http::StatusCode::NOT_FOUND,
        if voice {
            "only /idn/link, /healthz, a screen's WebSocket and /voice are served here"
        } else {
            "only /idn/link, /healthz and a screen's WebSocket are served here"
        },
    )
}

/// Whether `path` is Voice's (`/voice`, `/voice/…`).
fn is_voice(path: &str) -> bool {
    path.strip_prefix("/voice")
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// Whether `path` is a screen session's WebSocket (`/api/screen/{session}/ws`), and nothing
/// else of the API: the session one part of the path, letters and digits.
fn is_screen(path: &str) -> bool {
    path.strip_prefix("/api/screen/")
        .and_then(|rest| rest.strip_suffix("/ws"))
        .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric()))
}

/// The longest answer read whole for JavaScript: larger than any the API gives but a kept
/// file (a machine's logs are the largest).
const ANSWER_MOST: usize = 256 << 20;

/// An answer over [`ANSWER_MOST`].
fn answer_too_large() -> napi::Error {
    js_err(Code::TooLarge.why(format!(
        "the answer is over {} MiB: ask for it in parts (a Range header, where the route takes one)",
        ANSWER_MOST >> 20
    )))
}

/// What `requestRaw()` resolves to (index.d.ts `RawAnswer`).
#[napi(object)]
pub struct RawAnswer {
    pub status: u32,
    /// The answer's headers, names in lower case (one given twice: its values joined
    /// with `, `).
    pub headers: std::collections::HashMap<String, String>,
    pub body: napi::bindgen_prelude::Buffer,
}

/// One API request through the engine's router, in process (no socket), as the
/// application with its key: the sidecar's rules, checks, audit (`api`) and errors.
/// Voice's API (`/voice/api/…`) too: the key is an administrator there.
async fn call(
    api: axum::Router,
    key: &str,
    method: &str,
    path: &str,
    body: Body,
    ctype: Option<&str>,
) -> napi::Result<serde_json::Value> {
    let mut headers = std::collections::HashMap::new();
    if let Some(t) = ctype {
        headers.insert("content-type".to_owned(), t.to_owned());
    }
    let (status, _, bytes) = call_raw(api, key, method, path, body, &headers).await?;
    let body = if bytes.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| String::from_utf8_lossy(&bytes).into_owned().into())
    };
    Ok(serde_json::json!({ "status": status, "body": body }))
}

/// [`call`] with the caller's `headers`, answered as bytes: the status, the answer's
/// headers and its body.
async fn call_raw(
    api: axum::Router,
    key: &str,
    method: &str,
    path: &str,
    body: Body,
    headers: &std::collections::HashMap<String, String>,
) -> napi::Result<(u16, std::collections::HashMap<String, String>, Vec<u8>)> {
    use axum::http::{Method, Request, header};
    use tower::ServiceExt as _;
    let voice = path.starts_with("/voice/api/");
    if !path.starts_with("/api/") && !voice {
        return Err(js_err(format!(
            "{path:?}: the API's paths start /api/ (Voice's /voice/api/)"
        )));
    }
    if path == "/api/stream" || path.starts_with("/api/stream?") {
        return Err(js_err("the event stream is openStream(), not a request"));
    }
    let method = Method::from_bytes(method.to_ascii_uppercase().as_bytes())
        .map_err(|e| js_err(format!("{method:?}: {e}")))?;
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {key}"));
    for (name, value) in headers {
        let name = header::HeaderName::from_bytes(name.trim().as_bytes())
            .map_err(|e| js_err(format!("header {name:?}: {e}")))?;
        let value = header::HeaderValue::from_str(value)
            .map_err(|e| js_err(format!("header {name}: {e}")))?;
        req = req.header(name, value);
    }
    if voice {
        // Nothing crosses a network here: as private as HTTPS, which Voice asks for
        // before it gives a handset its credential.
        req = req.header("x-forwarded-proto", "https");
    }
    let mut req = req
        .body(body)
        .map_err(|e| js_err(format!("{path:?}: {e}")))?;
    if voice {
        // Voice's handlers take the caller's address: this process, on loopback.
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(SocketAddr::from((
                std::net::Ipv4Addr::LOCALHOST,
                0,
            ))));
    }
    let resp = match api.oneshot(req).await {
        Ok(r) => r,
        Err(never) => match never {},
    };
    let status = resp.status().as_u16();
    let mut answered: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for (name, value) in resp.headers() {
        let value = String::from_utf8_lossy(value.as_bytes()).into_owned();
        answered
            .entry(name.as_str().to_owned())
            .and_modify(|v| {
                v.push_str(", ");
                v.push_str(&value);
            })
            .or_insert(value);
    }
    // (One that says it is too long isn't read at all.)
    let says = resp
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok()?.parse::<u64>().ok());
    if says.is_some_and(|n| n > ANSWER_MOST as u64) {
        return Err(answer_too_large());
    }
    let bytes = axum::body::to_bytes(resp.into_body(), ANSWER_MOST)
        .await
        .map_err(|e| {
            if e.to_string().contains("length limit") {
                answer_too_large()
            } else {
                js_fault(e)
            }
        })?;
    Ok((status, answered, bytes.to_vec()))
}
