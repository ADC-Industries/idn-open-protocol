//! The IDN Node: one service per machine that holds its site identity
//! (spec/extensions/idn-node.md). Programs connect to it, get their encryption settings
//! from it and send and receive media themselves, as without it; the Node signs their TLS
//! handshakes so the machine's keys never leave it.
//!
//! ```no_run
//! use idn_open_protocol::api::{Output, OutputConfig, Publisher, PublisherConfig};
//! use idn_open_protocol::node::Node;
//!
//! # fn main() -> std::io::Result<()> {
//! // Without a Node (not installed, IDN_NODE=off), configure encryption yourself instead.
//! let node = Node::connect("My presentation app")?;
//! let p = Publisher::new(PublisherConfig {
//!     secure: Some(node.secure_config()),
//!     link: Some(node.link_config()),
//!     ..Default::default()
//! })?;
//! let out = Output::new(&p, OutputConfig::new("Program"))?;
//! # Ok(())
//! # }
//! ```

use crate::link::{Identity, KeyMemory, LinkConfig};
use crate::secure::{SecureConfig, StickyStore};
use crate::trust::Enrollment;
use crate::trust::pki::{KeyFile, RemoteSigner};
use crate::trust::proto::{b64, unb64};
use crate::xml::Element;
pub use idn_common::code::Code;
use idn_common::sync::LockOk as _;
use std::collections::{BTreeMap, HashMap};
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

pub mod clock;
pub mod command;
pub mod folders;
pub mod meters;
pub mod rate;
pub mod report;
pub mod routing;
pub mod sites;
pub mod status;
pub mod sync_groups;
pub mod video;

/// The IPC major version this library speaks (§N.4.1).
pub const MAJOR: u32 = 1;

/// The largest IPC message (§N.4.1).
pub const MAX_MESSAGE: usize = 1 << 20;

/// How long a request waits for its reply.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a handshake's signature may take. Shorter than other requests: rustls signs
/// inside the QUIC endpoint's driver, so while it waits, every connection of that
/// endpoint (all of a sender's receivers) waits too.
const SIGN_TIMEOUT: Duration = Duration::from_secs(2);

/// How often a program tries to reach a Node that went away (§N.5).
const RECONNECT: Duration = Duration::from_secs(2);

/// The service's endpoint (§N.2).
pub fn system_endpoint() -> String {
    if cfg!(windows) {
        r"\\.\pipe\idn-node".to_owned()
    } else if cfg!(target_os = "macos") {
        "/var/run/idn-node/node.sock".to_owned()
    } else {
        "/run/idn-node/node.sock".to_owned()
    }
}

/// The user-mode endpoint (`idn-node run --user`, §N.2), if it can be named.
pub fn user_endpoint() -> Option<String> {
    if cfg!(windows) {
        let user = std::env::var("USERNAME").ok().filter(|u| !u.is_empty())?;
        Some(format!(r"\\.\pipe\idn-node-{user}"))
    } else {
        let dir = idn_common::paths::runtime_dir()?;
        Some(dir.join("idn-node.sock").to_string_lossy().into_owned())
    }
}

/// Where programs look for the Node, in order: `IDN_NODE` (a path or pipe name), else the
/// service's endpoint, else the user-mode one (§N.2). Empty when `IDN_NODE` says off
/// (`off`, `0`, `false`, `no`: `switches::says_off`).
pub fn endpoints() -> Vec<String> {
    match crate::switches::value("IDN_NODE") {
        Some(v) if crate::switches::says_off(&v) => Vec::new(),
        Some(v) if !v.trim().is_empty() => vec![v.trim().to_owned()],
        _ => std::iter::once(system_endpoint())
            .chain(user_endpoint())
            .collect(),
    }
}

/// Whether `data` is a TLS 1.3 `CertificateVerify` input (RFC 8446 §4.4.3): 64 spaces,
/// a context string, a zero byte and a SHA-256 or SHA-384 transcript hash. The Node signs
/// nothing else (§N.4.4).
pub fn is_certificate_verify_input(data: &[u8]) -> bool {
    const CONTEXTS: [&[u8]; 2] = [
        b"TLS 1.3, server CertificateVerify",
        b"TLS 1.3, client CertificateVerify",
    ];
    if data.len() < 64 || data[..64].iter().any(|&b| b != 0x20) {
        return false;
    }
    let rest = &data[64..];
    CONTEXTS.iter().any(|c| {
        rest.len() > c.len()
            && &rest[..c.len()] == *c
            && rest[c.len()] == 0
            && matches!(rest.len() - c.len() - 1, 32 | 48)
    })
}

/// Framing (§N.4.1), shared with the Node itself.
#[doc(hidden)]
pub mod wire {
    use super::MAX_MESSAGE;
    use crate::xml::Element;
    use std::io;
    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

    /// The next message, or `None` at a clean end of stream.
    pub async fn read<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<Option<Element>> {
        let mut len = [0u8; 4];
        match r.read_exact(&mut len).await {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(e),
        }
        let n = u32::from_le_bytes(len) as usize;
        if n == 0 || n > MAX_MESSAGE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("IDN Node message of {n} bytes"),
            ));
        }
        let b = idn_common::body::read_async(r, n).await?;
        let s = String::from_utf8(b).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "IDN Node message not UTF-8")
        })?;
        crate::xml::parse(&s)
            .map(Some)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "IDN Node message not XML"))
    }

    /// Writes one message.
    pub async fn write<W: AsyncWrite + Unpin>(w: &mut W, e: &Element) -> io::Result<()> {
        write_str(w, &e.to_xml()).await
    }

    /// Writes one message already serialised.
    pub async fn write_str<W: AsyncWrite + Unpin>(w: &mut W, s: &str) -> io::Result<()> {
        if s.len() > MAX_MESSAGE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "message too large",
            ));
        }
        let mut b = Vec::with_capacity(4 + s.len());
        b.extend_from_slice(&(s.len() as u32).to_le_bytes());
        b.extend_from_slice(s.as_bytes());
        w.write_all(&b).await?;
        w.flush().await
    }
}

/// Writes a connection's outgoing messages until there are no more to come. One over
/// [`MAX_MESSAGE`] can't go: left out and said (by its element only), the connection going
/// on. (It ended the connection, and a registration that large, sent again on each new
/// one, ended them all.)
async fn write_messages<W: tokio::io::AsyncWrite + Unpin>(
    w: &mut W,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<String>,
) -> io::Result<()> {
    while let Some(m) = rx.recv().await {
        if m.len() > MAX_MESSAGE {
            let what = m
                .trim_start_matches('<')
                .split([' ', '/', '>'])
                .next()
                .unwrap_or("");
            crate::log::log(&format!(
                "IDN Node: a message ({what}) of {} bytes, over 1 MiB, not sent",
                m.len()
            ));
            continue;
        }
        wire::write_str(w, &m).await?;
    }
    Ok(())
}

/// One reply, awaited by a request.
#[derive(Default)]
struct Slot {
    value: Mutex<Option<io::Result<Element>>>,
    cv: Condvar,
}

/// The connection to the Node: requests from any thread, replies matched by id, events to
/// the enrollment's thread, and reconnection in the background (§N.5).
#[doc(hidden)]
pub struct Conn {
    endpoint: String,
    app: String,
    /// The current connection's outgoing messages, while connected.
    tx: Mutex<Option<tokio::sync::mpsc::UnboundedSender<String>>>,
    pending: Mutex<HashMap<u64, Arc<Slot>>>,
    next: AtomicU64,
    /// Events (messages without a known id) and `node_connected` / `node_lost` markers.
    events: Mutex<Option<mpsc::Sender<Element>>>,
    stop: AtomicBool,
    /// A session is up (since its welcome, until it is lost).
    up: AtomicBool,
    /// The Node's `node_welcome` on the current connection.
    welcome: Mutex<Option<Element>>,
    /// This program's registrations by handle, sent again after a reconnect (the Node may
    /// have restarted).
    regs: Mutex<BTreeMap<String, Element>>,
    next_handle: AtomicU64,
    /// Who hears each routable receiver's `routes` (idn-routing.md §A.3), by its name.
    route_watch: Mutex<HashMap<String, RouteWatcher>>,
}

type RouteWatcher = Box<dyn Fn(&Element) + Send>;

/// The Node answered a request with an error (`<error code text kind?/>`, §N.4.1): what an
/// `io::Error` from [`Node::request`] carries then, found with [`Refused::of`]. A request
/// that got no answer (a time-out, a lost connection) carries none.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Refused {
    /// The Node's code. One this library doesn't know (a newer Node's), or none, reads as
    /// [`Code::Internal`]: go by the text then.
    pub code: Code,
    /// Why, for a person.
    pub text: String,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "IDN Node: {} ({})", self.text, self.code)
    }
}

impl std::error::Error for Refused {}

impl Refused {
    /// The Node's refusal in `e`; `None` for any other error.
    pub fn of(e: &io::Error) -> Option<&Refused> {
        e.get_ref()?.downcast_ref()
    }

    /// The Node's error answer `m` as an error of the kind the call gives without a Node
    /// (its `kind`, else by its `code`).
    pub(crate) fn error(m: &Element) -> io::Error {
        use io::ErrorKind as K;
        let code = m
            .attr("code")
            .and_then(|c| c.parse().ok())
            .unwrap_or(Code::Internal);
        let kind = match m.attr("kind") {
            Some("PermissionDenied") => K::PermissionDenied,
            Some("AlreadyExists") => K::AlreadyExists,
            Some("NotFound") => K::NotFound,
            Some("NotConnected") => K::NotConnected,
            Some("TimedOut") => K::TimedOut,
            Some("InvalidInput") => K::InvalidInput,
            Some("Unsupported") => K::Unsupported,
            Some(_) => K::Other,
            None => code.kind(),
        };
        io::Error::new(
            kind,
            Refused {
                code,
                text: m.attr("text").unwrap_or("error").to_owned(),
            },
        )
    }
}

impl std::fmt::Debug for Conn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "node::Conn({})", self.endpoint)
    }
}

impl Conn {
    /// Connects (failing at once if the first attempt fails) and keeps the connection up.
    fn start(endpoint: &str, app: &str) -> io::Result<(Arc<Conn>, mpsc::Receiver<Element>)> {
        let (etx, erx) = mpsc::channel();
        let c = Arc::new(Conn {
            endpoint: endpoint.to_owned(),
            app: app.to_owned(),
            tx: Mutex::new(None),
            pending: Mutex::new(HashMap::new()),
            next: AtomicU64::new(1),
            events: Mutex::new(Some(etx)),
            stop: AtomicBool::new(false),
            up: AtomicBool::new(false),
            welcome: Mutex::new(None),
            regs: Mutex::new(BTreeMap::new()),
            next_handle: AtomicU64::new(1),
            route_watch: Mutex::new(HashMap::new()),
        });
        let (first_tx, first_rx) = mpsc::channel::<io::Result<()>>();
        let weak = Arc::downgrade(&c);
        std::thread::Builder::new()
            .name("idn-node-client".into())
            .spawn(move || {
                let rt = match idn_common::runtime::Builder::current_thread().build() {
                    Ok(rt) => rt,
                    Err(e) => {
                        let _ = first_tx.send(Err(e));
                        return;
                    }
                };
                let mut first = Some(first_tx);
                loop {
                    // The session holds the connection weakly: when the program drops
                    // its last handle, the connection ends (and the Node forgets it).
                    if weak
                        .upgrade()
                        .is_none_or(|c| c.stop.load(Ordering::Relaxed))
                    {
                        return;
                    }
                    let r = rt.block_on(Conn::session(weak.clone(), &mut first));
                    let Some(c) = weak.upgrade() else { return };
                    if let Some(f) = first.take() {
                        let _ = f.send(r.map(|_| ()));
                        if !c.connected_once() {
                            return;
                        }
                    }
                    c.lost();
                    drop(c);
                    let end = Instant::now() + RECONNECT;
                    while Instant::now() < end {
                        std::thread::sleep(Duration::from_millis(100));
                        if weak
                            .upgrade()
                            .is_none_or(|c| c.stop.load(Ordering::Relaxed))
                        {
                            return;
                        }
                    }
                }
            })?;
        first_rx
            .recv()
            .map_err(|_| io::Error::other("IDN Node client thread ended"))??;
        Ok((c, erx))
    }

    fn connected_once(&self) -> bool {
        self.welcome.lock_ok().is_some()
    }

    /// One connection: hello, welcome, then messages both ways until it ends.
    async fn session(
        weak: std::sync::Weak<Self>,
        first: &mut Option<mpsc::Sender<io::Result<()>>>,
    ) -> io::Result<()> {
        let gone = || io::Error::other("IDN Node connection dropped");
        let me = weak.upgrade().ok_or_else(gone)?;
        let (mut rd, mut wr, mut rx) = me.start_session(first).await?;
        drop(me);
        let writer = write_messages(&mut wr, &mut rx);
        let reader = async {
            loop {
                let Some(m) = wire::read(&mut rd).await? else {
                    return Ok::<_, io::Error>(());
                };
                let Some(me) = weak.upgrade() else {
                    return Ok(());
                };
                me.dispatch(m);
                if me.stop.load(Ordering::Relaxed) {
                    return Ok(());
                }
            }
        };
        let r = tokio::select! {
            r = writer => r,
            r = reader => r,
        };
        if let Some(me) = weak.upgrade() {
            *me.tx.lock_ok() = None;
        }
        r
    }

    /// Hello and welcome; the registrations again; the outgoing queue in place.
    #[allow(clippy::type_complexity)]
    async fn start_session(
        &self,
        first: &mut Option<mpsc::Sender<io::Result<()>>>,
    ) -> io::Result<(
        tokio::io::ReadHalf<Stream>,
        tokio::io::WriteHalf<Stream>,
        tokio::sync::mpsc::UnboundedReceiver<String>,
    )> {
        let stream = open(&self.endpoint).await?;
        let (mut rd, mut wr) = tokio::io::split(stream);
        let hello = Element::new("node_hello")
            .with_attr("v", &MAJOR.to_string())
            .with_attr("app", &self.app)
            .with_attr("pid", &std::process::id().to_string());
        wire::write(&mut wr, &hello).await?;
        let w = tokio::time::timeout(Duration::from_secs(5), wire::read(&mut rd))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "IDN Node did not answer"))??
            .ok_or_else(|| io::Error::other("IDN Node closed the connection"))?;
        match w.name.as_str() {
            "node_welcome" => {}
            "node_refused" => {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    format!(
                        "IDN Node refused: {}",
                        w.attr("reason").unwrap_or("no reason given")
                    ),
                ));
            }
            other => return Err(io::Error::other(format!("IDN Node sent {other}"))),
        }
        *self.welcome.lock_ok() = Some(w);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        // Registrations again: the Node knows none of them on a new connection.
        for e in self.regs.lock_ok().values() {
            let id = self.next.fetch_add(1, Ordering::Relaxed);
            let _ = tx.send(e.clone().with_attr("id", &id.to_string()).to_xml());
        }
        *self.tx.lock_ok() = Some(tx);
        self.up.store(true, Ordering::Relaxed);
        if let Some(f) = first.take() {
            let _ = f.send(Ok(()));
        } else {
            self.event(Element::new("node_connected"));
        }
        Ok((rd, wr, rx))
    }

    /// A reply to the request with its id, else an event.
    fn dispatch(&self, m: Element) {
        let id = m.attr("id").and_then(|i| i.parse::<u64>().ok());
        if let Some(slot) = id.and_then(|i| self.pending.lock_ok().remove(&i)) {
            let v = if m.name == "error" {
                Err(Refused::error(&m))
            } else {
                Ok(m)
            };
            *slot.value.lock_ok() = Some(v);
            slot.cv.notify_all();
        } else if id.is_none() || matches!(m.name.as_str(), "idn_directory_result" | "sync_floors")
        {
            // (The directory is asked for without waiting, `Enrollment::watch_directory`:
            // its answer carries the request's id and is the event. Dropped, a program
            // knew only the machines that changed after it started. The sync groups' floors
            // likewise: answer and pushed changes are then heard in the order sent.)
            // A matrix watches this machine's levels (meters.rs).
            if m.name == "meters" {
                meters::wanted_for(m.attr("secs").and_then(|s| s.parse().ok()).unwrap_or(5));
                return;
            }
            if m.name == "routes" {
                let w = self.route_watch.lock_ok();
                if let Some(f) = m.attr("receiver").and_then(|r| w.get(r)) {
                    f(&m);
                }
                return;
            }
            self.event(m);
        }
    }

    /// Calls `f` with every `routes` message for receiver `name`.
    /// Watches `name`'s routes; false if something here watches that name already (a
    /// second registration under it would be refused, and its clean-up took the live one's
    /// watch away).
    fn watch_routes(&self, name: &str, f: impl Fn(&Element) + Send + 'static) -> bool {
        let mut w = self.route_watch.lock_ok();
        if w.contains_key(name) {
            return false;
        }
        w.insert(name.to_owned(), Box::new(f));
        true
    }

    fn unwatch_routes(&self, name: &str) {
        self.route_watch.lock_ok().remove(name);
    }

    fn event(&self, m: Element) {
        if let Some(tx) = self.events.lock_ok().as_ref() {
            let _ = tx.send(m);
        }
    }

    fn is_up(&self) -> bool {
        self.up.load(Ordering::Relaxed)
    }

    /// The connection ended: every waiting request fails, and the enrollment hears of it.
    fn lost(&self) {
        // Up until now (a session had started): a failed reconnect isn't another loss
        // (an event and a log line every 2 s while the Node was down).
        *self.tx.lock_ok() = None;
        let was_up = self.up.swap(false, Ordering::Relaxed);
        // Taken out first, `pending` let go before any slot is locked: a request timing out
        // holds its slot and then locks `pending` (a deadlock otherwise).
        let waiting: Vec<_> = self.pending.lock_ok().drain().collect();
        for (_, slot) in waiting {
            *slot.value.lock_ok() = Some(Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "IDN Node connection lost",
            )));
            slot.cv.notify_all();
        }
        if was_up {
            self.event(Element::new("node_lost"));
        }
    }

    /// Sends `e` with a fresh id and waits for its reply; the Node's error answer is an
    /// `Err` carrying [`Refused`]. One over [`MAX_MESSAGE`] is `InvalidInput`, at once.
    pub fn request(&self, e: Element, timeout: Duration) -> io::Result<Element> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let msg = e.with_attr("id", &id.to_string()).to_xml();
        if msg.len() > MAX_MESSAGE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "a request to the IDN Node of {} bytes, over 1 MiB",
                    msg.len()
                ),
            ));
        }
        let slot = Arc::new(Slot::default());
        self.pending.lock_ok().insert(id, slot.clone());
        let sent = self
            .tx
            .lock_ok()
            .as_ref()
            .is_some_and(|tx| tx.send(msg).is_ok());
        if !sent {
            self.pending.lock_ok().remove(&id);
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "not connected to the IDN Node",
            ));
        }
        let end = Instant::now() + timeout;
        let mut v = slot.value.lock_ok();
        loop {
            if let Some(r) = v.take() {
                return r;
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                self.pending.lock_ok().remove(&id);
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the IDN Node did not answer in time",
                ));
            }
            v = slot
                .cv
                .wait_timeout(v, left)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
    }

    /// Sends `e` with a fresh id, not waiting for the reply.
    pub fn send(&self, e: Element) {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        if let Some(tx) = self.tx.lock_ok().as_ref() {
            let _ = tx.send(e.with_attr("id", &id.to_string()).to_xml());
        }
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        *self.tx.lock_ok() = None;
    }
}

impl RemoteSigner for Conn {
    fn sign(&self, key: &str, message: &[u8]) -> io::Result<Vec<u8>> {
        let r = self.request(
            Element::new("sign")
                .with_attr("key", key)
                .with_attr("data", &b64(message)),
            SIGN_TIMEOUT,
        )?;
        r.attr("sig")
            .and_then(unb64)
            .filter(|s| s.len() == 64)
            .ok_or_else(|| io::Error::other("IDN Node: bad signature"))
    }
}

#[cfg(unix)]
type Stream = tokio::net::UnixStream;
#[cfg(windows)]
type Stream = tokio::net::windows::named_pipe::NamedPipeClient;

#[cfg(unix)]
async fn open(endpoint: &str) -> io::Result<tokio::net::UnixStream> {
    tokio::net::UnixStream::connect(endpoint).await
}

#[cfg(windows)]
async fn open(endpoint: &str) -> io::Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    const ERROR_PIPE_BUSY: i32 = 231;
    let end = Instant::now() + Duration::from_secs(2);
    loop {
        match tokio::net::windows::named_pipe::ClientOptions::new().open(endpoint) {
            Ok(c) => {
                // Served by the Node (SYSTEM, or this user's own): another user's program
                // could take the name while the Node restarts.
                use std::os::windows::io::AsRawHandle;
                if !pipe_check::trusted(c.as_raw_handle()) {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "the IDN Node's pipe is served by another account's program",
                    ));
                }
                return Ok(c);
            }
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) && Instant::now() < end => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(e) => return Err(e),
        }
    }
}

/// Who serves a named pipe (Windows): its process's account.
#[cfg(windows)]
mod pipe_check {
    use std::ffi::c_void;
    type Handle = *mut c_void;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetNamedPipeServerProcessId(pipe: Handle, pid: *mut u32) -> i32;
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
        fn GetCurrentProcess() -> Handle;
        fn CloseHandle(h: Handle) -> i32;
    }
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn OpenProcessToken(process: Handle, access: u32, token: *mut Handle) -> i32;
        fn GetTokenInformation(
            token: Handle,
            class: u32,
            info: *mut c_void,
            len: u32,
            got: *mut u32,
        ) -> i32;
        fn IsWellKnownSid(sid: *mut c_void, kind: u32) -> i32;
        fn EqualSid(a: *mut c_void, b: *mut c_void) -> i32;
        fn GetSecurityInfo(
            handle: Handle,
            object_type: u32,
            info: u32,
            owner: *mut *mut c_void,
            group: *mut *mut c_void,
            dacl: *mut *mut c_void,
            sacl: *mut *mut c_void,
            sd: *mut *mut c_void,
        ) -> u32;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LocalFree(mem: *mut c_void) -> *mut c_void;
    }
    const SE_KERNEL_OBJECT: u32 = 6;
    const OWNER_SECURITY_INFORMATION: u32 = 1;

    /// Whether the pipe itself is SYSTEM's: the Node's service makes it so (`O:SY`), which
    /// only SYSTEM (or an administrator) can. Read from the pipe, which every client may:
    /// a standard user can't read the service's process token (lab: the tray couldn't
    /// see the service, 2026-11-04).
    fn owned_by_system(pipe: Handle) -> bool {
        // SAFETY: GetSecurityInfo fills `owner` (inside `sd`), freed with LocalFree.
        unsafe {
            let mut owner: *mut c_void = std::ptr::null_mut();
            let mut sd: *mut c_void = std::ptr::null_mut();
            let r = GetSecurityInfo(
                pipe,
                SE_KERNEL_OBJECT,
                OWNER_SECURITY_INFORMATION,
                &mut owner,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut sd,
            );
            let yes =
                r == 0 && !owner.is_null() && IsWellKnownSid(owner, WIN_LOCAL_SYSTEM_SID) != 0;
            if !sd.is_null() {
                LocalFree(sd);
            }
            yes
        }
    }
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const TOKEN_QUERY: u32 = 0x0008;
    const TOKEN_USER: u32 = 1;
    const WIN_LOCAL_SYSTEM_SID: u32 = 22;

    /// A process's TOKEN_USER (its first field points at the account's SID), 8-aligned.
    fn user_of(process: Handle) -> Option<Vec<u64>> {
        // SAFETY: Win32 calls with buffers of the sizes they report; handles closed.
        unsafe {
            let mut token: Handle = std::ptr::null_mut();
            if OpenProcessToken(process, TOKEN_QUERY, &mut token) == 0 {
                return None;
            }
            let mut need = 0u32;
            GetTokenInformation(token, TOKEN_USER, std::ptr::null_mut(), 0, &mut need);
            let mut buf = vec![0u64; (need as usize).div_ceil(8).max(1)];
            let ok = GetTokenInformation(
                token,
                TOKEN_USER,
                buf.as_mut_ptr() as *mut c_void,
                (buf.len() * 8) as u32,
                &mut need,
            ) != 0;
            CloseHandle(token);
            ok.then_some(buf)
        }
    }

    /// The pipe is SYSTEM's (the Node's service), or its server runs as this process's
    /// user (a Node at log-on, or one a test started: its own token, which it may read).
    pub fn trusted(pipe: std::os::windows::io::RawHandle) -> bool {
        if owned_by_system(pipe as Handle) {
            return true;
        }
        // SAFETY: as above; the SID pointers point into the buffers, alive meanwhile.
        unsafe {
            let mut pid = 0u32;
            if GetNamedPipeServerProcessId(pipe as Handle, &mut pid) == 0 {
                return false;
            }
            let p = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if p.is_null() {
                return false;
            }
            let theirs = user_of(p);
            CloseHandle(p);
            let (Some(theirs), Some(mine)) = (theirs, user_of(GetCurrentProcess())) else {
                return false;
            };
            let (t, m) = (
                *(theirs.as_ptr() as *const *mut c_void),
                *(mine.as_ptr() as *const *mut c_void),
            );
            IsWellKnownSid(t, WIN_LOCAL_SYSTEM_SID) != 0 || EqualSid(t, m) != 0
        }
    }
}

/// The 32-byte public key in a base64 attribute.
pub(crate) fn public_attr(e: &Element, name: &str) -> Option<[u8; 32]> {
    e.attr(name)
        .and_then(unb64)
        .and_then(|k| k.as_slice().try_into().ok())
}

/// This program's connection to the IDN Node (§N.5).
pub struct Node {
    conn: Arc<Conn>,
    enrollment: Arc<Enrollment>,
    link: LinkConfig,
    name: String,
}

impl std::fmt::Debug for Node {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Node({}, {})", self.name, self.conn.endpoint)
    }
}

/// The Node's refusal as a person reads it: "wrong PIN", not "IDN Node: wrong PIN
/// (code_wrong)", with its code still in it ([`idn_common::code::code_of`]). Any other
/// error as it is.
fn plain(e: io::Error) -> io::Error {
    match Refused::of(&e) {
        Some(r) => io::Error::new(e.kind(), r.code.why(r.text.clone())),
        None => e,
    }
}

/// Tells the Node where this program's log is and hands it the crash reports not yet
/// handed on ([`crate::diag`]).
fn report_diag(conn: &Conn) {
    let Some((app, log)) = crate::diag::current() else {
        return;
    };
    let _ = conn.request(
        Element::new("log_file")
            .with_attr("app", &app)
            .with_attr("path", &log.display().to_string()),
        REQUEST_TIMEOUT,
    );
    for p in crate::diag::crash_reports() {
        let name = p
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_owned();
        let text = crate::diag::tail(&p, 256 << 10)
            .map(|t| t.0)
            .unwrap_or_default();
        let e = Element::new("crash")
            .with_attr("app", &app)
            .with_attr("name", &name)
            .with_text(&text);
        match conn.request(e, REQUEST_TIMEOUT) {
            Ok(r) if r.name == "ok" => crate::diag::mark_reported(&p),
            _ => break,
        }
    }
}

impl Node {
    /// Connects to the machine's Node (§N.2: `IDN_NODE`, else the service, else user mode)
    /// as `app`, the name the Node's panel shows. Fails if none is running, it refuses this
    /// version, or `IDN_NODE=off`.
    pub fn connect(app: &str) -> io::Result<Node> {
        Node::connect_with(app, false)
    }

    /// As [`connect`](Node::connect), leaving this program's own state alone: the
    /// connection doesn't become the membership its network ports present the site's
    /// certificate from ([`crate::access::process_membership`]), and its log and crash
    /// reports aren't handed to the Node. For checks run inside another program
    /// ([`crate::doctor`]): dropping the connection takes nothing from that program.
    pub fn probe(app: &str) -> io::Result<Node> {
        Node::connect_with(app, true)
    }

    fn connect_with(app: &str, quiet: bool) -> io::Result<Node> {
        let eps = endpoints();
        if eps.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "IDN Node disabled (IDN_NODE=off)",
            ));
        }
        let mut last = None;
        let mut denied = None;
        for ep in eps {
            match Node::open(&ep, app, quiet) {
                Ok(h) => return Ok(h),
                // A Node there that this account may not use says more than one not there.
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied => denied = Some(e),
                Err(e) => last = Some(e),
            }
        }
        Err(denied
            .or(last)
            .unwrap_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no IDN Node")))
    }

    /// Connects to the Node at `endpoint` (a socket path, or a pipe name on Windows).
    pub fn connect_to(endpoint: &str, app: &str) -> io::Result<Node> {
        Node::open(endpoint, app, false)
    }

    /// `quiet`: as [`probe`](Node::probe).
    fn open(endpoint: &str, app: &str, quiet: bool) -> io::Result<Node> {
        let (conn, events) = Conn::start(endpoint, app)?;
        let id = conn.request(Element::new("identity"), REQUEST_TIMEOUT)?;
        let link_pub = public_attr(&id, "link_key")
            .ok_or_else(|| io::Error::other("IDN Node sent no link key"))?;
        let link_cert = id
            .attr("link_cert")
            .and_then(unb64)
            .ok_or_else(|| io::Error::other("IDN Node sent no link certificate"))?;
        let signer: Arc<dyn RemoteSigner> = conn.clone();
        let link = LinkConfig {
            identity: Identity::remote(KeyFile::remote(link_pub, signer, "link"), link_cert),
            keys: KeyMemory::in_memory(),
        };
        let enrollment = Enrollment::via_node(conn.clone(), &id, events)?;
        if !quiet {
            // This program's network ports present the site's certificate from it
            // (§E.10.11).
            crate::access::use_membership(&enrollment);
            // This program's log and crash reports, for the Site Manager (§N.16).
            report_diag(&conn);
            // The sync groups' floors, and this program's needs (§E.14.4).
            sync_groups::join(&conn);
        }
        // The site clock, when the Node keeps one (any other answer: no clock).
        if let Ok(c) = conn.request(Element::new("clock"), REQUEST_TIMEOUT)
            && c.name == "clock"
        {
            clock::heard(&c);
        }
        Ok(Node {
            name: id.attr("name").unwrap_or("").to_owned(),
            conn,
            enrollment,
            link,
        })
    }

    /// The encryption settings for outputs, inputs and channels: the machine's site
    /// membership and passphrase, signed for by the Node. Use it wherever a
    /// [`SecureConfig`] goes.
    ///
    /// The devices it has encrypted with are remembered across starts, for this program (by
    /// the name it connected with) in this user's state folder: a device of a name once
    /// encrypted is refused in plain text, until it is forgotten
    /// ([`StickyStore::forget_all`], or `idn trusted-devices forget`).
    pub fn secure_config(&self) -> SecureConfig {
        SecureConfig {
            key: None,
            site: Some(self.enrollment.clone()),
            // The Node's setting is read from the membership at each connection, so a
            // change applies to running programs ([`SecureConfig::requires`]).
            require: false,
            sticky: StickyStore::of_program(
                &idn_common::paths::state_dir_or_temp(),
                &self.conn.app,
            ),
            input_scope: None,
        }
    }

    /// The machine's `link/1` identity (§E.11.4).
    pub fn link_config(&self) -> LinkConfig {
        self.link.clone()
    }

    /// The machine's site membership, as the Node reports it.
    pub fn enrollment(&self) -> &Arc<Enrollment> {
        &self.enrollment
    }

    /// The machine's name (default: the host name).
    pub fn device_name(&self) -> &str {
        &self.name
    }

    /// Whether the Node is there: this connection to it is up. While it isn't (the Node
    /// stopped, restarted or updated; the connection is tried again every 2 s) nothing is
    /// signed, so no new encrypted connection can be made; those there are go on.
    pub fn is_up(&self) -> bool {
        self.conn.is_up()
    }

    /// The Node holds this program back until the operator allows it in its panel
    /// (§N.8.1): it signs nothing for it meanwhile.
    pub fn awaiting_approval(&self) -> bool {
        self.conn
            .welcome
            .lock_ok()
            .as_ref()
            .and_then(|w| w.attr("approval"))
            == Some("pending")
    }

    /// The Node's endpoint.
    pub fn endpoint(&self) -> &str {
        &self.conn.endpoint
    }

    /// Sends a request (§N.4.2) and waits for its reply.
    pub fn request(&self, e: Element) -> io::Result<Element> {
        self.conn.request(e, REQUEST_TIMEOUT)
    }

    /// As [`request`](Node::request), waiting up to `timeout` (what takes the Node a
    /// while: linking with another computer, §N.32).
    pub fn request_for(&self, e: Element, timeout: Duration) -> io::Result<Element> {
        self.conn.request(e, timeout)
    }

    /// The Node's status (§N.4.2): settings, enrolment, programs, checks.
    pub fn status(&self) -> io::Result<Element> {
        self.request(Element::new("status"))
    }

    /// This machine's transmitters' levels for a routing matrix's meters
    /// (idn-routing.md §A.15): `<levels><tx name db/>…</levels>`; asking counts as watching
    /// (the programs report while asked, every 2 s at least).
    pub fn levels(&self) -> io::Result<Element> {
        self.request(Element::new("get_levels"))
    }

    /// This machine's media folder (idn-node.md §N.25): where programs keep and play the
    /// site's videos, and where a file name without a folder of its own is looked for.
    pub fn media_dir(&self) -> io::Result<std::path::PathBuf> {
        self.request(Element::new("media"))?
            .attr("dir")
            .filter(|d| !d.is_empty())
            .map(std::path::PathBuf::from)
            .ok_or_else(|| io::Error::other("the IDN Node has no media folder"))
    }

    /// The panels' simple-mode PIN (§N.20): whether there is one, and whether only the Site
    /// Manager may change it. Any other answer than the PIN's state is an error.
    pub fn panel_lock(&self) -> io::Result<(bool, bool)> {
        let r = self.request(Element::new("panel_lock"))?;
        if r.name != "panel" {
            return Err(io::Error::other("this IDN Node keeps no simple-mode PIN"));
        }
        Ok((
            r.attr("pin") == Some("true"),
            r.attr("site_only") == Some("true"),
        ))
    }

    /// Whether `pin` leaves simple mode (any does with no PIN set); `Err` with why not.
    pub fn panel_unlock(&self, pin: &str) -> io::Result<()> {
        self.request(Element::new("panel_unlock").with_attr("pin", pin))
            .map(drop)
            .map_err(plain)
    }

    /// Sets the simple-mode PIN (`None` wipes it); refused while the site holds it.
    pub fn set_panel_pin(&self, pin: Option<&str>) -> io::Result<()> {
        self.request(Element::new("panel_pin").with_attr("pin", pin.unwrap_or("")))
            .map(drop)
            .map_err(plain)
    }

    /// An alert for the site's operators (idn-site-manager.md §SM.7.1): `level` `"error"`, `"warning"` or
    /// `"ok"` (a problem over), `text` what happened. The Node logs it and passes it to the
    /// Site Manager, when it can.
    pub fn alert(&self, level: &str, text: &str) -> io::Result<()> {
        self.request(
            Element::new("alert")
                .with_attr("app", &self.conn.app)
                .with_attr("level", level)
                .with_text(text),
        )
        .map(drop)
    }

    /// A typed failure event for the Site Manager's log (§N.41): an alert (idn-site-manager.md §SM.7.1) that
    /// carries the event's name and fields (`detail`, JSON). The Node puts it on its own
    /// push channel too, and passes it on once a minute at most per event and subject.
    /// Engines send these through `idn_web::problems::LogForward`,
    /// rate-limited already.
    pub fn event(
        &self,
        level: &str,
        event: &str,
        text: &str,
        detail: &serde_json::Value,
    ) -> io::Result<()> {
        let mut d = detail.to_string();
        if d.len() > 2048 {
            d = "{}".into();
        }
        self.request(
            Element::new("alert")
                .with_attr("app", &self.conn.app)
                .with_attr("level", level)
                .with_attr("event", event)
                .with_attr("detail", &d)
                .with_text(text),
        )
        .map(drop)
    }

    /// What is wrong now in `program` (`desk`, `switcher`: a process may run several), its
    /// whole list, each time it changes and now and then besides (§N.41.3): each
    /// `{"problem", "level", "text", "since"}`, `since` in Unix seconds. The Node keeps the
    /// last one while this program is connected, and gives the machine's in one list.
    /// Engines send it through `idn_web::problems::LogForward`.
    pub fn faults(&self, program: &str, faults: &[serde_json::Value]) -> io::Result<()> {
        self.request(
            Element::new("faults")
                .with_attr("program", program)
                .with_text(&serde_json::Value::from(faults).to_string()),
        )
        .map(drop)
    }

    /// Tells the Node this program runs an output or an input named `name` (shown in its
    /// panel). Unregistered when the returned value is dropped or the program ends.
    pub fn register(&self, kind: &str, name: &str, port: Option<u16>) -> io::Result<Registration> {
        register_on(&self.conn, kind, name, port)
    }
}

/// Registers an output or input on `conn` (§N.4.2).
pub(crate) fn register_on(
    conn: &Arc<Conn>,
    kind: &str,
    name: &str,
    port: Option<u16>,
) -> io::Result<Registration> {
    let mut e = Element::new("register")
        .with_attr("kind", kind)
        .with_attr("name", name);
    if let Some(p) = port {
        e = e.with_attr("port", &p.to_string());
    }
    register_element(conn, e).map(|(r, _)| r)
}

/// Sends a `register` request with a handle of this program's choosing, kept so it is
/// sent again after a reconnect; the registration and the Node's reply.
pub(crate) fn register_element(
    conn: &Arc<Conn>,
    e: Element,
) -> io::Result<(Registration, Element)> {
    let handle = format!("c{}", conn.next_handle.fetch_add(1, Ordering::Relaxed));
    let e = e.with_attr("handle", &handle);
    conn.regs.lock_ok().insert(handle.clone(), e.clone());
    match conn.request(e, Duration::from_secs(2)) {
        Ok(reply) => Ok((
            Registration {
                conn: Arc::downgrade(conn),
                handle,
            },
            reply,
        )),
        Err(err) => {
            conn.regs.lock_ok().remove(&handle);
            // No answer in time: a slow Node may still register it, a registration no one
            // holds (its name then refused to a retry). Taken back.
            if err.kind() == io::ErrorKind::TimedOut {
                conn.send(Element::new("unregister").with_attr("handle", &handle));
            }
            Err(err)
        }
    }
}

/// An output or input registered with the Node; unregistered when dropped.
#[derive(Debug)]
pub struct Registration {
    conn: std::sync::Weak<Conn>,
    handle: String,
}

impl Registration {
    /// Changes attributes of the registration (an output's sound, once known): the Node
    /// replaces it, and the new form is what a reconnect sends.
    pub fn update(&self, attrs: &[(&str, &str)]) {
        let Some(c) = self.conn.upgrade() else { return };
        let e = {
            let mut regs = c.regs.lock_ok();
            let Some(e) = regs.get_mut(&self.handle) else {
                return;
            };
            for (k, v) in attrs {
                e.attrs.retain(|(n, _)| n != k);
                e.attrs.push(((*k).to_owned(), (*v).to_owned()));
            }
            e.clone()
        };
        c.send(e);
    }

    /// A meter for this registration's levels (an output's: meters.rs).
    pub(crate) fn meter(&self) -> Arc<meters::Meter> {
        meters::Meter::new(self.conn.clone(), self.handle.clone())
    }

    /// Sends a message about this registration, not waiting for the reply.
    pub(crate) fn send(&self, e: Element) {
        if let Some(c) = self.conn.upgrade() {
            c.send(e);
        }
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        if let Some(c) = self.conn.upgrade() {
            c.regs.lock_ok().remove(&self.handle);
            c.send(Element::new("unregister").with_attr("handle", &self.handle));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_certificate_verify_inputs_are_signed() {
        let mut ok = vec![0x20u8; 64];
        ok.extend_from_slice(b"TLS 1.3, client CertificateVerify\0");
        ok.extend_from_slice(&[7u8; 32]);
        assert!(is_certificate_verify_input(&ok));
        let mut ok48 = vec![0x20u8; 64];
        ok48.extend_from_slice(b"TLS 1.3, server CertificateVerify\0");
        ok48.extend_from_slice(&[7u8; 48]);
        assert!(is_certificate_verify_input(&ok48));
        // Wrong context, wrong padding, wrong hash length, no zero byte, arbitrary data.
        let mut bad = ok.clone();
        bad[70] ^= 1;
        assert!(!is_certificate_verify_input(&bad));
        let mut bad = ok.clone();
        bad[3] = b'x';
        assert!(!is_certificate_verify_input(&bad));
        let mut bad = ok.clone();
        bad.push(1);
        assert!(!is_certificate_verify_input(&bad));
        let mut bad = vec![0x20u8; 64];
        bad.extend_from_slice(b"TLS 1.3, client CertificateVerify");
        bad.extend_from_slice(&[7u8; 33]);
        assert!(!is_certificate_verify_input(&bad));
        assert!(!is_certificate_verify_input(b"<idn_admin op=\"revoke\"/>"));
    }

    #[test]
    fn endpoints_follow_the_environment() {
        // One test, so the variable isn't raced by another.
        // SAFETY: tests in this module don't read IDN_NODE concurrently.
        for off in ["off", "OFF", "0", "false", "no"] {
            unsafe { std::env::set_var("IDN_NODE", off) };
            assert!(endpoints().is_empty(), "{off}");
        }
        unsafe { std::env::set_var("IDN_NODE", "/tmp/x.sock") };
        assert_eq!(endpoints(), vec!["/tmp/x.sock".to_owned()]);
        // SAFETY: as above; and under nextest each test runs in a process of its own, while std's
        // own readers take its environment lock.
        unsafe { std::env::remove_var("IDN_NODE") };
        assert_eq!(endpoints()[0], system_endpoint());
    }

    /// A connection whose messages go to `tx`; the test answers them.
    pub(super) fn test_conn(tx: tokio::sync::mpsc::UnboundedSender<String>) -> Arc<Conn> {
        Arc::new(Conn {
            endpoint: "test".into(),
            app: "test".into(),
            tx: Mutex::new(Some(tx)),
            pending: Mutex::new(HashMap::new()),
            next: AtomicU64::new(1),
            events: Mutex::new(None),
            stop: AtomicBool::new(false),
            up: AtomicBool::new(true),
            welcome: Mutex::new(None),
            regs: Mutex::new(BTreeMap::new()),
            next_handle: AtomicU64::new(1),
            route_watch: Mutex::new(HashMap::new()),
        })
    }

    /// The Node is said to be away from its loss until the next welcome.
    #[test]
    fn a_lost_node_is_away() {
        let (tx, _sent) = tokio::sync::mpsc::unbounded_channel::<String>();
        let conn = test_conn(tx);
        assert!(conn.is_up());
        conn.lost();
        assert!(!conn.is_up());
        // (A try to reach it that failed.)
        conn.lost();
        assert!(!conn.is_up());
    }

    /// A request too large to send is refused at once, and the connection goes on: the next
    /// one is answered.
    #[test]
    fn a_request_over_the_limit_is_refused_at_once() {
        let (tx, mut sent) = tokio::sync::mpsc::unbounded_channel::<String>();
        let conn = test_conn(tx);
        let big = Element::new("library").with_attr("json", &"a".repeat(MAX_MESSAGE));
        let e = conn.request(big, Duration::from_secs(10)).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{e}");
        assert!(conn.pending.lock_ok().is_empty());
        assert!(sent.try_recv().is_err(), "nothing sent");
        let c = conn.clone();
        let node = std::thread::spawn(move || {
            let m = crate::xml::parse(&sent.blocking_recv().expect("a request")).expect("XML");
            c.dispatch(Element::new("ok").with_attr("id", m.attr("id").expect("an id")));
        });
        assert!(
            conn.request(Element::new("status"), Duration::from_secs(10))
                .is_ok()
        );
        node.join().unwrap();
    }

    /// A message too large to send (a registration grown past the limit, sent again on each
    /// new connection) is left out: those around it go, and the connection stays.
    #[test]
    fn a_message_over_the_limit_is_left_out() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let big = Element::new("register").with_attr("sound", &"a".repeat(MAX_MESSAGE));
        for e in [Element::new("one"), big, Element::new("two")] {
            tx.send(e.to_xml()).unwrap();
        }
        drop(tx);
        let rt = idn_common::runtime::Builder::current_thread()
            .build()
            .unwrap();
        rt.block_on(async {
            // (Room for the two small ones: written before they are read.)
            let (mut w, mut r) = tokio::io::duplex(4096);
            write_messages(&mut w, &mut rx).await.expect("it goes on");
            drop(w);
            let mut got = Vec::new();
            while let Some(m) = wire::read(&mut r).await.unwrap() {
                got.push(m.name);
            }
            assert_eq!(got, ["one", "two"]);
        });
    }

    /// The directory a program asked for without waiting reaches it as an event: any other
    /// answer nobody waits for is dropped.
    #[test]
    fn the_directory_asked_for_arrives_as_an_event() {
        let (tx, mut sent) = tokio::sync::mpsc::unbounded_channel::<String>();
        let conn = test_conn(tx);
        let (etx, events) = std::sync::mpsc::channel();
        *conn.events.lock_ok() = Some(etx);
        conn.send(Element::new("directory"));
        let asked = crate::xml::parse(&sent.blocking_recv().expect("the request")).expect("XML");
        let id = asked.attr("id").expect("an id");
        conn.dispatch(Element::new("ok").with_attr("id", id));
        conn.dispatch(
            Element::new("idn_directory_result")
                .with_attr("id", id)
                .with_child(Element::new("device").with_attr("fp", "ab")),
        );
        let got: Vec<Element> = events.try_iter().collect();
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].name, "idn_directory_result");
        assert_eq!(got[0].children.len(), 1);
    }

    /// The sync groups' floors a program asked for without waiting reach it as an event.
    #[test]
    fn the_sync_floors_asked_for_arrive_as_an_event() {
        let (tx, mut sent) = tokio::sync::mpsc::unbounded_channel::<String>();
        let conn = test_conn(tx);
        let (etx, events) = std::sync::mpsc::channel();
        *conn.events.lock_ok() = Some(etx);
        conn.send(Element::new("sync_floors"));
        let asked = crate::xml::parse(&sent.blocking_recv().expect("the request")).expect("XML");
        conn.dispatch(
            Element::new("sync_floors").with_attr("id", asked.attr("id").expect("an id")),
        );
        assert_eq!(events.try_recv().expect("the answer").name, "sync_floors");
    }

    /// A Node that doesn't answer the first question after it came back is asked again: the
    /// program has its state then, not "not running" for good.
    #[test]
    fn a_node_slow_after_its_start_is_asked_again() {
        use crate::trust::TrustState;
        let (tx, mut sent) = tokio::sync::mpsc::unbounded_channel::<String>();
        let conn = test_conn(tx);
        let (etx, events) = std::sync::mpsc::channel();
        *conn.events.lock_ok() = Some(etx);
        let weak = Arc::downgrade(&conn);
        std::thread::spawn(move || {
            let mut asked = 0;
            while let Some(m) = sent.blocking_recv() {
                let m = crate::xml::parse(&m).expect("XML");
                let Some(c) = weak.upgrade() else { return };
                let id = m.attr("id").expect("an id").to_owned();
                if m.name == "identity" {
                    asked += 1;
                    if asked > 1 {
                        c.dispatch(
                            Element::new("identity")
                                .with_attr("id", &id)
                                .with_attr("state", "none"),
                        );
                    }
                } else {
                    c.dispatch(
                        Element::new("error")
                            .with_attr("id", &id)
                            .with_attr("code", "not_found")
                            .with_attr("text", "none here"),
                    );
                }
            }
        });
        let identity = Element::new("identity")
            .with_attr("device_key", &b64(&[7u8; 32]))
            .with_attr("state", "none");
        let e = Enrollment::via_node(conn.clone(), &identity, events).unwrap();
        assert_eq!(e.state(), TrustState::NoAuthority);
        conn.event(Element::new("node_lost"));
        idn_common::testing::wait_for("the loss", Duration::from_secs(10), || {
            matches!(e.state(), TrustState::Error(_))
        });
        conn.event(Element::new("node_connected"));
        idn_common::testing::wait_for("its state again", Duration::from_secs(20), || {
            e.state() == TrustState::NoAuthority
        });
    }

    /// A Node that answers every request with "none here"; what it says by itself is sent
    /// with [`Conn::event`].
    fn node_with_nothing() -> (Arc<Conn>, std::sync::mpsc::Receiver<Element>) {
        let (tx, mut sent) = tokio::sync::mpsc::unbounded_channel::<String>();
        let conn = test_conn(tx);
        let (etx, events) = std::sync::mpsc::channel();
        *conn.events.lock_ok() = Some(etx);
        let weak = Arc::downgrade(&conn);
        std::thread::spawn(move || {
            while let Some(m) = sent.blocking_recv() {
                let m = crate::xml::parse(&m).expect("XML");
                let Some(c) = weak.upgrade() else { return };
                if let Some(id) = m.attr("id") {
                    c.dispatch(
                        Element::new("error")
                            .with_attr("id", id)
                            .with_attr("code", "not_found")
                            .with_attr("text", "none here"),
                    );
                }
            }
        });
        (conn, events)
    }

    /// A machine that joins a site uses its links no more: the Node then says so in the
    /// machine's identity, and a running session with a linked computer ends.
    #[test]
    fn joining_a_site_ends_the_sessions_of_linked_computers() {
        use std::io::Read as _;
        let (conn, events) = node_with_nothing();
        let fp = "ab".repeat(32);
        let identity = |on: &str| {
            let pair = Element::new("pair").with_attr("fp", &fp);
            Element::new("identity")
                .with_attr("device_key", &b64(&[7u8; 32]))
                .with_attr("state", "none")
                .with_child(Element::new("pairs").with_attr("on", on).with_child(pair))
        };
        let e = Enrollment::via_node(conn.clone(), &identity("true"), events).unwrap();
        assert_eq!(e.pairs().len(), 1);
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut peer = std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (session, _) = l.accept().unwrap();
        let lease = e.pair_lease(&fp);
        lease.track(&session);
        peer.set_read_timeout(Some(Duration::from_millis(300)))
            .unwrap();
        assert!(peer.read(&mut [0u8; 1]).is_err(), "open while linked");
        conn.event(identity("false"));
        peer.set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        assert_eq!(peer.read(&mut [0u8; 1]).unwrap(), 0, "ended");
        assert!(e.pairs().is_empty());
    }

    /// A Node that switches to another site: the sessions with the old site's machines end.
    /// No revocation list could end them later: the new site's says nothing of them.
    #[test]
    fn switching_sites_ends_the_old_sites_sessions() {
        use crate::trust::pki::{Ca, KeyFile};
        use std::io::Read as _;
        let (conn, events) = node_with_nothing();
        let dev = KeyFile::generate().unwrap();
        let (a, b) = (
            Ca::from_key(KeyFile::generate().unwrap()).unwrap(),
            Ca::from_key(KeyFile::generate().unwrap()).unwrap(),
        );
        let identity = |ca: &Ca| {
            let (cert, _) = ca.issue(&dev.spki(), "Booth", "app").unwrap();
            Element::new("identity")
                .with_attr("device_key", &b64(&dev.public))
                .with_attr("state", "enrolled")
                .with_attr("cert", &b64(&cert))
                .with_attr("ca", &b64(&ca.cert_der()))
        };
        let e = Enrollment::via_node(conn.clone(), &identity(&a), events).unwrap();
        let peer_key = KeyFile::generate().unwrap();
        let (peer_cert, _) = a.issue(&peer_key.spki(), "Cam", "output").unwrap();
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut peer = std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (session, _) = l.accept().unwrap();
        e.track_session(&peer_cert, &session, false).unwrap();
        peer.set_read_timeout(Some(Duration::from_millis(300)))
            .unwrap();
        assert!(peer.read(&mut [0u8; 1]).is_err(), "open in its site");
        conn.event(identity(&b));
        peer.set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        assert_eq!(peer.read(&mut [0u8; 1]).unwrap(), 0, "ended");
        // (The new site's identity is taken on right after the old sessions end.)
        let until = Instant::now() + Duration::from_secs(5);
        while e.creds().unwrap().anchor.ca_der != b.cert_der() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(e.creds().unwrap().anchor.ca_der, b.cert_der());
    }

    /// Another Discovery Server in the Node's identity: known to the running program at once,
    /// with who waits for it woken. The same one again, or the Node gone for a moment, is no
    /// change.
    #[test]
    fn a_new_discovery_server_reaches_the_running_program() {
        let (conn, events) = node_with_nothing();
        let identity = |server: Option<&str>| {
            let e = Element::new("identity")
                .with_attr("device_key", &b64(&[7u8; 32]))
                .with_attr("state", "none");
            match server {
                Some(s) => e.with_attr("server", s),
                None => e,
            }
        };
        let e = Enrollment::via_node(conn.clone(), &identity(Some("10.0.0.5")), events).unwrap();
        let secure = crate::secure::SecureConfig::with_site(e.clone());
        let follows = crate::discovery::ListServer::of(None, Some(&secure)).unwrap();
        let own = crate::discovery::ListServer::of(Some("127.0.0.1"), Some(&secure)).unwrap();
        assert_eq!(e.list_address(), (Some("10.0.0.5".into()), 0));
        let wait = Duration::from_secs(20);
        conn.event(identity(Some("10.0.0.5")));
        conn.event(identity(Some("10.0.0.9:5960")));
        let now = e.wait_list_address(0, wait);
        assert_eq!(now, (Some("10.0.0.9:5960".into()), 1));
        let machine = e.node_machine().unwrap();
        assert_eq!(machine.discovery_server.as_deref(), Some("10.0.0.9:5960"));
        conn.event(Element::new("node_lost"));
        conn.event(identity(Some("")));
        assert_eq!(e.wait_list_address(1, wait), (None, 2));
        assert!(e.node_machine().unwrap().discovery_server.is_none());
        assert!(follows.is_none());
        assert!(matches!(own, crate::discovery::ListServer::Fixed(_)));
    }

    /// An input that waits for its source looks for it at the list the Node says now, not at
    /// the one there was when it was opened.
    #[test]
    fn a_waiting_input_looks_at_the_new_discovery_server() {
        use crate::discovery::{ds, ds_server, responder::Published};
        let (conn, events) = node_with_nothing();
        let list = || {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = l.local_addr().unwrap();
            std::thread::spawn(move || ds_server::serve(l));
            addr
        };
        let (old, new) = (list(), list());
        let identity = |server: std::net::SocketAddr| {
            Element::new("identity")
                .with_attr("device_key", &b64(&[7u8; 32]))
                .with_attr("state", "none")
                .with_attr("server", &server.to_string())
        };
        let e = Enrollment::via_node(conn.clone(), &identity(old), events).unwrap();
        let source = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        source.set_nonblocking(true).unwrap();
        let _registered = ds::SourceRegistration::start(
            new,
            &Published {
                name: "ELSEWHERE (Cam)".into(),
                port: source.local_addr().unwrap().port(),
                groups: vec!["public".into()],
                routing: false,
                idn_ext: None,
            },
        );
        let _input = crate::input::Input::open(crate::input::InputConfig {
            secure: Some(crate::secure::SecureConfig::with_site(e.clone())),
            transports: Vec::new(),
            ..crate::input::InputConfig::new("ELSEWHERE (Cam)")
        })
        .unwrap();
        std::thread::sleep(Duration::from_millis(500));
        assert!(source.accept().is_err(), "not on the old list");
        conn.event(identity(new));
        idn_common::testing::wait_for("the connection", Duration::from_secs(20), || {
            source.accept().is_ok()
        });
    }

    /// A receiver's routes changed while its registration is being answered: it has the
    /// changed ones, told after those in the answer were read.
    #[test]
    fn routes_changed_during_a_registration_are_kept() {
        let (tx, mut sent) = tokio::sync::mpsc::unbounded_channel::<String>();
        let conn = test_conn(tx);
        let (_events_tx, events) = std::sync::mpsc::channel();
        let identity = Element::new("identity")
            .with_attr("device_key", &b64(&[7u8; 32]))
            .with_attr("state", "none");
        let weak = Arc::downgrade(&conn);
        std::thread::spawn(move || {
            while let Some(m) = sent.blocking_recv() {
                let m = crate::xml::parse(&m).expect("XML");
                let Some(c) = weak.upgrade() else { return };
                let Some(id) = m.attr("id") else { continue };
                if m.name != "register" {
                    let none = Element::new("error").with_attr("code", "not_found");
                    c.dispatch(none.with_attr("id", id));
                    continue;
                }
                let routes = |tx_ch: &str, ms: &str| {
                    Element::new("routes")
                        .with_attr("receiver", "Desk In")
                        .with_attr("latency_ms", ms)
                        .with_child(
                            Element::new("route")
                                .with_attr("ch", "0")
                                .with_attr("tx", "FOH (Desk)")
                                .with_attr("tx_ch", tx_ch),
                        )
                };
                c.dispatch(routes("1", "10"));
                c.dispatch(routes("2", "20"));
                c.dispatch(
                    Element::new("registered")
                        .with_attr("id", id)
                        .with_child(routes("1", "10")),
                );
            }
        });
        let dir = idn_common::testing::TempDir::new("idn-node-register-routes");
        let node = Node {
            enrollment: Enrollment::via_node(conn.clone(), &identity, events).unwrap(),
            conn,
            link: LinkConfig::in_dir(dir.path()).unwrap(),
            name: "PC".into(),
        };
        let rx = routing::AudioReceiver::register(&node, "Desk In", 2, &[]).unwrap();
        assert_eq!(rx.routes()[0].tx_ch, 2);
        assert_eq!(rx.latency_ms(), Some(20));
    }

    /// Outputs that run follow the Node's Discovery Server: announced with mDNS while it has
    /// none, signed up there while it has one. A receiver connected before stays connected.
    #[test]
    fn a_running_output_follows_the_discovery_server() {
        use crate::api::{Output, OutputConfig, Publisher, PublisherConfig};
        use crate::discovery::{BrowseOptions, ds, ds_server, find};
        use crate::input::{ConnectionState, Input, InputConfig, InputEvent};
        if crate::discovery::responder::HostInfo::local(None).is_err() {
            idn_common::testing::skip("network", "no multicast interface here");
            return;
        }
        let (conn, events) = node_with_nothing();
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let server = l.local_addr().unwrap();
        std::thread::spawn(move || ds_server::serve(l));
        let identity = |server: &str| {
            Element::new("identity")
                .with_attr("device_key", &b64(&[7u8; 32]))
                .with_attr("state", "none")
                .with_attr("server", server)
        };
        let e = Enrollment::via_node(conn.clone(), &identity(""), events).unwrap();
        let publisher = Publisher::new(PublisherConfig {
            secure: Some(crate::secure::SecureConfig::with_site(e.clone())),
            link: None,
            listing: false,
            ..Default::default()
        })
        .unwrap();
        let name = format!("Follows {}", std::process::id());
        let out = Output::new(&publisher, OutputConfig::new(&name)).unwrap();
        // One with a Discovery Server of its own stays there, whatever the Node says.
        let own = Publisher::new(PublisherConfig {
            secure: Some(crate::secure::SecureConfig::with_site(e.clone())),
            discovery_server: Some(server.to_string()),
            link: None,
            listing: false,
            ..Default::default()
        })
        .unwrap();
        let stays = Output::new(&own, OutputConfig::new(&format!("Stays {name}"))).unwrap();
        let input = Input::open(InputConfig {
            transports: Vec::new(),
            local: false,
            ..InputConfig::new(&format!("127.0.0.1:{}", out.port()))
        })
        .unwrap();
        idn_common::testing::wait_for("the receiver", Duration::from_secs(20), || {
            out.receivers() == 1
        });
        let heard = || {
            find(
                out.name(),
                Duration::from_secs(1),
                &BrowseOptions::default(),
            )
            .unwrap()
            .is_some()
        };
        let at_server = |name: &str| {
            ds::query_sources(server, Duration::from_secs(2))
                .unwrap_or_default()
                .iter()
                .any(|s| s.name == name)
        };
        let listed = || at_server(out.name());
        let wait = Duration::from_secs(20);
        idn_common::testing::wait_for("mDNS at first", wait, || heard() && !listed());
        idn_common::testing::wait_for("its own list", wait, || at_server(stays.name()));
        conn.event(identity(&server.to_string()));
        idn_common::testing::wait_for("the list alone", wait, || listed() && !heard());
        conn.event(identity(""));
        idn_common::testing::wait_for("mDNS again", wait, || heard() && !listed());
        assert!(at_server(stays.name()), "its own setting is kept");
        assert_eq!(out.receivers(), 1);
        while let Some(ev) = input.recv(Duration::from_millis(10)) {
            assert!(
                !matches!(ev, InputEvent::State(ConnectionState::Lost(_))),
                "{ev:?}"
            );
        }
    }

    /// The Node's error answers keep their kind, code and text; a request without an answer
    /// isn't a refusal.
    #[test]
    fn a_refusal_keeps_its_kind_and_code() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let conn = test_conn(tx);
        let c = conn.clone();
        let node = std::thread::spawn(move || {
            for (code, kind) in [
                ("conflict", Some("AlreadyExists")),
                ("code_wrong", None),
                ("bad_request", None),
                ("from_a_newer_node", None),
            ] {
                let m = crate::xml::parse(&rx.blocking_recv().expect("a request")).expect("XML");
                let mut e = Element::new("error")
                    .with_attr("id", m.attr("id").expect("an id"))
                    .with_attr("code", code)
                    .with_attr("text", "not now (or later)");
                if let Some(k) = kind {
                    e = e.with_attr("kind", k);
                }
                c.dispatch(e);
            }
            rx
        });
        for (kind, code) in [
            (io::ErrorKind::AlreadyExists, Code::Conflict),
            (io::ErrorKind::PermissionDenied, Code::CodeWrong),
            (io::ErrorKind::InvalidInput, Code::BadRequest),
            (io::ErrorKind::Other, Code::Internal),
        ] {
            let e = conn
                .request(Element::new("key_answer"), Duration::from_secs(10))
                .unwrap_err();
            assert_eq!(e.kind(), kind);
            assert_eq!(Refused::of(&e).expect("a refusal").code, code);
            assert_eq!(
                e.to_string(),
                format!("IDN Node: not now (or later) ({code})")
            );
            let p = plain(e);
            assert_eq!(idn_common::code::code_of(&p), code);
            assert_eq!(
                (p.kind(), p.to_string().as_str()),
                (kind, "not now (or later)")
            );
        }
        let _rx = node.join().unwrap();
        let e = conn
            .request(Element::new("key_answer"), Duration::from_millis(10))
            .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
        assert!(Refused::of(&e).is_none());
    }

    /// A register request the Node doesn't answer in time is taken back: an `unregister`
    /// for its handle follows it (a ghost registration blocked the name).
    #[test]
    fn a_register_not_answered_in_time_is_taken_back() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let conn = test_conn(tx);
        // Nothing answers: it times out (2 s).
        let e = register_on(&conn, "audio_rx", "Desk", None).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
        assert!(conn.regs.lock_ok().is_empty());
        let sent: Vec<Element> = std::iter::from_fn(|| rx.try_recv().ok())
            .map(|m| crate::xml::parse(&m).expect("a message"))
            .collect();
        assert_eq!(sent.len(), 2, "{sent:?}");
        assert_eq!(sent[0].name, "register");
        assert_eq!(sent[1].name, "unregister");
        assert_eq!(sent[1].attr("handle"), sent[0].attr("handle"));
    }
}
