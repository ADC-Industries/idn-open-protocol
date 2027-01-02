//! The Voice server's port for its Site Manager alone: on 127.0.0.1, over TLS with a
//! certificate of its own, opened by the key of [`wire::KEY_FILE`]. There come the requests
//! under the Site Manager's `/voice` ([`crate::pass`]), taken as if they had come to a port of
//! Voice's own, and what the Site Manager asks itself ([`crate::asks`]).

use crate::asks::{self, copy_store};
use crate::data::Waiting;
use crate::keep::{Kept, View};
use crate::not_running;
use crate::pass;
use crate::remote::Remote;
use crate::start::Running;
use crate::wire::{
    self, Copied, Door, FeaturesAsk, OriginsAsk, PushAsk, PushStateAsk, PushStateNow, SessionsNow,
};
use axum::extract::{ConnectInfo, Request};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use idn_common::code::{Code, Refusal};
use idn_common::sync::LockOk as _;
use idn_voice::Voice;
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// The folder of the port's certificate, in Voice's.
const CERT: &str = "server";
/// Connections there at once: what one Site Manager passes on, and its own calls.
const CONNECTIONS: usize = 2048;
/// Its runtime's worker threads.
const WORKERS: usize = 2;

/// Voice's open store, for a copy of it, while Voice runs.
pub(crate) type StoreSlot = Arc<Mutex<Option<idn_store::Store>>>;

/// What answers there.
pub(crate) struct Back {
    kept: View<Running>,
    /// Voice's routes, under `/voice`.
    routes: axum::Router,
    remote: Remote,
    waiting: Arc<Waiting>,
    store: StoreSlot,
    /// Voice's folder.
    dir: PathBuf,
    /// The key as last read.
    key: Mutex<String>,
}

/// The port served. Dropped, it is closed and no longer said to be there.
pub(crate) struct Served {
    file: PathBuf,
    /// What it wrote there.
    said: Vec<u8>,
    /// Held: what is served runs on it.
    _rt: idn_common::runtime::OwnedRuntime,
}

impl Drop for Served {
    fn drop(&mut self) {
        // (Not what another program has written there since.)
        if std::fs::read(&self.file).is_ok_and(|now| now == self.said) {
            let _ = std::fs::remove_file(&self.file);
        }
    }
}

impl Back {
    pub(crate) fn new(
        kept: &Kept<Running>,
        remote: Remote,
        waiting: Arc<Waiting>,
        store: StoreSlot,
        dir: &Path,
    ) -> Back {
        Back {
            kept: kept.view(),
            routes: axum::Router::new().nest_service("/voice", kept.router()),
            remote,
            waiting,
            store,
            dir: dir.to_owned(),
            key: Mutex::default(),
        }
    }

    /// Its port opened, and said in Voice's folder.
    pub(crate) fn serve(self) -> io::Result<Served> {
        let (tls, cert_sha256) = idn_web::self_signed(
            &self.dir.join(CERT),
            "IDN Voice server (for its Site Manager)",
        )?;
        let file = self.dir.join(wire::SERVER_FILE);
        let rt = idn_common::runtime::build("idn-voice-back", Some(WORKERS))?;
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
        let door = Door {
            addr: listener.local_addr()?,
            cert_sha256,
        };
        let me = Arc::new(self);
        let app = axum::Router::new().fallback(move |req: Request| {
            let me = me.clone();
            async move { me.take(req).await }
        });
        let most = (CONNECTIONS, CONNECTIONS);
        idn_voice::serve_https(listener, tls, app, most, rt.handle())?;
        let said = serde_json::to_vec(&door).map_err(io::Error::other)?;
        idn_common::fsutil::write_private(&file, &said)?;
        Ok(Served {
            file,
            said,
            _rt: rt,
        })
    }

    async fn take(self: Arc<Self>, mut req: Request) -> Response {
        let local = |c: &ConnectInfo<SocketAddr>| c.0.ip().to_canonical().is_loopback();
        let ext = req.extensions();
        if !ext.get::<ConnectInfo<SocketAddr>>().is_some_and(local) {
            return idn_web::axum::err(
                StatusCode::FORBIDDEN,
                "only this machine's Site Manager may ask this",
            );
        }
        let ours = req.uri().path().starts_with(wire::SERVER_PREFIX);
        let headers = req.headers_mut();
        let given = headers.remove(pass::KEY);
        let peer = headers.remove(pass::PEER);
        let text = |v: &axum::http::HeaderValue| v.to_str().unwrap_or_default().to_owned();
        let given = match ours {
            true => idn_web::bearer(req.headers())
                .unwrap_or_default()
                .to_owned(),
            false => given.as_ref().map(text).unwrap_or_default(),
        };
        if !self.good(&given) {
            return idn_web::axum::err(
                StatusCode::UNAUTHORIZED,
                "not the Site Manager's key (host.key)",
            );
        }
        if ours {
            return self.asked(req).await;
        }
        let Some(peer) = peer.and_then(|p| text(&p).parse::<SocketAddr>().ok()) else {
            return idn_web::axum::err(StatusCode::BAD_REQUEST, "no address it came from");
        };
        // (A request passed on is a sign of life: one that signs in with what the site must
        // say isn't refused for a Site Manager that was just started.)
        if !self.remote.reached() {
            let remote = self.remote.clone();
            let _ = tokio::task::spawn_blocking(move || remote.awake()).await;
        }
        req.extensions_mut().insert(ConnectInfo(peer));
        use tower::ServiceExt as _;
        match self.routes.clone().oneshot(req).await {
            Ok(answer) => answer,
            Err(never) => match never {},
        }
    }

    /// One of the Site Manager's own calls.
    async fn asked(self: Arc<Self>, req: Request) -> Response {
        let (method, path) = (req.method().clone(), req.uri().path().to_owned());
        let Ok(body) = axum::body::to_bytes(req.into_body(), wire::BODY_MOST).await else {
            return idn_web::axum::err(StatusCode::PAYLOAD_TOO_LARGE, "too large, or not whole");
        };
        let me = self.clone();
        let done =
            tokio::task::spawn_blocking(move || me.answer(method.as_str(), &path, &body)).await;
        let answer = done.unwrap_or_else(|_| Err(Code::Internal.why("the call failed here")));
        match answer {
            Ok(json) => ([(header::CONTENT_TYPE, "application/json")], json).into_response(),
            Err(e) => {
                // (Who asked reads the code.)
                let status = match e.code {
                    Code::BadRequest => StatusCode::BAD_REQUEST,
                    Code::NotFound => StatusCode::NOT_FOUND,
                    Code::Internal => StatusCode::INTERNAL_SERVER_ERROR,
                    _ => StatusCode::CONFLICT,
                };
                idn_web::axum::refused(status, e.code, e)
            }
        }
    }

    /// Whether `given` is the key: compared by their SHA-256, in constant time.
    fn good(&self, given: &str) -> bool {
        let sha = |t: &str| idn_open_protocol::hash::sha256_hex(t.as_bytes());
        let same = |want: &str| {
            !want.is_empty()
                && idn_open_protocol::trust::proto::same_secret(
                    sha(given).as_bytes(),
                    sha(want).as_bytes(),
                )
        };
        if given.is_empty() {
            return false;
        }
        let mut key = self.key.lock_ok();
        if same(&key) {
            return true;
        }
        // (Not read yet, or made anew by the Site Manager since.)
        let now = idn_common::fsutil::read_private(&self.dir.join(wire::KEY_FILE));
        *key = String::from_utf8_lossy(&now.unwrap_or_default())
            .trim()
            .to_owned();
        same(&key)
    }

    fn voice(&self) -> Result<Voice, Refusal> {
        let v = self.kept.with(|r| r.voice.clone()).flatten();
        v.ok_or_else(not_running)
    }

    /// The answer to one call, as JSON. (On a thread that may wait.)
    pub(crate) fn answer(&self, method: &str, path: &str, body: &[u8]) -> Result<Vec<u8>, Refusal> {
        match (method, path) {
            ("POST", wire::LOOK) => {
                self.remote.started();
                nothing()
            }
            ("POST", wire::FEATURES) => {
                let ask: FeaturesAsk = read(body)?;
                let v = self.voice()?;
                if let Some(options) = ask.started_with {
                    self.remote.start_with(options);
                }
                json(&asks::set_features(v, &ask)?)
            }
            ("POST", wire::ORIGINS) => {
                let ask: OriginsAsk = read(body)?;
                asks::set_origins(&self.voice()?, &ask.origins, &ask.by)?;
                nothing()
            }
            ("GET", wire::SESSIONS) => json(&SessionsNow {
                sessions: asks::sessions(&self.voice()?),
            }),
            ("POST", wire::PUSH) => {
                let ask: PushAsk = read(body)?;
                let v = self.voice()?;
                json(&v.send_data(&ask.keys, &ask.topic, &ask.payload)?)
            }
            ("POST", wire::PUSH_STATE) => {
                let ask: PushStateAsk = read(body)?;
                let sessions = asks::data_state(&self.voice()?, ask.push)?;
                json(&PushStateNow { sessions })
            }
            ("POST", wire::ANSWER) => {
                self.waiting.answer(read(body)?);
                nothing()
            }
            ("POST", wire::STORE) => {
                let kv = self.store.lock_ok().clone().ok_or_else(not_running)?;
                let file = match kv.is_postgres() {
                    true => None,
                    false => copy_store(&kv, &self.dir)?
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned()),
                };
                json(&Copied { file })
            }
            _ => Err(Code::NotFound.why("no such call")),
        }
    }
}

/// A call's body; without the parser's words: they may quote app data.
fn read<T: DeserializeOwned>(body: &[u8]) -> Result<T, Refusal> {
    serde_json::from_slice(body).map_err(|_| Code::BadRequest.why("a body this call doesn't take"))
}

fn json(v: &impl Serialize) -> Result<Vec<u8>, Refusal> {
    serde_json::to_vec(v).map_err(|e| Code::Internal.why(e))
}

fn nothing() -> Result<Vec<u8>, Refusal> {
    Ok(b"{}".to_vec())
}
