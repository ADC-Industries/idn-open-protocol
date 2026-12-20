//! One endpoint: a Site Manager running as an application's own endpoint
//! (the sidecar's mode), on a Tokio runtime of its own, with its state folder, its site
//! CA and a loopback port for the machines' WebSocket link.

use crate::js_err;
use crate::stream::{NativeStream, StreamOptions};
use axum::body::Body;
use idn_common::sync::LockOk as _;
use idn_site_manager::link::server::{Config, SidecarOptions, SiteManager};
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
    /// The addresses tokens give machines: `wss://tenant.example.com/idn/link`.
    pub public_urls: Vec<String>,
    /// Where the machines' WebSocket link is served, for the application to forward
    /// `/idn/link` to: `127.0.0.1:0` unless set (a free port; `info().linkAddress`).
    /// Loopback only (`127.0.0.1` or `[::1]`).
    pub link: Option<String>,
    /// UDP for the link's QUIC upgrade (`0.0.0.0:29206`); off unless set.
    pub quic: Option<String>,
    /// Where machines reach the QUIC port, `host:port` as forwarded (sidecar §SC.7).
    pub quic_public: Option<String>,
    /// STUN servers for hole punching (only with `quic`); empty: none.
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
    /// The endpoint's own runtime: everything the engine spawns runs on it, so closing
    /// it ends every task that holds the engine, and the database closes.
    rt: Mutex<Option<tokio::runtime::Runtime>>,
    handle: tokio::runtime::Handle,
    phase: AtomicU8,
    running: Mutex<Option<Running>>,
    /// Tells when the engine (and its database) has closed.
    probe: Mutex<Option<idn_site_manager::link::server::sidecar::Closed>>,
    /// Held by `start()` until its engine is running or stopped again, and by `close()`
    /// while it closes: a close waits for a start in progress.
    lifecycle: tokio::sync::Mutex<()>,
    /// The first `close()`'s answer once it has finished (whether the database closed):
    /// a later `close()` waits for it and answers the same.
    close_done: tokio::sync::watch::Sender<Option<bool>>,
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

    /// Runs `f` on the endpoint's runtime (the engine spawns tasks of its own as it goes:
    /// they must live and die with it) and waits for it from napi's.
    pub(crate) async fn on_runtime<T: Send + 'static>(
        &self,
        f: impl std::future::Future<Output = napi::Result<T>> + Send + 'static,
    ) -> napi::Result<T> {
        self.handle
            .spawn(f)
            .await
            .map_err(|e| js_err(format_args!("the endpoint stopped meanwhile ({e})")))?
    }

    /// Spawns `f` on the endpoint's runtime, not waited for.
    pub(crate) fn spawn(&self, f: impl std::future::Future<Output = ()> + Send + 'static) {
        drop(self.handle.spawn(f));
    }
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

fn not_running(phase: u8) -> napi::Error {
    js_err(match phase {
        NEW => "the endpoint isn't started (start() first)",
        STARTING => "the endpoint is starting",
        CLOSING | CLOSED => "the endpoint is closed",
        FAILED => "the endpoint failed to start; close() it and make another",
        _ => "the endpoint isn't running",
    })
}

/// A Site Manager as the application's own endpoint, in process.
#[napi]
pub struct NativeEndpoint {
    inner: Arc<Inner>,
}

#[napi]
impl NativeEndpoint {
    /// Checks the options and makes the endpoint's runtime; nothing runs until `start()`.
    #[napi(constructor)]
    pub fn new(o: EndpointOptions) -> napi::Result<Self> {
        crate::install_logger();
        if o.data_dir.trim().is_empty() {
            return Err(js_err("dataDir is needed (the endpoint's state folder)"));
        }
        let addr = |what: &str, v: &str| -> napi::Result<SocketAddr> {
            v.trim()
                .parse()
                .map_err(|e| js_err(format_args!("{what}: {v:?}: {e} (an ip:port)")))
        };
        let link = addr("link", o.link.as_deref().unwrap_or("127.0.0.1:0"))?;
        // The link's port is for the application to forward to on this host, never a
        // listener others reach (§J.6).
        if !link.ip().to_canonical().is_loopback() {
            return Err(js_err(format_args!(
                "link: {link}: a loopback address only (127.0.0.1 or [::1], with a port)"
            )));
        }
        let quic = o.quic.as_deref().map(|q| addr("quic", q)).transpose()?;
        if let Some(p) = &o.quic_public
            && !idn_nat::punch::valid_public(p)
        {
            return Err(js_err(format_args!("quicPublic: {p:?}: a host:port")));
        }
        let mut config = Config {
            data_dir: PathBuf::from(&o.data_dir),
            quic,
            public_urls: o
                .public_urls
                .iter()
                .map(|u| u.trim().to_owned())
                .filter(|u| !u.is_empty())
                .collect(),
            quic_public: o.quic_public.map(|p| p.trim().to_owned()),
            sidecar: Some(SidecarOptions {
                revocations_first: o.revocations_first.unwrap_or(true),
                voice: false,
            }),
            snapshot_dirs: o
                .snapshot_dirs
                .unwrap_or_default()
                .into_iter()
                .map(PathBuf::from)
                .collect(),
            ..Config::default()
        };
        if let Some(st) = &o.store {
            // The URL isn't repeated in an error: it may hold a password.
            if !idn_store::is_postgres_conn(st.url.trim()) {
                return Err(js_err(
                    "store.url: a postgres:// URL or a key=value connection string",
                ));
            }
            let schema = st.schema.as_deref().map_or("idn", str::trim);
            let mut pg = idn_store::PgConfig::new(st.url.trim(), schema)
                .map_err(|e| js_err(format_args!("store.schema: {e}")))?
                .migrate(st.migrate.unwrap_or(false));
            if let Some(ca) = st.ca.as_deref().map(str::trim).filter(|c| !c.is_empty()) {
                pg = pg.ca(std::path::Path::new(ca));
            }
            // Neither key is repeated in an error.
            let key = |what: &str, v: &Option<String>| -> napi::Result<Option<[u8; 32]>> {
                let Some(v) = v.as_deref().map(str::trim).filter(|v| !v.is_empty()) else {
                    return Ok(None);
                };
                idn_common::hex::unhex(v)
                    .and_then(|b| <[u8; 32]>::try_from(b).ok())
                    .map(Some)
                    .ok_or_else(|| js_err(format_args!("store.{what}: 32 bytes as 64 hex digits")))
            };
            pg = match (key("key", &st.key)?, key("keyOld", &st.key_old)?) {
                (Some(k), old) => pg.files_key(k, old),
                (None, Some(old)) => pg.files_key_old(old),
                (None, None) => pg,
            };
            config.store_at = Some(idn_store::Backend::Postgres(pg));
        }
        if let Some(s) = o.stun {
            config.stun = s.into_iter().filter(|s| !s.trim().is_empty()).collect();
        }
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(o.worker_threads.unwrap_or(2).clamp(1, 16) as usize)
            .max_blocking_threads(o.max_blocking_threads.unwrap_or(32).clamp(4, 512) as usize)
            .thread_name("idn-endpoint")
            .enable_all()
            .build()
            .map_err(js_err)?;
        let handle = rt.handle().clone();
        Ok(NativeEndpoint {
            inner: Arc::new(Inner {
                config,
                link,
                rt: Mutex::new(Some(rt)),
                handle,
                phase: AtomicU8::new(NEW),
                running: Mutex::new(None),
                probe: Mutex::new(None),
                lifecycle: tokio::sync::Mutex::new(()),
                close_done: tokio::sync::watch::Sender::new(None),
            }),
        })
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
                _ => js_err("start() once per endpoint"),
            });
        }
        let _starting = inner.lifecycle.lock().await;
        // A close() that came first has the runtime already.
        let p = inner.phase.load(Ordering::Acquire);
        if p != STARTING {
            return Err(not_running(p));
        }
        let (config, link) = (inner.config.clone(), inner.link);
        let started = inner
            .on_runtime(async move { start_engine(config, link).await.map_err(js_err) })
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
                        Err(js_err("the endpoint was closed while it started"))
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
                Err(e)
            }
        }
    }

    /// Where the link is served, the site CA, the state folder, and whether it runs.
    #[napi]
    pub fn info(&self) -> serde_json::Value {
        info(&self.inner)
    }

    /// A request to the engine's API, in process (the sidecar's routes, sidecar §SC.2 and
    /// idn-site-manager.md §SM.11): `method`, `path` (`/api/…`, with its query), and a JSON
    /// `body`, or `text` sent as plain text (a module's TOML). Resolves to `{status, body}`
    /// whatever the status; `body` is the answer's JSON (null when empty).
    #[napi]
    pub async fn request(
        &self,
        method: String,
        path: String,
        body: Option<serde_json::Value>,
        text: Option<String>,
    ) -> napi::Result<serde_json::Value> {
        let (api, key) = self.inner.api()?;
        let (body, ctype) = match (body, text) {
            (_, Some(t)) => (Body::from(t), Some("text/plain; charset=utf-8")),
            (Some(serde_json::Value::Null) | None, None) => (Body::empty(), None),
            (Some(v), None) => (
                Body::from(serde_json::to_vec(&v).map_err(js_err)?),
                Some("application/json"),
            ),
        };
        self.inner
            .on_runtime(async move { call(api, &key, &method, &path, body, ctype).await })
            .await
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
                let f = tokio::fs::File::open(&file)
                    .await
                    .map_err(|e| js_err(format_args!("{file}: {e}")))?;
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
    }

    /// Stops cleanly (the sidecar's SIGTERM, §SC.7): no new links or streams, the store's
    /// commit in progress finished, every link closed, the link server stopped (open
    /// connections cut after 4 s), then the endpoint's runtime and the database closed.
    /// Well within 10 s. Resolves to `{closed}`: whether the database was closed by then.
    /// A `start()` in progress finishes first (its engine stopped again, the start
    /// rejected); a second `close()` waits for the first and resolves the same.
    #[napi]
    pub async fn close(&self) -> napi::Result<serde_json::Value> {
        let inner = self.inner.clone();
        let first = inner
            .phase
            .try_update(Ordering::AcqRel, Ordering::Acquire, |p| {
                (p != CLOSING && p != CLOSED).then_some(CLOSING)
            })
            .is_ok();
        if !first {
            let mut done = inner.close_done.subscribe();
            let closed = *done.wait_for(Option::is_some).await.map_err(js_err)?;
            return Ok(serde_json::json!({ "closed": closed.unwrap_or(false) }));
        }
        let _closing = inner.lifecycle.lock().await;
        let running = inner.running.lock_ok().take();
        if let Some(running) = running {
            stop_engine(&inner, running).await;
        }
        // The runtime last: what is still running on it (a link's task, a stream, a disk
        // step) ends with it, and with them the last handles to the engine.
        let rt = inner.rt.lock_ok().take();
        let probe = inner.probe.lock_ok().take();
        let closed = tokio::task::spawn_blocking(move || {
            if let Some(rt) = rt {
                rt.shutdown_timeout(Duration::from_secs(1));
            }
            let Some(p) = probe else {
                return true;
            };
            let until = std::time::Instant::now() + Duration::from_millis(500);
            while !p.is_closed() && std::time::Instant::now() < until {
                std::thread::sleep(Duration::from_millis(10));
            }
            p.is_closed()
        })
        .await
        .unwrap_or_else(|e| {
            idn_open_protocol::log::log(&format!("idn endpoint: closing: {e}"));
            false
        });
        inner.phase.store(CLOSED, Ordering::Release);
        inner.close_done.send_replace(Some(closed));
        if !closed {
            idn_open_protocol::log::log(
                "idn endpoint: closed with the database still open: it is checked at the next start",
            );
        }
        Ok(serde_json::json!({ "closed": closed }))
    }
}

/// Stops a running engine cleanly (the sidecar's SIGTERM, §SC.7): the engine's own stop,
/// then the link server's, each 4 s at most. The runtime is left to the caller.
async fn stop_engine(inner: &Inner, running: Running) {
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
            let _ = tokio::time::timeout(Duration::from_secs(4), sm.shutdown()).await;
            let _ = stop_http.send(true);
            let _ = tokio::time::timeout(Duration::from_secs(4), served).await;
            drop(sm);
            Ok(())
        })
        .await;
    if let Err(e) = stopped {
        idn_open_protocol::log::log(&format!("idn endpoint: closing: {e}"));
    }
}

fn info(inner: &Inner) -> serde_json::Value {
    let phase = inner.phase.load(Ordering::Relaxed);
    let r = inner.running.lock_ok();
    let link = r.as_ref().map(|r| r.link);
    serde_json::json!({
        "running": phase == RUNNING,
        "dataDir": inner.config.data_dir.display().to_string(),
        "publicUrls": inner.config.public_urls,
        "linkAddress": link.map(|a| a.to_string()),
        "linkHost": link.map(|a| a.ip().to_string()),
        "linkPort": link.map(|a| a.port()),
        "caFingerprint": r.as_ref().map(|r| r.sm.ca_fingerprint()),
        "version": env!("CARGO_PKG_VERSION"),
    })
}

/// The engine started, and the loopback server for its link. The port is taken first, so
/// a port in use fails before the database is opened.
async fn start_engine(
    config: Config,
    link: SocketAddr,
) -> std::io::Result<(Running, idn_site_manager::link::server::sidecar::Closed)> {
    let listener = tokio::net::TcpListener::bind(link)
        .await
        .map_err(|e| idn_common::err::other(format_args!("the link's port {link}: {e}")))?;
    let link = listener.local_addr()?;
    // The volume holds the site CA and token secrets: this user's alone (as the sidecar).
    match idn_common::fsutil::private_dir(&config.data_dir) {
        Ok(_) => {}
        Err(e) => {
            idn_open_protocol::log::log(&format!(
                "idn endpoint: {}: not made private: {e}",
                config.data_dir.display()
            ));
            std::fs::create_dir_all(&config.data_dir)?;
        }
    }
    let public = config.public_urls.join(", ");
    let sm = SiteManager::start(config).await?;
    let probe = sm.closed_probe();
    // A key of this endpoint's own, never shown: the API is called in process only.
    let key = Arc::new(idn_open_protocol::random::token_hex(32));
    let api = idn_site_manager::link::http::router_with(sm.clone(), key.to_string(), false);
    let link_routes = api.clone().layer(axum::middleware::from_fn(only_link));
    let (stop_http, served) = idn_site_manager::link::http::serve(listener, link_routes);
    let served = tokio::spawn(async move {
        if let Ok(Err(e)) = served.await {
            idn_open_protocol::log::log(&format!("idn endpoint: the link's server: {e}"));
        }
    });
    idn_open_protocol::log::log(&format!(
        "IDN Site Manager {} in process: site CA {}, link on {link}, machines \
         reach it at {public}",
        env!("CARGO_PKG_VERSION"),
        sm.ca_fingerprint(),
    ));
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

/// The loopback port serves the machines' link (and `/healthz`) only: the API is the
/// application's, in process, never on a port.
async fn only_link(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    match req.uri().path() {
        idn_link::transport::WS_PATH | "/healthz" => next.run(req).await,
        _ => idn_web::axum::err(
            axum::http::StatusCode::NOT_FOUND,
            "only /idn/link and /healthz are served here",
        ),
    }
}

/// One API request through the engine's router, in process (no socket), as the
/// application with its key: the sidecar's rules, checks, audit (`api`) and errors.
async fn call(
    api: axum::Router,
    key: &str,
    method: &str,
    path: &str,
    body: Body,
    ctype: Option<&str>,
) -> napi::Result<serde_json::Value> {
    use axum::http::{Method, Request, header};
    use tower::ServiceExt as _;
    if !path.starts_with("/api/") {
        return Err(js_err(format_args!(
            "{path:?}: the API's paths start /api/"
        )));
    }
    if path == "/api/stream" || path.starts_with("/api/stream?") {
        return Err(js_err("the event stream is openStream(), not a request"));
    }
    let method = Method::from_bytes(method.to_ascii_uppercase().as_bytes())
        .map_err(|e| js_err(format_args!("{method:?}: {e}")))?;
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {key}"));
    if let Some(t) = ctype {
        req = req.header(header::CONTENT_TYPE, t);
    }
    let req = req
        .body(body)
        .map_err(|e| js_err(format_args!("{path:?}: {e}")))?;
    let resp = match api.oneshot(req).await {
        Ok(r) => r,
        Err(never) => match never {},
    };
    let status = resp.status().as_u16();
    // Larger than any answer the API gives (a machine's logs are the largest).
    let bytes = axum::body::to_bytes(resp.into_body(), 256 << 20)
        .await
        .map_err(js_err)?;
    let body = if bytes.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| String::from_utf8_lossy(&bytes).into_owned().into())
    };
    Ok(serde_json::json!({ "status": status, "body": body }))
}
