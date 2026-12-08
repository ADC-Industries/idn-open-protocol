//! Live streams over the link on the Node (idn-link.md §L.9.3): the machine's services the
//! site may open (`[[service]]` loopback targets, or a host's handlers), forwards
//! (`[[forward]]`: a loopback listener that opens a site service per TCP connection), and
//! streams a program opens itself ([`LinkClient::open_stream`], the local API's WebSocket
//! `GET /streams/{service}`, `Handle::link().open_stream`).
//!
//! At most `[streams] max` (64) streams are open on the link at once, both ways; one with
//! no bytes either way for `[streams] idle_s` (1800 s) is ended; a link that drops ends
//! them all (the programs reconnect). Each open and refusal is logged with the service
//! and the reason. Services and forwards come from the machine's own files only: a pushed
//! file can't open this machine's ports to the site.

use crate::link::client::LinkClient;
use idn_common::sync::LockOk as _;
use idn_link::config::{ForwardConfig, ServiceConfig};
use idn_link::stream::{self, Counter, LinkStream};
use idn_link::transport::{Recv, Send};
use idn_link::wire::{self, Item};
use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How long a service's loopback target may take to accept.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// A stream the site opened to a service a host serves ([`Streams::serve`]).
pub struct Incoming {
    /// The service asked for.
    pub service: String,
    /// The item's JSON payload: `{}`, or for a stream relayed from another machine
    /// `{"from": {"fp", "name"}}` (idn-link.md §L.9.3).
    pub payload: serde_json::Value,
    /// The bytes both ways.
    pub stream: LinkStream,
}

impl Incoming {
    /// The machine a relayed stream comes from: (fingerprint, name).
    pub fn from_machine(&self) -> Option<(String, String)> {
        let f = self.payload.get("from")?;
        let s = |k: &str| f.get(k).and_then(|v| v.as_str()).unwrap_or("").to_owned();
        Some((s("fp"), s("name")))
    }
}

impl std::fmt::Debug for Incoming {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Incoming")
            .field("service", &self.service)
            .field("payload", &self.payload)
            .finish_non_exhaustive()
    }
}

/// What takes a host's service's streams: called once per stream, on the link's runtime
/// (spawn for anything long).
pub type Handler = Arc<dyn Fn(Incoming) + std::marker::Send + Sync>;

/// The link's streams: the cap, the idle end, the services. Held by the [`LinkClient`].
pub struct Streams {
    open: Counter,
    max: AtomicUsize,
    idle_s: AtomicU64,
    /// `[[service]]`: name → loopback target, as the settings last said.
    configured: Mutex<HashMap<String, SocketAddr>>,
    /// A host's own services, kept across settings changes.
    handlers: Mutex<HashMap<String, (stream::Class, Handler)>>,
}

impl Default for Streams {
    fn default() -> Streams {
        Streams {
            open: Counter::default(),
            max: AtomicUsize::new(stream::MAX_DEFAULT),
            idle_s: AtomicU64::new(stream::IDLE_DEFAULT.as_secs()),
            configured: Mutex::default(),
            handlers: Mutex::default(),
        }
    }
}

fn say(m: &str) {
    idn_open_protocol::log::log(&format!("link: stream {m}"));
}

/// A loopback address (`127.x.y.z:port`, `[::1]:port`, `localhost:port`); refused otherwise.
pub fn loopback_addr(s: &str) -> io::Result<SocketAddr> {
    let s = s.trim();
    let a: SocketAddr = match s.strip_prefix("localhost:") {
        Some(p) => p
            .parse::<u16>()
            .map(|p| SocketAddr::from(([127, 0, 0, 1], p)))
            .map_err(|_| idn_common::err::invalid_input(format!("{s}: not a host:port")))?,
        None => s
            .parse()
            .map_err(|_| idn_common::err::invalid_input(format!("{s}: not a host:port")))?,
    };
    if a.ip().to_canonical().is_loopback() && a.port() != 0 {
        Ok(a)
    } else {
        Err(idn_common::err::invalid_input(format!(
            "{s}: a loopback address only (127.0.0.1, ::1, localhost)"
        )))
    }
}

/// `[[service]]` checked: name → target, and what was wrong with the rest.
pub fn services_from(list: &[ServiceConfig]) -> (HashMap<String, SocketAddr>, Vec<String>) {
    let mut ok = HashMap::new();
    let mut warnings = Vec::new();
    for s in list {
        if !wire::valid_kind(&s.name) || s.name.starts_with("idn.") {
            warnings.push(format!(
                "[[service]] \"{}\": a name of lower-case letters, digits, '.', '-', '_' (not idn.)",
                s.name
            ));
            continue;
        }
        match loopback_addr(&s.target) {
            Ok(a) => {
                if ok.insert(s.name.clone(), a).is_some() {
                    warnings.push(format!("[[service]] \"{}\": a second one; the last kept", s.name));
                }
            }
            Err(e) => warnings.push(format!("[[service]] \"{}\": {e}", s.name)),
        }
    }
    (ok, warnings)
}

/// `[[forward]]` checked: (listen, service), and what was wrong with the rest.
pub fn forwards_from(list: &[ForwardConfig]) -> (Vec<(SocketAddr, String)>, Vec<String>) {
    let mut ok: Vec<(SocketAddr, String)> = Vec::new();
    let mut warnings = Vec::new();
    for f in list {
        if !wire::valid_kind(&f.service) {
            warnings.push(format!("[[forward]] {}: no valid service \"{}\"", f.listen, f.service));
            continue;
        }
        match loopback_addr(&f.listen) {
            Ok(a) if ok.iter().any(|(b, _)| *b == a) => {
                warnings.push(format!("[[forward]] {a}: a second one; ignored"))
            }
            Ok(a) => ok.push((a, f.service.clone())),
            Err(e) => warnings.push(format!("[[forward]] {e}")),
        }
    }
    (ok, warnings)
}

impl Streams {
    /// The cap (at least 1) and the idle end (at least 10 s), as `[streams]` says.
    pub fn set_limits(&self, max: usize, idle: Duration) {
        self.max.store(max.max(1), Ordering::Relaxed);
        self.idle_s.store(idle.as_secs().max(10), Ordering::Relaxed);
    }

    /// The `[[service]]` list in force from now on (streams open keep going).
    pub fn set_services(&self, services: HashMap<String, SocketAddr>) {
        *self.configured.lock_ok() = services;
    }

    /// A host's own service: each stream the site opens to `name` goes to `handler`
    /// (before a `[[service]]` of the same name). Replaces one served under that name. Its
    /// side of each stream is sent in `class` (or the class the opener asked for).
    pub fn serve(
        &self,
        name: &str,
        class: stream::Class,
        handler: impl Fn(Incoming) + std::marker::Send + Sync + 'static,
    ) -> io::Result<()> {
        if !wire::valid_kind(name) || name.starts_with("idn.") {
            return Err(idn_common::err::invalid_input(
                "service: lower-case letters, digits, '.', '-', '_'; not idn.",
            ));
        }
        self.handlers
            .lock_ok()
            .insert(name.to_owned(), (class, Arc::new(handler)));
        Ok(())
    }

    /// No longer serves `name` in-process.
    pub fn unserve(&self, name: &str) {
        self.handlers.lock_ok().remove(name);
    }

    /// Streams open now, both ways.
    pub fn open_now(&self) -> usize {
        self.open.now()
    }

    fn idle(&self) -> Duration {
        Duration::from_secs(self.idle_s.load(Ordering::Relaxed))
    }

    fn slot(&self) -> Option<stream::Slot> {
        self.open.take(self.max.load(Ordering::Relaxed))
    }

    /// An `OP_STREAM` the Site Manager opened (idn-link.md §L.9.3): to a host's handler,
    /// else to a `[[service]]` target; refused over the cap, unknown otherwise.
    pub(crate) async fn accepted(&self, it: Item, s: Send, r: Recv) {
        let service = it.kind.clone();
        let payload: serde_json::Value =
            serde_json::from_slice(&it.payload).unwrap_or_else(|_| serde_json::json!({}));
        let from = payload
            .pointer("/from/name")
            .and_then(|v| v.as_str())
            .map(|n| format!(" (from {n})"))
            .unwrap_or_default();
        let Some(slot) = self.slot() else {
            say(&format!("{service}{from} refused: {}", stream::TOO_MANY));
            stream::refuse(s, wire::ST_REFUSED, stream::TOO_MANY).await;
            return;
        };
        let asked = stream::class_in(&payload);
        let handler = self.handlers.lock_ok().get(&service).cloned();
        if let Some((theirs, h)) = handler {
            let class = asked.unwrap_or(theirs);
            if let Ok(st) = stream::accept(s, r, Some(self.idle()), Some(slot), class).await {
                say(&format!("{service}{from} opened (in-process)"));
                h(Incoming {
                    service,
                    payload,
                    stream: st,
                });
            }
            return;
        }
        let target = self.configured.lock_ok().get(&service).copied();
        let Some(target) = target else {
            say(&format!("{service}{from} refused: no such service"));
            stream::refuse(s, wire::ST_UNKNOWN, "no such service").await;
            return;
        };
        let tcp = match tokio::time::timeout(CONNECT_TIMEOUT, tokio::net::TcpStream::connect(target))
            .await
        {
            Ok(Ok(t)) => t,
            Ok(Err(e)) => {
                say(&format!("{service}{from} refused: {target}: {e}"));
                stream::refuse(s, wire::ST_ERROR, &format!("{target}: {e}")).await;
                return;
            }
            Err(_) => {
                say(&format!("{service}{from} refused: {target}: no answer"));
                stream::refuse(s, wire::ST_ERROR, &format!("{target}: no answer")).await;
                return;
            }
        };
        let _ = tcp.set_nodelay(true);
        let class = asked.unwrap_or_default();
        let Ok(mut st) = stream::accept(s, r, Some(self.idle()), Some(slot), class).await else {
            return;
        };
        say(&format!("{service}{from} opened (to {target})"));
        let mut tcp = tcp;
        let r = stream::splice(&mut st, &mut tcp).await;
        ended(&service, r);
    }
}

fn ended(service: &str, r: io::Result<(u64, u64)>) {
    match r {
        Ok((a, b)) => say(&format!("{service} ended ({a} bytes in, {b} out)")),
        Err(e) => say(&format!("{service} ended: {e}")),
    }
}

impl LinkClient {
    /// Opens a site service over the link (idn-link.md §L.9.3): the stream once the Site
    /// Manager answered; `NotConnected` while the link is down, `PermissionDenied` when
    /// refused (not allowed, too many streams), `NotFound` for no such service. Both sides
    /// send in `class`.
    pub async fn open_stream(&self, service: &str, class: stream::Class) -> io::Result<LinkStream> {
        let link = self
            .link_now()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "not connected"))?;
        let streams = self.streams();
        let Some(slot) = streams.slot() else {
            say(&format!("{service} not opened: {}", stream::TOO_MANY));
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("{service}: refused: {}", stream::TOO_MANY),
            ));
        };
        let r = stream::open(
            &link,
            service,
            &serde_json::json!({}),
            Some(streams.idle()),
            Some(slot),
            class,
        )
        .await;
        match &r {
            Ok(_) => say(&format!("{service} opened to the site")),
            Err(e) => say(&format!("{service} not opened: {e}")),
        }
        r
    }
}

/// Starts the forwards (`[[forward]]`) on the link's runtime until `stop`: each listens on
/// its loopback address and opens its service for each TCP connection. A port another
/// program holds is tried again every second (the last settings' forward may still hold
/// it a moment), logged once. Connections open keep going after a stop.
pub fn start_forwards(node: &LinkClient, forwards: Vec<(SocketAddr, String)>, stop: Arc<AtomicBool>) {
    for (listen, service) in forwards {
        let node = node.clone();
        let stop = stop.clone();
        crate::link::client::runtime().spawn(async move {
            forward(node, listen, service, stop).await;
        });
    }
}

async fn forward(node: LinkClient, listen: SocketAddr, service: String, stop: Arc<AtomicBool>) {
    let mut said = false;
    let l = loop {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        match tokio::net::TcpListener::bind(listen).await {
            Ok(l) => break l,
            Err(e) => {
                if !said {
                    say(&format!("forward {listen} → {service}: {e}; tried again"));
                    said = true;
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    };
    say(&format!("forward {listen} → {service} listening"));
    loop {
        // (Ended with the settings that started it, or with the link: the Node stopping.)
        if stop.load(Ordering::Relaxed) || node.stopped() {
            return;
        }
        let (mut tcp, _) = match tokio::time::timeout(Duration::from_millis(250), l.accept()).await {
            Err(_) => continue,
            Ok(Ok(x)) => x,
            Ok(Err(_)) => {
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
        };
        let _ = tcp.set_nodelay(true);
        let node = node.clone();
        let service = service.clone();
        tokio::spawn(async move {
            // (Refused or unreachable: the connection is closed, as a server that isn't there.)
            if let Ok(mut st) = node.open_stream(&service, stream::Class::Normal).await {
                let r = stream::splice(&mut st, &mut tcp).await;
                ended(&service, r);
            }
        });
    }
}

/// The local API's `GET /streams/{service}` (idn-link.md §L.9.3): the service opened, then
/// the WebSocket's binary messages carry the bytes both ways.
pub async fn websocket(
    node: LinkClient,
    service: String,
    ws: axum::extract::WebSocketUpgrade,
) -> axum::response::Response {
    use axum::http::StatusCode;
    let mut st = match node.open_stream(&service, stream::Class::Normal).await {
        Ok(s) => s,
        Err(e) => {
            let code = match e.kind() {
                io::ErrorKind::NotFound => StatusCode::NOT_FOUND,
                io::ErrorKind::PermissionDenied => StatusCode::FORBIDDEN,
                io::ErrorKind::NotConnected => StatusCode::SERVICE_UNAVAILABLE,
                io::ErrorKind::InvalidInput => StatusCode::BAD_REQUEST,
                io::ErrorKind::TimedOut => StatusCode::GATEWAY_TIMEOUT,
                _ => StatusCode::BAD_GATEWAY,
            };
            return crate::link::local_api::err(code, e);
        }
    };
    ws.on_upgrade(move |socket| async move {
        let mut io = idn_link::transport::axum_bytes(socket);
        let r = stream::splice(&mut st, &mut io).await;
        ended(&service, r);
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forwards_and_services_listen_and_go_to_loopback_only() {
        for ok in ["127.0.0.1:29280", "[::1]:80", "localhost:8080", "127.0.0.2:1"] {
            assert!(loopback_addr(ok).is_ok(), "{ok}");
        }
        for bad in ["0.0.0.0:29280", "192.168.1.5:80", "[::]:80", "example.com:80", "127.0.0.1:0", "x"] {
            assert!(loopback_addr(bad).is_err(), "{bad}");
        }
        let (f, w) = forwards_from(&[
            ForwardConfig { listen: "127.0.0.1:29280".into(), service: "app.api".into() },
            ForwardConfig { listen: "0.0.0.0:29281".into(), service: "app.api".into() },
            ForwardConfig { listen: "127.0.0.1:29282".into(), service: "Bad Name".into() },
            ForwardConfig { listen: "127.0.0.1:29280".into(), service: "app.events".into() },
        ]);
        assert_eq!(f, vec![("127.0.0.1:29280".parse().unwrap(), "app.api".to_owned())]);
        assert_eq!(w.len(), 3, "{w:?}");
        let (s, w) = services_from(&[
            ServiceConfig { name: "remote.preview".into(), target: "127.0.0.1:9000".into() },
            ServiceConfig { name: "remote.lan".into(), target: "10.0.0.5:9000".into() },
            ServiceConfig { name: "idn.own".into(), target: "127.0.0.1:9001".into() },
        ]);
        assert_eq!(s.len(), 1);
        assert_eq!(s["remote.preview"], "127.0.0.1:9000".parse::<SocketAddr>().unwrap());
        assert_eq!(w.len(), 2, "{w:?}");
    }

    #[test]
    fn the_node_toml_tables_are_read() {
        let s: idn_link::config::Settings = toml::from_str(
            r#"
            [streams]
            max = 8
            idle_s = 600

            [[service]]
            name = "remote.preview"
            target = "127.0.0.1:29300"

            [[forward]]
            listen = "127.0.0.1:29280"
            service = "app.api"
            "#,
        )
        .unwrap();
        let st = s.streams.unwrap();
        assert_eq!((st.max, st.idle_s), (Some(8), Some(600)));
        assert_eq!(s.service[0].name, "remote.preview");
        assert_eq!(s.forward[0].service, "app.api");
    }
}
