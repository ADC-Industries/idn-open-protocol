//! Remote support on the machine (idn-site-manager.md §SM.10, idn-node.md §N.48): screen sessions that stream
//! H.264 up to the Site Manager (which relays it to a browser), input injection, and chat.
//! Roles and notify-or-silent are decided at the Site Manager, which is authenticated; the
//! machine records what it did to the audit (`audit.remote`).
//!
//! Whether a screen session needs the person at the machine (§N.48.3):
//! - the Node's own `[remote] enabled` is the local switch: off refuses every session;
//! - the site's `remote.unattended` (pushed as `remote_unattended`), off by default: each
//!   session is asked for first on the machine's screen (allow or refuse; no answer in
//!   [`ASK_WAIT`] is a refusal): by the desktop worker when one is connected, else by the
//!   Node itself when it runs in the person's own desktop session (a Node a program hosts,
//!   a user's Node: [`Remote::set_interactive`]); nobody to ask is a refusal. An allowed
//!   session always shows its notice. On: sessions start without asking, their notice as
//!   the Site Manager says (on by default, suppressible per connection).
//!
//! The notice ([`crate::link::notice`]) is shown by the desktop worker for the sessions it
//! captures (`start` carries `notify`), and by the Node itself for the sessions it
//! captures while it runs in the person's session; the [`Station`] logs it either way.
//!
//! A refused session is answered to the Site Manager as refused, with the reason, and
//! audited (`audit.remote`, event `refused`).
//!
//! The Site Manager drives it with `remote.*` requests:
//! - `remote.monitors` → `{monitors:[…]}`
//! - `remote.screen.start` `{session, monitor?, fps?, bitrate?, pointer?, notify?, control?, user?}`
//!   → `{width, height}`; the machine opens a screen stream for the session.
//! - `remote.screen.stop` `{session}`
//! - `remote.input` `{session, events:[…]}` → `{clipboard?}` (idn-site-manager.md §SM.10.4)
//! - `remote.chat` `{from, text}` (idn-site-manager.md §SM.10.5)
//!
//! The same requests come over either connection to the Site Manager ([`Uplink`],
//! idn-site-manager.md §SM.10.7): the link (its commands; the screen a link stream,
//! `OP_SCREEN`), or, for a machine that joined on the LAN, the trust connection (`<remote
//! kind="…">` inside `idn_node_set`, [`Remote::serve_trust`]; the screen a dedicated
//! stream, a trust connection of its own opened with `<idn_screen session="…"/>`). The
//! session logic is one; only where the answers, the pictures and the audit go differs.
//! The picture records are the same both ways.

use crate::link::client::{Command, LinkClient};
use crate::link::input::{self, Event, Injector};
use crate::link::screen::{self, ScreenParams};
use crate::refused::{Code, Refusal, link_payload};
use idn_common::sync::LockOk as _;
use idn_link::wire;
use idn_open_protocol::trust::{
    Enrollment, MAX_REMOTE_PAYLOAD, check_remote_text, remote_payload_size,
};
use serde::Deserialize;
use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use tokio::io::AsyncWriteExt;

/// The way the last remote-support request came ([`Remote::chat_reply`] answers that
/// way): the link, or a trust connection held weakly (a membership left or replaced is
/// not kept alive, nor answered on).
#[derive(Clone)]
enum LastWay {
    Link,
    Trust(Weak<Enrollment>),
}

/// The Node's current membership of its site, read when the station's chat reply goes
/// up the trust connection ([`Remote::set_trust_source`]).
pub type TrustSource = Arc<dyn Fn() -> Option<Arc<Enrollment>> + Send + Sync>;

/// Where a remote-support request came from, and where its answer, its screen and the
/// machine's audit records go (idn-site-manager.md §SM.10.7).
#[derive(Clone)]
pub enum Uplink {
    /// The link to the Site Manager (idn-link.md).
    Link(LinkClient),
    /// The site's trust connection, for a machine that joined on the LAN (the Node's
    /// membership, idn-node.md §N.11.2).
    Trust(Arc<idn_open_protocol::trust::Enrollment>),
}

impl Uplink {
    /// The site's `remote.unattended` as it reaches the machine this way: pushed over the
    /// link (`remote_unattended`, held by `remote`), or the site's options on the LAN (the
    /// machine's own option over the site's; off when unset).
    fn unattended(&self, remote: &Remote) -> bool {
        match self {
            Uplink::Link(_) => remote.unattended(),
            Uplink::Trust(e) => e
                .options()
                .for_device(&e.fingerprint())
                .bool(REMOTE_UNATTENDED_OPTION)
                .unwrap_or(false),
        }
    }

    /// Sends the machine's message (`audit.remote`, `audit.chat`) to the Site Manager: in
    /// the link's outbox, or on the trust connection when connected.
    /// One over [`MAX_REMOTE_PAYLOAD`] as it travels isn't sent, either way (a trust
    /// message over its cap closes the connection), and is logged.
    fn send(&self, kind: &'static str, payload: Vec<u8>) {
        let size = remote_payload_size(&String::from_utf8_lossy(&payload));
        if size > MAX_REMOTE_PAYLOAD {
            idn_open_protocol::log::log(&format!(
                "remote: a {kind} message too large to send ({} KiB; at most {} KiB)",
                size.div_ceil(1024),
                MAX_REMOTE_PAYLOAD >> 10
            ));
            return;
        }
        let me = self.clone();
        crate::link::client::runtime().spawn(async move {
            let _ = tokio::task::spawn_blocking(move || match me {
                Uplink::Link(node) => {
                    let _ = node.send(kind, payload);
                }
                Uplink::Trust(e) => e.send_node_message(kind, &String::from_utf8_lossy(&payload)),
            })
            .await;
        });
    }

    /// Opens the session's screen stream: a link stream (`OP_SCREEN`, its first item the
    /// session id), or a dedicated trust stream (its first message `<idn_screen
    /// session="…"/>`).
    async fn open_screen(&self, session: &str) -> io::Result<ScreenWriter> {
        match self {
            Uplink::Link(node) => {
                let (s, r) = node.open_screen(session).await?;
                Ok(ScreenWriter::Link(s, r))
            }
            Uplink::Trust(e) => {
                let (e, first) = (
                    e.clone(),
                    idn_open_protocol::xml::Element::new("idn_screen")
                        .with_attr("session", session),
                );
                let s = tokio::task::spawn_blocking(move || e.open_stream(&first))
                    .await
                    .map_err(io::Error::other)??;
                s.set_nonblocking(true)?;
                Ok(ScreenWriter::Trust(tokio::net::TcpStream::from_std(s)?))
            }
        }
    }
}

/// The site option turning unattended remote support on (idn-site-manager.md §SM.10.2),
/// as machines on the LAN read it from the site's options.
pub const REMOTE_UNATTENDED_OPTION: &str = idn_open_protocol::remote::UNATTENDED_OPTION;

/// A screen session's stream up to the Site Manager, either way ([`Uplink`]): picture
/// records written to it, the same both ways.
enum ScreenWriter {
    /// The stream's sending side, and its receiving side kept open while it is used.
    Link(
        crate::link::transport::Send,
        #[allow(dead_code)] crate::link::transport::Recv,
    ),
    Trust(tokio::net::TcpStream),
}

impl ScreenWriter {
    async fn write(&mut self, buf: &[u8]) -> io::Result<()> {
        match self {
            ScreenWriter::Link(s, _) => {
                s.write_all(buf).await?;
                s.flush().await
            }
            ScreenWriter::Trust(s) => {
                s.write_all(buf).await?;
                s.flush().await
            }
        }
    }

    async fn finish(&mut self) {
        let _ = match self {
            ScreenWriter::Link(s, _) => s.shutdown().await,
            ScreenWriter::Trust(s) => s.shutdown().await,
        };
    }
}

/// One picture record (idn-node.md §N.48.1): a keyframe flag (1 byte), the machine's
/// timestamp (8, LE), the H.264's length (4, LE), the H.264.
pub fn picture_record(keyframe: bool, pts_ms: i64, data: &[u8]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(13 + data.len());
    buf.push(keyframe as u8);
    buf.extend_from_slice(&pts_ms.to_le_bytes());
    buf.extend_from_slice(&(data.len() as u32).to_le_bytes());
    buf.extend_from_slice(data);
    buf
}

/// How long a disconnected desktop worker's sessions wait for the next worker (the
/// service launches it after the old one exits, on a desktop switch) before they end.
pub const WORKER_RETURN_WAIT: Duration = Duration::from_secs(15);

/// How long the person at the machine has to allow a screen session (§N.48.3); no answer
/// in that time refuses it.
pub const ASK_WAIT: Duration = idn_input::ask::ASK_WAIT;

/// Where the Node reports a session's notice and the chat when no desktop worker shows
/// them: [`LogStation`] logs the notice (the notice itself is the worker's, or the
/// Node's own when it runs in the person's session) and keeps chat for the local API to
/// hand to a helper when it starts (so a message waits for a login).
pub trait Station: Send + Sync {
    /// A session started or ended: show or hide the banner ("`<user>` is viewing" or
    /// "controlling"), unless `notify` is false (a silent session shows nothing).
    fn session(&self, session: &str, user: &str, controlling: bool, notify: bool, on: bool);
    /// A chat message to the operator.
    fn chat(&self, from: &str, text: &str);
}

/// The default [`Station`]: logs the banner, queues chat for the local API.
#[derive(Default)]
pub struct LogStation {
    pending: Mutex<Vec<ChatMessage>>,
}

/// A chat message kept for the operator (idn-site-manager.md §SM.10.5).
#[derive(Debug, Clone, serde::Serialize)]
pub struct ChatMessage {
    pub from: String,
    pub text: String,
    pub time_ms: i64,
}

impl LogStation {
    /// The chat messages waiting (and clears them): the helper polls this at login.
    pub fn take_pending(&self) -> Vec<ChatMessage> {
        std::mem::take(&mut self.pending.lock_ok())
    }
}

impl Station for LogStation {
    fn session(&self, _session: &str, user: &str, controlling: bool, notify: bool, on: bool) {
        if notify {
            idn_open_protocol::log::log(&format!(
                "remote: {user} {} {}",
                if controlling {
                    "is controlling"
                } else {
                    "is viewing"
                },
                if on { "(session started)" } else { "ended" }
            ));
        }
    }
    fn chat(&self, from: &str, text: &str) {
        // (Kept for a helper not connected yet: the newest 100, 4000 characters each; it
        // grew with every message, up to 2 MB each.)
        let text: String = text.chars().take(4000).collect();
        idn_open_protocol::log::log(&format!("remote: chat from {from}: {text}"));
        let mut pending = self.pending.lock_ok();
        pending.push(ChatMessage {
            from: from.chars().take(64).collect(),
            text,
            time_ms: wire::now_ms(),
        });
        let extra = pending.len().saturating_sub(100);
        pending.drain(..extra);
    }
}

/// Remote support for one machine.
pub struct Remote {
    node: LinkClient,
    enabled: AtomicBool,
    /// The site's `remote.unattended` (§N.48.3): sessions start without asking.
    unattended: AtomicBool,
    station: Arc<dyn Station>,
    injector: Mutex<Box<dyn Injector>>,
    /// What each session's viewers hold down, let go of when it stops.
    held: Mutex<HashMap<String, input::Held>>,
    sessions: Mutex<HashMap<String, SessionHandle>>,
    /// Sessions between their start's arrival and their entry in `sessions` (a question
    /// on screen, the capture opening): a start sent again meanwhile is refused.
    starting: Mutex<std::collections::HashSet<String>>,
    /// Sessions stopped while still starting: their start ends refused (it went on and
    /// opened the session for a viewer already gone). Taken after
    /// `starting` when both are held.
    cancelled: Mutex<std::collections::HashSet<String>>,
    /// Questions to the person at the machine now open: no viewer's input is taken while
    /// there is one ([`Remote::ask`]).
    asking: AtomicUsize,
    /// The in-session helper, when one is connected (idn-node.md §N.48.2): it does the capture and
    /// input the service (session 0) can't. `None` means the Node does it directly
    /// (Linux, tests, or before the helper connects).
    worker: Mutex<Option<Arc<crate::link::worker::WorkerConn>>>,
    /// How many workers have attached: a disconnected worker's sessions end only if none
    /// attached since ([`Remote::detach_worker`]).
    worker_attaches: AtomicU64,
    /// The desktop worker the service launched last, and its secret (Windows).
    launches: Arc<crate::link::worker::Launches>,
    /// The Node runs in the person's own desktop session (not as the service): with no
    /// worker connected it asks, and shows the notice, itself.
    interactive: AtomicBool,
    /// The notices the Node shows itself, by session.
    banners: Mutex<HashMap<String, crate::link::notice::Banner>>,
    /// The way the last request came (the station's chat replies go back that way).
    last_way: Mutex<Option<LastWay>>,
    /// The Node's current membership ([`Remote::set_trust_source`]).
    trust_source: Mutex<Option<TrustSource>>,
}

struct SessionHandle {
    stop: Arc<AtomicBool>,
    want_key: Arc<AtomicBool>,
    user: String,
    controlling: bool,
    notify: bool,
    /// Begun without asking the person at the machine: the way it came, whose site's
    /// `remote.unattended` allowed it. `None`: they allowed it themselves.
    unasked: Option<Uplink>,
    /// For a worker session: where the helper's pictures go (the pump's end), and the
    /// capture to re-request when a new helper connects. `None` for a local capture.
    frame_tx: Option<tokio::sync::mpsc::Sender<crate::link::worker::ScreenFrame>>,
    params: Option<crate::link::worker::CaptureParams>,
}

impl SessionHandle {
    /// Tells the session to end: its capture stops, and a worker session's picture
    /// channel is let go (the pump waits on it, so this is what ends the pump when no
    /// more pictures come), with nothing left to resume when a helper connects.
    fn end(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.frame_tx = None;
        self.params = None;
    }

    /// Whether it began without asking and the site doesn't allow that any more.
    fn no_longer_allowed(&self, remote: &Remote) -> bool {
        self.unasked.as_ref().is_some_and(|w| !w.unattended(remote))
    }

    /// Its notice, for the worker.
    fn notice(&self) -> crate::link::worker::SessionNotice {
        crate::link::worker::SessionNotice {
            user: self.user.clone(),
            control: self.controlling,
            notify: self.notify,
        }
    }
}

#[derive(Deserialize, Default)]
struct StartBody {
    session: String,
    monitor: Option<u32>,
    fps: Option<u32>,
    bitrate: Option<u64>,
    pointer: Option<bool>,
    #[serde(default)]
    notify: bool,
    #[serde(default)]
    control: bool,
    #[serde(default)]
    user: String,
}

#[derive(Deserialize)]
struct StopBody {
    session: String,
}

#[derive(Deserialize)]
struct InputBody {
    #[serde(default)]
    session: String,
    events: Vec<Event>,
}

#[derive(Deserialize)]
struct ChatBody {
    #[serde(default)]
    from: String,
    text: String,
}

impl Remote {
    pub fn new(node: LinkClient, enabled: bool, station: Arc<dyn Station>) -> Arc<Remote> {
        Arc::new(Remote {
            node,
            enabled: AtomicBool::new(enabled),
            unattended: AtomicBool::new(false),
            station,
            injector: Mutex::new(input::injector()),
            held: Mutex::new(HashMap::new()),
            sessions: Mutex::new(HashMap::new()),
            starting: Mutex::new(std::collections::HashSet::new()),
            cancelled: Mutex::new(std::collections::HashSet::new()),
            asking: AtomicUsize::new(0),
            worker: Mutex::new(None),
            worker_attaches: AtomicU64::new(0),
            launches: Arc::default(),
            interactive: AtomicBool::new(false),
            banners: Mutex::new(HashMap::new()),
            last_way: Mutex::new(None),
            trust_source: Mutex::new(None),
        })
    }

    /// How to read the Node's current membership of its site: the station's chat replies
    /// to a request that came over the trust connection go up the membership current
    /// then (after leaving and joining a site again, the new one), not the one the
    /// request came on.
    pub fn set_trust_source(&self, f: TrustSource) {
        *self.trust_source.lock_ok() = Some(f);
    }

    /// The desktop worker the service launched last (Windows): the service's supervisor
    /// sets it at each launch, the local API checks a worker against it.
    pub fn launches(&self) -> &Arc<crate::link::worker::Launches> {
        &self.launches
    }

    /// The Node runs in the person's own desktop session (a Node a program hosts, a
    /// user's Node), not as the service: with no desktop worker connected it asks the
    /// person and shows the session's notice itself.
    pub fn set_interactive(&self, on: bool) {
        self.interactive.store(on, Ordering::Relaxed);
    }

    fn interactive(&self) -> bool {
        self.interactive.load(Ordering::Relaxed)
    }

    /// A helper connected to be the worker (idn-node.md §N.48.2): taken when no worker is
    /// connected, or when `replace` (the worker the service launched last, after a desktop
    /// switch say); else refused (`false`): one connection can't take over another's
    /// screen, questions and input. Any sessions already running (a desktop switch
    /// relaunched the helper) have their captures re-requested, so the screen keeps
    /// flowing to the same session on the new desktop.
    pub fn attach_worker(&self, conn: Arc<crate::link::worker::WorkerConn>, replace: bool) -> bool {
        {
            let mut w = self.worker.lock_ok();
            if w.is_some() && !replace {
                drop(w);
                idn_open_protocol::log::log(
                    "remote: a second desktop worker refused (one is connected)",
                );
                return false;
            }
            *w = Some(conn.clone());
            self.worker_attaches.fetch_add(1, Ordering::Relaxed);
        }
        for (session, h) in self.sessions.lock_ok().iter() {
            if let Some(p) = h.params {
                conn.resume_capture(session, p, &h.notice());
            }
        }
        idn_open_protocol::log::log("remote: the desktop worker connected");
        true
    }

    /// The worker disconnected (if this is still the current worker: a newer one may have
    /// replaced it): the sessions it was serving wait [`WORKER_RETURN_WAIT`] for the next
    /// one, and end unless one connected by then. On a desktop switch the old helper
    /// exits before the service launches the new one, so ending them at once left the new
    /// helper nothing to resume.
    pub fn detach_worker(self: &Arc<Self>, conn: &Arc<crate::link::worker::WorkerConn>) {
        let mut w = self.worker.lock_ok();
        if w.as_ref().is_some_and(|c| Arc::ptr_eq(c, conn)) {
            *w = None;
            let at = self.worker_attaches.load(Ordering::Relaxed);
            drop(w);
            idn_open_protocol::log::log("remote: the desktop worker disconnected");
            let me = Arc::downgrade(self);
            crate::link::client::runtime().spawn(async move {
                tokio::time::sleep(WORKER_RETURN_WAIT).await;
                let Some(me) = me.upgrade() else {
                    return;
                };
                // Under the worker's lock: a helper attaching meanwhile either came first
                // (and resumed them) or finds them ended.
                let w = me.worker.lock_ok();
                if w.is_none() && me.worker_attaches.load(Ordering::Relaxed) == at {
                    me.end_sessions();
                }
            });
        }
    }

    /// The capture of worker session `session` ended on `conn`'s helper by itself: the
    /// session waits [`WORKER_RETURN_WAIT`] for another helper (a desktop switch ends the
    /// old one's capture before the new one connects), which resumes it, and ends unless
    /// one connected by then.
    pub fn capture_ended(
        self: &Arc<Self>,
        conn: &Arc<crate::link::worker::WorkerConn>,
        session: &str,
    ) {
        if !self.is_worker(conn) {
            return;
        }
        let Some(stop) = self.sessions.lock_ok().get(session).map(|h| h.stop.clone()) else {
            return;
        };
        let at = self.worker_attaches.load(Ordering::Relaxed);
        let (me, session) = (Arc::downgrade(self), session.to_owned());
        crate::link::client::runtime().spawn(async move {
            tokio::time::sleep(WORKER_RETURN_WAIT).await;
            let Some(me) = me.upgrade() else {
                return;
            };
            if me.worker_attaches.load(Ordering::Relaxed) == at
                && let Some(h) = me.sessions.lock_ok().get_mut(&session)
                && Arc::ptr_eq(&h.stop, &stop)
            {
                idn_open_protocol::log::log(&format!(
                    "remote: session {session} ends: its capture on the desktop ended"
                ));
                h.end();
            }
        });
    }

    /// Whether `conn` is still the worker (not replaced by a newer launch).
    pub fn is_worker(&self, conn: &Arc<crate::link::worker::WorkerConn>) -> bool {
        self.worker
            .lock_ok()
            .as_ref()
            .is_some_and(|c| Arc::ptr_eq(c, conn))
    }

    fn worker(&self) -> Option<Arc<crate::link::worker::WorkerConn>> {
        self.worker.lock_ok().clone()
    }

    /// Whether an in-session helper is connected (the worker path is in use).
    pub fn has_worker(&self) -> bool {
        self.worker.lock_ok().is_some()
    }

    /// A picture arrived from the helper for `session`: hand it to the session's pump
    /// (dropped if the pump is behind).
    pub fn feed_frame(&self, session: &str, frame: crate::link::worker::ScreenFrame) {
        let tx = self
            .sessions
            .lock_ok()
            .get(session)
            .and_then(|h| h.frame_tx.clone());
        if let Some(tx) = tx {
            let _ = tx.try_send(frame);
        }
    }

    /// Turns screen and input sessions on or off (a settings reload); stops running
    /// sessions when turned off, and one still opening is refused before it runs (the
    /// switch is looked at again as it is put among the sessions).
    pub fn set_enabled(&self, on: bool) {
        self.enabled.store(on, Ordering::Relaxed);
        if !on {
            self.stop_all();
        }
    }

    /// The site's `remote.unattended` (§N.48.3): on, screen sessions start without asking
    /// the person at the machine; off (the default, and whenever the active site changes),
    /// each is asked for first, and those that began without asking end
    /// ([`Remote::end_not_allowed`]).
    pub fn set_unattended(&self, on: bool) {
        let was = self.unattended.swap(on, Ordering::Relaxed);
        if was != on {
            idn_open_protocol::log::log(&format!(
                "remote: unattended support {} by the site",
                if on {
                    "on"
                } else {
                    "off: the person at the machine is asked first"
                }
            ));
        }
        if was && !on {
            self.end_not_allowed();
        }
    }

    /// Ends the sessions that began without asking the person at the machine once the site
    /// doesn't allow that any more, each by the way it came: when the pushed setting goes
    /// off, and at each look at the site's options (a machine on the LAN). Those the person
    /// allowed go on. (They all went on, for as long as their viewer liked.)
    pub(crate) fn end_not_allowed(&self) {
        let ended: Vec<String> = {
            let mut sessions = self.sessions.lock_ok();
            let over =
                |h: &SessionHandle| !h.stop.load(Ordering::Relaxed) && h.no_longer_allowed(self);
            sessions
                .iter_mut()
                .filter(|(_, h)| over(h))
                .map(|(id, h)| {
                    h.end();
                    id.clone()
                })
                .collect()
        };
        if ended.is_empty() {
            return;
        }
        idn_open_protocol::log::log(&format!(
            "remote: {} session(s) that began without asking ended: the site's unattended \
             support is off",
            ended.len()
        ));
        let worker = self.worker();
        for s in &ended {
            if let Some(w) = &worker {
                w.stop_capture(s);
            }
            self.release_held(s);
        }
    }

    /// Whether the site's unattended support is on.
    pub fn unattended(&self) -> bool {
        self.unattended.load(Ordering::Relaxed)
    }

    /// Asks the person at the machine whether `user` may view (or control) its screen:
    /// `Ok(())` once allowed, else why not. No viewer's input is taken until it is answered,
    /// and what they hold down is let go. (The question is a window like any other: whoever
    /// controlled the screen could answer it for the person.)
    async fn ask(&self, session: &str, user: &str, control: bool) -> Result<(), Refusal> {
        struct Asking<'a>(&'a AtomicUsize);
        impl Drop for Asking<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        self.asking.fetch_add(1, Ordering::SeqCst);
        let _asking = Asking(&self.asking);
        // (The helper lets go of what is held through it as it shows the question.)
        let holding: Vec<String> = self.held.lock_ok().keys().cloned().collect();
        for s in &holding {
            self.release_held(s);
        }
        // The Node in the person's own session, no worker: the question shown from here.
        if self.worker().is_none() && self.interactive() {
            idn_open_protocol::log::log(&format!(
                "remote: asking the person at the machine to allow {user} to {}",
                if control {
                    "control the screen"
                } else {
                    "view the screen"
                }
            ));
            let stopped = || self.cancelled.lock_ok().contains(session);
            return ask_here(user, control, stopped).await;
        }
        // Nobody logged on at the machine (the login screen): nobody to ask.
        #[cfg(windows)]
        if !crate::link::session::active_console_session()
            .is_some_and(crate::link::session::user_logged_on)
        {
            return Err(Code::NotRunning.why(
                "nobody is logged on at this machine to ask (the site's unattended \
                 support is off)",
            ));
        }
        let Some(worker) = self.worker() else {
            return Err(Code::NotRunning.why(
                "nobody to ask: the desktop helper isn't running on this machine (the site's \
                 unattended support is off)",
            ));
        };
        idn_open_protocol::log::log(&format!(
            "remote: asking the person at the machine to allow {user} to {}",
            if control {
                "control the screen"
            } else {
                "view the screen"
            }
        ));
        worker.ask(session, user, control, ASK_WAIT).await
    }

    /// Handles a `remote.*` command from the link; `None` if it isn't one.
    pub async fn handle(self: &Arc<Self>, c: &Command) -> Option<(u8, Vec<u8>)> {
        self.handle_request(&c.kind, &c.payload, Uplink::Link(self.node.clone()))
            .await
    }

    /// Handles a `remote.*` request that came by `via` (the link or the trust connection,
    /// idn-site-manager.md §SM.10.7): (status, payload) as the link answers, `None` if
    /// `kind` isn't one.
    pub async fn handle_request(
        self: &Arc<Self>,
        kind: &str,
        payload: &[u8],
        via: Uplink,
    ) -> Option<(u8, Vec<u8>)> {
        // A direct link to a source here (idn-link.md §L.4.6), offered either way the
        // Site Manager reaches this machine; not remote support.
        if kind == idn_link::punch::DIRECT_OFFER {
            return Some(crate::link::direct::offered(payload).await);
        }
        if !kind.starts_with("remote.") {
            return None;
        }
        *self.last_way.lock_ok() = Some(match &via {
            Uplink::Link(_) => LastWay::Link,
            Uplink::Trust(e) => LastWay::Trust(Arc::downgrade(e)),
        });
        let r = match kind {
            "remote.monitors" => Ok(serde_json::json!({ "monitors": monitors_json() })),
            "remote.screen.start" => self.start(payload, via).await,
            "remote.screen.stop" => self.stop(payload),
            "remote.input" => self.input(payload).await,
            "remote.chat" => self.chat(payload),
            _ => return None,
        };
        Some(match r {
            Ok(v) => {
                let answer = serde_json::to_vec(&v).unwrap_or_default();
                // Never an answer the trust connection can't carry; the same over the
                // link, so that both ways behave alike.
                let size = remote_payload_size(&String::from_utf8_lossy(&answer));
                if size > MAX_REMOTE_PAYLOAD {
                    (
                        wire::ST_ERROR,
                        link_payload(Code::TooLarge.why(format!(
                            "the answer is too large for remote support ({} KiB; at most {} KiB)",
                            size.div_ceil(1024),
                            MAX_REMOTE_PAYLOAD >> 10
                        ))),
                    )
                } else {
                    (wire::ST_OK, answer)
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::Unsupported | io::ErrorKind::ConnectionRefused
                ) =>
            {
                (wire::ST_REFUSED, link_payload(e))
            }
            Err(e) => (wire::ST_ERROR, link_payload(e)),
        })
    }

    fn check_enabled(&self) -> io::Result<()> {
        if self.enabled.load(Ordering::Relaxed) {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                Code::NotAllowed.why("remote support is off on this machine"),
            ))
        }
    }

    /// Serves a remote-support request that came over the trust connection (`<remote
    /// kind="…">payload</remote>` inside `idn_node_set` `m`, idn-site-manager.md
    /// §SM.10.7) on the link's runtime (a session start waits for the person at the
    /// machine), answering on `e`: `<idn_node_set_result id="…" ok="true"><remote
    /// status="…">payload</remote></idn_node_set_result>`, the status and payload as the
    /// link's answer.
    pub fn serve_trust(
        self: &Arc<Self>,
        m: &idn_open_protocol::xml::Element,
        e: Arc<idn_open_protocol::trust::Enrollment>,
    ) {
        let id = m.attr("id").unwrap_or("0").to_owned();
        let Some(r) = m.child("remote") else {
            return;
        };
        let (kind, payload) = (
            r.attr("kind").unwrap_or("").to_owned(),
            r.text.clone().into_bytes(),
        );
        let me = self.clone();
        crate::link::client::runtime().spawn(async move {
            let (status, answer) = me
                .handle_request(&kind, &payload, Uplink::Trust(e.clone()))
                .await
                .unwrap_or((
                    wire::ST_UNKNOWN,
                    link_payload(
                        Code::BadRequest.why(format!("{kind:?} isn't a remote-support request")),
                    ),
                ));
            let reply = trust_answer(&id, status, &answer);
            let _ = tokio::task::spawn_blocking(move || e.send_to_authority(&reply)).await;
        });
    }

    async fn start(self: &Arc<Self>, payload: &[u8], via: Uplink) -> io::Result<serde_json::Value> {
        let b: StartBody = serde_json::from_slice(payload).map_err(bad_request)?;
        if b.session.is_empty() {
            return Err(bad_request("no session id"));
        }
        let session = b.session.clone();
        // One start a session: a start sent again (a held command resent after the link
        // dropped) while the first is asking or running would replace its question or
        // run a second capture under the same id.
        {
            let running = self.sessions.lock_ok().contains_key(&session);
            if running || !self.starting.lock_ok().insert(session.clone()) {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    Code::Busy.why("this session is starting or running already"),
                ));
            }
        }
        struct Starting<'a>(&'a Remote, String);
        impl Drop for Starting<'_> {
            fn drop(&mut self) {
                let mut starting = self.0.starting.lock_ok();
                starting.remove(&self.1);
                self.0.cancelled.lock_ok().remove(&self.1);
            }
        }
        let _starting = Starting(self, session.clone());
        // Stopped meanwhile.
        let stopped_early = || self.cancelled.lock_ok().contains(&session);
        let early = "stopped before it started";
        let stopped =
            || io::Error::new(io::ErrorKind::ConnectionRefused, Code::Conflict.why(early));
        let user = if b.user.is_empty() {
            "someone".to_owned()
        } else {
            b.user.clone()
        };
        // The Node's own switch first (refused, and audited, when off).
        if let Err(e) = self.check_enabled() {
            self.refused(&via, &session, &user, b.control, &e.to_string());
            return Err(e);
        }
        // Unattended support off: the person at the machine allows it first, and then
        // always sees the notice.
        let mut notify = b.notify;
        let asked = !via.unattended(self);
        if asked {
            if let Err(why) = self.ask(&session, &user, b.control).await {
                self.refused(&via, &session, &user, b.control, &why.text);
                return Err(io::Error::new(io::ErrorKind::ConnectionRefused, why));
            }
            // (Turned off meanwhile: refused all the same.)
            if let Err(e) = self.check_enabled() {
                self.refused(&via, &session, &user, b.control, &e.to_string());
                return Err(e);
            }
            notify = true;
        }
        if stopped_early() {
            self.refused(&via, &session, &user, b.control, early);
            return Err(stopped());
        }
        let fps = b.fps.unwrap_or(15).clamp(1, 60);
        let bitrate = b.bitrate.unwrap_or(4_000_000);
        let pointer = b.pointer.unwrap_or(true);
        let stop = Arc::new(AtomicBool::new(false));
        let want_key = Arc::new(AtomicBool::new(false));
        // The pictures reach the pump through this channel, from the helper (the worker)
        // or from a local capture thread. A bounded channel drops old pictures on a slow
        // link rather than piling them up.
        let (tx, rx) = tokio::sync::mpsc::channel::<crate::link::worker::ScreenFrame>(4);
        // For a worker session, the pump's end of the channel is kept so the helper's
        // pictures (routed through feed_frame) reach it, and the params so the capture can
        // resume on reconnect. A local capture hands `tx` to its thread instead.
        let (mut frame_tx, mut params) = (None, None);
        let notice = crate::link::worker::SessionNotice {
            user: user.clone(),
            control: b.control,
            notify,
        };
        let (w, h) = match self.worker() {
            Some(worker) => {
                let p = crate::link::worker::CaptureParams {
                    monitor: b.monitor,
                    fps,
                    bitrate,
                    pointer,
                };
                let size = worker.start_capture(&session, p, &notice).await?;
                frame_tx = Some(tx);
                params = Some(p);
                size
            }
            None => {
                let sp = ScreenParams {
                    monitor: b.monitor,
                    fps,
                    bitrate,
                    pointer,
                };
                let size = self
                    .start_local_capture(sp, stop.clone(), want_key.clone(), tx)
                    .await?;
                // Captured here, in the person's session: the notice shown from here too.
                if notify && self.interactive() {
                    self.banners.lock_ok().insert(
                        session.clone(),
                        crate::link::notice::Banner::show(&user, b.control),
                    );
                }
                size
            }
        };
        let controlling = b.control;
        // Stopped, or remote support turned off (unattended support, when nobody was asked),
        // while the capture opened: it is closed again. Looked at under the sessions' lock,
        // which turning it off takes to end the sessions there: this one is either refused
        // here or among those it ends.
        let refused = {
            let mut sessions = self.sessions.lock_ok();
            let refused = self
                .check_enabled()
                .err()
                .or_else(|| stopped_early().then(stopped))
                .or_else(|| {
                    (!asked && !via.unattended(self)).then(|| {
                        io::Error::new(
                            io::ErrorKind::ConnectionRefused,
                            Code::NotAllowed.why("the site's unattended support was turned off"),
                        )
                    })
                });
            if refused.is_none() {
                sessions.insert(
                    session.clone(),
                    SessionHandle {
                        stop: stop.clone(),
                        want_key,
                        user: user.clone(),
                        controlling,
                        notify,
                        unasked: (!asked).then(|| via.clone()),
                        frame_tx: frame_tx.take(),
                        params: params.take(),
                    },
                );
            }
            refused
        };
        if let Some(e) = refused {
            stop.store(true, Ordering::Relaxed);
            if let Some(w) = self.worker() {
                w.stop_capture(&session);
            }
            self.banners.lock_ok().remove(&session);
            self.refused(&via, &session, &user, controlling, &e.to_string());
            return Err(e);
        }
        let me = self.clone();
        let writer_stop = stop;
        self.station
            .session(&session, &user, controlling, notify, true);
        self.audit(&via, "start", &session, &user, controlling, notify);
        // The pump last: one that ends at once (the link just dropped) then finds the
        // session to remove and the banner to turn off.
        let (session2, user2) = (session.clone(), user.clone());
        crate::link::client::runtime().spawn(async move {
            me.pump(via, session2, user2, controlling, notify, rx, writer_stop)
                .await;
        });
        Ok(serde_json::json!({ "width": w, "height": h }))
    }

    /// Captures on a local thread (no helper): the pictures go to `tx` as [`crate::link::worker::ScreenFrame`].
    /// The screen's size once it is open, waited for [`CAPTURE_WAIT`] at most without
    /// holding the runtime's thread (the link's other work stood still with it).
    async fn start_local_capture(
        &self,
        params: ScreenParams,
        stop: Arc<AtomicBool>,
        want_key: Arc<AtomicBool>,
        tx: tokio::sync::mpsc::Sender<crate::link::worker::ScreenFrame>,
    ) -> io::Result<(u32, u32)> {
        let (size_tx, size_rx) = tokio::sync::oneshot::channel::<(u32, u32)>();
        std::thread::Builder::new()
            .name("idn-remote-capture".into())
            .spawn(move || {
                let mut cap = screen::open(&params);
                // (Opened too late: nobody waits for it, closed again.)
                if size_tx.send(cap.size()).is_err() {
                    return;
                }
                while !stop.load(Ordering::Relaxed) {
                    if want_key.swap(false, Ordering::Relaxed) {
                        cap.want_keyframe();
                    }
                    match cap.next() {
                        Ok(pic) => {
                            let f = crate::link::worker::ScreenFrame {
                                keyframe: pic.keyframe,
                                pts_ms: pic.pts_ms,
                                data: pic.data,
                            };
                            if tx.blocking_send(f).is_err() {
                                break;
                            }
                        }
                        Err(e) => {
                            idn_open_protocol::log::log(&format!("remote: capture ended: {e}"));
                            break;
                        }
                    }
                }
            })?;
        capture_size(size_rx, CAPTURE_WAIT).await
    }

    /// Opens the session's stream (by `via`, the way its start came) and writes each
    /// picture up it until the session ends (idn-site-manager.md §SM.10.3), then cleans up
    /// (banner off, audit, and the worker's capture).
    #[allow(clippy::too_many_arguments)]
    async fn pump(
        self: Arc<Self>,
        via: Uplink,
        session: String,
        user: String,
        controlling: bool,
        notify: bool,
        mut rx: tokio::sync::mpsc::Receiver<crate::link::worker::ScreenFrame>,
        writer_stop: Arc<AtomicBool>,
    ) {
        let opened = match via.open_screen(&session).await {
            Ok(x) => Some(x),
            Err(e) => {
                idn_open_protocol::log::log(&format!("remote: opening the screen stream: {e}"));
                None
            }
        };
        if let Some(mut s) = opened {
            while let Some(f) = rx.recv().await {
                if writer_stop.load(Ordering::Relaxed) {
                    break;
                }
                let buf = picture_record(f.keyframe, f.pts_ms, &f.data);
                if s.write(&buf).await.is_err() {
                    break;
                }
            }
            s.finish().await;
        }
        writer_stop.store(true, Ordering::Relaxed);
        if let Some(w) = self.worker() {
            w.stop_capture(&session);
        }
        self.sessions.lock_ok().remove(&session);
        self.release_held(&session);
        self.banners.lock_ok().remove(&session);
        self.station
            .session(&session, &user, controlling, notify, false);
        self.audit(&via, "end", &session, &user, controlling, notify);
    }

    fn stop(&self, payload: &[u8]) -> io::Result<serde_json::Value> {
        let b: StopBody = serde_json::from_slice(payload).map_err(bad_request)?;
        if let Some(h) = self.sessions.lock_ok().get_mut(&b.session) {
            h.end();
        }
        // Still starting (its question on screen, its capture opening): its start ends
        // refused, the question taken off the screen.
        let starting = {
            let starting = self.starting.lock_ok();
            starting.contains(&b.session) && self.cancelled.lock_ok().insert(b.session.clone())
        };
        if starting && let Some(w) = self.worker() {
            w.cancel_ask(&b.session);
        }
        // The worker stops capturing.
        if let Some(w) = self.worker() {
            w.stop_capture(&b.session);
        }
        self.release_held(&b.session);
        Ok(serde_json::json!({ "stopped": true }))
    }

    /// Lets go of the keys and mouse buttons a session's viewer still holds down on the
    /// Node-injected desktop. Every way a session ends comes here (a stop, the link or
    /// stream dropping, remote support switched off), so nothing stays pressed.
    fn release_held(&self, session: &str) {
        // Taken out first, its lock let go: `input` takes the injector, then `held`, and
        // holding `held` here while taking the injector deadlocked the two.
        let held = self.held.lock_ok().remove(session);
        if let Some(mut h) = held {
            let mut inj = self.injector.lock_ok();
            for e in h.release() {
                let _ = inj.inject(&e);
            }
        }
    }

    /// Refused while the person at the machine is asked something ([`Remote::ask`]).
    fn not_asking(&self) -> io::Result<()> {
        if self.asking.load(Ordering::SeqCst) == 0 {
            return Ok(());
        }
        Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            Code::Busy.why(
                "the person at the machine is being asked to allow a session: no input is \
                 taken until they answer",
            ),
        ))
    }

    async fn input(&self, payload: &[u8]) -> io::Result<serde_json::Value> {
        self.check_enabled()?;
        let b: InputBody = serde_json::from_slice(payload).map_err(bad_request)?;
        for e in &b.events {
            if let Event::ClipboardSet { text } = e {
                check_remote_text("the clipboard", text).map_err(too_large)?;
            }
        }
        // Only for a session this machine is showing (its banner on, its start audited).
        // A new viewer's first input often follows a join; ask for a keyframe so a late
        // decoder can start. (Harmless if one is already due.)
        let worker = self.worker();
        match self.sessions.lock_ok().get(&b.session) {
            // Ended (its pump still closing; a worker session's capture already let go):
            // nothing is injected for it any more, by the helper or the Node.
            Some(h) if h.stop.load(Ordering::Relaxed) => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    Code::NotFound.why("no such screen session"),
                ));
            }
            // A worker's session waiting for the next worker ([`Remote::detach_worker`]):
            // nothing is injected from the Node meanwhile.
            Some(h) if h.params.is_some() && worker.is_none() => {
                return Err(io::Error::new(
                    io::ErrorKind::NotConnected,
                    Code::NotRunning.why("the desktop helper is reconnecting"),
                ));
            }
            Some(h) if h.controlling => h.want_key.store(true, Ordering::Relaxed),
            Some(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    Code::NotAllowed.why("this screen session is view-only"),
                ));
            }
            None => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    Code::NotFound.why("no such screen session"),
                ));
            }
        }
        // The helper injects on the interactive desktop when one is connected; otherwise
        // the Node does (Linux, tests).
        self.not_asking()?;
        if let Some(worker) = worker {
            let events = serde_json::to_value(&b.events).unwrap_or_default();
            let clip = worker.input(&b.session, &events).await;
            return clipboard_answer(clip);
        }
        let mut clipboard = None;
        let mut inj = self.injector.lock_ok();
        let mut held = self.held.lock_ok();
        // Checked again under the locks: a session that ended since the check above has
        // already let go of its keys, and nothing may be pressed for it afterwards.
        let live = self
            .sessions
            .lock_ok()
            .get(&b.session)
            .is_some_and(|h| !h.stop.load(Ordering::Relaxed));
        if !live {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                Code::NotFound.why("no such screen session"),
            ));
        }
        // (Under the locks too: a question opened since lets go of what is held under them.)
        self.not_asking()?;
        let h = held.entry(b.session.clone()).or_default();
        for e in &b.events {
            match inj.inject(e) {
                Ok(Some(text)) => {
                    h.note(e);
                    clipboard = Some(text);
                }
                Ok(None) => h.note(e),
                Err(e) => return Err(e),
            }
        }
        drop((inj, held));
        clipboard_answer(clipboard)
    }

    fn chat(&self, payload: &[u8]) -> io::Result<serde_json::Value> {
        let b: ChatBody = serde_json::from_slice(payload).map_err(bad_request)?;
        check_remote_text("the chat message", &b.text).map_err(too_large)?;
        let from = if b.from.is_empty() {
            "support"
        } else {
            &b.from
        };
        // The desktop worker shows it on the station when connected (Windows: there is no
        // chat window elsewhere yet); otherwise it is kept for the local API.
        match self.worker() {
            Some(worker) if cfg!(windows) => worker.chat(from, &b.text),
            _ => self.station.chat(from, &b.text),
        }
        Ok(serde_json::json!({ "shown": true }))
    }

    /// The operator's reply from the station's chat window (idn-site-manager.md §SM.10.5): sent up to the Site
    /// Manager, which audits it and publishes it on `idn/site/events`.
    /// It goes back the way the last request came (the link, or the trust connection of
    /// a machine with no link: the Node's membership now, [`set_trust_source`]); the link
    /// before any came, or when the machine is no longer on a site's trust connection. A
    /// reply over [`MAX_REMOTE_TEXT`](idn_open_protocol::trust::MAX_REMOTE_TEXT) is
    /// refused.
    ///
    /// [`set_trust_source`]: Remote::set_trust_source
    pub fn chat_reply(&self, text: &str) -> io::Result<()> {
        check_remote_text("the chat reply", text).map_err(too_large)?;
        let v = serde_json::json!({ "user": "station", "text": text, "to_station": false });
        let last = self.last_way.lock_ok().clone();
        let via = match last {
            Some(LastWay::Trust(was)) => {
                let source = self.trust_source.lock_ok().clone();
                match source {
                    Some(now) => now(),
                    None => was.upgrade(),
                }
                .map(Uplink::Trust)
            }
            _ => None,
        }
        .unwrap_or_else(|| Uplink::Link(self.node.clone()));
        via.send("audit.chat", serde_json::to_vec(&v).unwrap_or_default());
        Ok(())
    }

    /// A session the machine refused: logged and audited with the reason (the Site
    /// Manager is answered with it too), by `via`.
    fn refused(&self, via: &Uplink, session: &str, user: &str, controlling: bool, why: &str) {
        idn_open_protocol::log::log(&format!("remote: {user}'s screen session refused: {why}"));
        let v = serde_json::json!({
            "event": "refused",
            "session": session,
            "user": user,
            "control": controlling,
            "reason": why,
        });
        via.send("audit.remote", serde_json::to_vec(&v).unwrap_or_default());
    }

    /// Records a session event to the audit (the Site Manager stores `audit.*`), by `via`.
    fn audit(
        &self,
        via: &Uplink,
        event: &str,
        session: &str,
        user: &str,
        controlling: bool,
        notify: bool,
    ) {
        let v = serde_json::json!({
            "event": event,
            "session": session,
            "user": user,
            "control": controlling,
            "notify": notify,
        });
        via.send("audit.remote", serde_json::to_vec(&v).unwrap_or_default());
    }

    /// Ends every session at once: remote support turned off, or another site (or none) the
    /// machine's. What a viewer held down is let go and the helper's captures stop now, not
    /// when each session's stream has closed; one still starting ends refused, its question
    /// taken off the screen.
    pub fn stop_all(&self) {
        let running: Vec<String> = self.sessions.lock_ok().keys().cloned().collect();
        self.end_sessions();
        let starting: Vec<String> = {
            let starting = self.starting.lock_ok();
            let mut cancelled = self.cancelled.lock_ok();
            let new = |s: &&String| cancelled.insert((*s).clone());
            starting.iter().filter(new).cloned().collect()
        };
        let worker = self.worker();
        for s in &starting {
            if let Some(w) = &worker {
                w.cancel_ask(s);
            }
        }
        for s in &running {
            if let Some(w) = &worker {
                w.stop_capture(s);
            }
            self.release_held(s);
        }
    }

    /// Every session told to end ([`SessionHandle::end`]); its stream closes by itself.
    fn end_sessions(&self) {
        for h in self.sessions.lock_ok().values_mut() {
            h.end();
        }
    }

    /// A controlling session `id` put among those running, and what is set when it is to end.
    #[cfg(test)]
    pub(crate) fn session_for_tests(&self, id: &str) -> Arc<AtomicBool> {
        let stop = Arc::new(AtomicBool::new(false));
        self.sessions.lock_ok().insert(
            id.into(),
            SessionHandle {
                stop: stop.clone(),
                want_key: Arc::new(AtomicBool::new(false)),
                user: "op".into(),
                controlling: true,
                notify: true,
                unasked: None,
                frame_tx: None,
                params: None,
            },
        );
        stop
    }

    /// The sessions now running (for the local API).
    pub fn sessions(&self) -> Vec<serde_json::Value> {
        self.sessions
            .lock_ok()
            .iter()
            .map(|(id, h)| {
                serde_json::json!({
                    "session": id,
                    "user": h.user,
                    "control": h.controlling,
                    "notify": h.notify,
                })
            })
            .collect()
    }
}

/// A request that doesn't read.
fn bad_request(e: impl std::fmt::Display) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        Code::BadRequest.why(e.to_string()),
    )
}

/// A text over what remote support carries.
fn too_large(e: impl std::fmt::Display) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        Code::TooLarge.why(e.to_string()),
    )
}

/// The answer to `remote.input` with the station's clipboard when one was read: refused
/// when it is over [`MAX_REMOTE_TEXT`](idn_open_protocol::trust::MAX_REMOTE_TEXT) as it
/// travels (a larger answer would close the trust connection), whichever way it goes.
fn clipboard_answer(clipboard: Option<String>) -> io::Result<serde_json::Value> {
    match clipboard {
        Some(t) => {
            check_remote_text("the machine's clipboard", &t).map_err(too_large)?;
            Ok(serde_json::json!({ "clipboard": t }))
        }
        None => Ok(serde_json::json!({})),
    }
}

/// The answer to a remote-support request over the trust connection (`id`: its
/// `idn_node_set`'s): the link's status and payload inside `<remote>`.
pub fn trust_answer(id: &str, status: u8, payload: &[u8]) -> idn_open_protocol::xml::Element {
    idn_open_protocol::xml::Element::new("idn_node_set_result")
        .with_attr("id", id)
        .with_attr("ok", "true")
        .with_child(
            idn_open_protocol::xml::Element::new("remote")
                .with_attr("status", &status.to_string())
                .with_text(&String::from_utf8_lossy(payload)),
        )
}

/// Asks the person at the machine from the Node's own process (it runs in their session):
/// `Ok(())` once allowed within [`ASK_WAIT`], else why not. The question goes off the screen
/// once `stopped`.
async fn ask_here(user: &str, control: bool, stopped: impl Fn() -> bool) -> Result<(), Refusal> {
    let (tx, mut rx) = tokio::sync::oneshot::channel::<(bool, String)>();
    let q = idn_input::ask::Question::ask(
        idn_input::ask::remote_text(user, control),
        ASK_WAIT,
        move |allow, why| {
            let _ = tx.send((allow, why));
        },
    );
    // (The question ends itself at ASK_WAIT; a little longer here, for it to say so.)
    let until = tokio::time::Instant::now() + ASK_WAIT + Duration::from_secs(5);
    let r = loop {
        match tokio::time::timeout(Duration::from_millis(200), &mut rx).await {
            Err(_) if stopped() => {
                q.close();
                return Err(Code::Conflict.why("stopped before it started"));
            }
            Err(_) if tokio::time::Instant::now() < until => {}
            r => break r,
        }
    };
    match r {
        Ok(Ok((true, _))) => Ok(()),
        Ok(Ok((false, why))) if !why.is_empty() => Err(Code::MachineRefused.why(why)),
        Ok(Ok((false, _))) => Err(Code::MachineRefused.why("refused by the person at the machine")),
        Ok(Err(_)) => Err(Code::Timeout.why("the question went away unanswered")),
        Err(_) => {
            q.close();
            Err(Code::Timeout.why(format!(
                "no answer from the person at the machine in {} s",
                ASK_WAIT.as_secs()
            )))
        }
    }
}

fn monitors_json() -> Vec<serde_json::Value> {
    screen::monitors()
        .into_iter()
        .map(|m| {
            let mut v = serde_json::json!({
                "index": m.index,
                "id": m.id,
                "name": m.name,
                "width": m.width,
                "height": m.height,
                "primary": m.primary,
            });
            // (Not a real monitor: said, so nobody offers it as one.)
            if m.placeholder {
                v["placeholder"] = serde_json::json!(true);
            }
            v
        })
        .collect()
}

/// How long a local capture may take to open.
const CAPTURE_WAIT: Duration = Duration::from_secs(5);

/// The size a capture's thread says as it opened, waited for `limit` at most.
async fn capture_size(
    size: tokio::sync::oneshot::Receiver<(u32, u32)>,
    limit: Duration,
) -> io::Result<(u32, u32)> {
    match tokio::time::timeout(limit, size).await {
        Ok(Ok(size)) => Ok(size),
        _ => Err(io::Error::other(
            Code::Timeout.why("the screen capture didn't open in time"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// While a capture opens, the runtime's one thread goes on with its other work; one that
    /// doesn't open in time, or whose thread ended, is refused.
    #[test]
    fn a_capture_is_waited_for_off_the_runtimes_thread() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let (tx, rx) = tokio::sync::oneshot::channel();
            // (Sent by a task on the same thread: a wait that held it would never end.)
            tokio::spawn(async move {
                let _ = tx.send((1920, 1080));
            });
            let size = capture_size(rx, Duration::from_secs(20)).await;
            assert_eq!(size.unwrap(), (1920, 1080));
            let (tx, rx) = tokio::sync::oneshot::channel();
            let e = capture_size(rx, Duration::from_millis(20))
                .await
                .unwrap_err();
            assert!(e.to_string().contains("in time"), "{e}");
            assert!(tx.send((1, 1)).is_err(), "nobody waits any more");
            let (tx, rx) = tokio::sync::oneshot::channel();
            drop(tx);
            assert!(capture_size(rx, Duration::from_secs(20)).await.is_err());
        });
    }
    use crate::link::worker::{CaptureParams, WorkerConn};
    use idn_open_protocol::trust::MAX_REMOTE_TEXT;

    /// A desktop switch: the old helper leaves before the service launches the new one.
    /// The worker's session waits for it (no input meanwhile), and its capture is asked of
    /// the new helper.
    #[test]
    fn a_worker_session_is_resumed_on_the_helper_that_connects_after_the_old_one_left() {
        let d = idn_common::testing::TempDir::new("remote-worker");
        let node = LinkClient::start(crate::link::client::LinkConfig {
            state_dir: d.to_path_buf(),
            name: "remote".into(),
            version: "test".into(),
            sites: None,
            settings: None,
            carrier: None,
        })
        .unwrap();
        let r = Remote::new(node.clone(), true, Arc::new(LogStation::default()));
        let (old, _old_rx) = WorkerConn::for_tests();
        assert!(r.attach_worker(old.clone(), false));
        let (tx, _frames) = tokio::sync::mpsc::channel(4);
        let p = CaptureParams {
            monitor: None,
            fps: 15,
            bitrate: 1_000_000,
            pointer: true,
        };
        let stop = Arc::new(AtomicBool::new(false));
        r.sessions.lock_ok().insert(
            "s1".into(),
            SessionHandle {
                stop: stop.clone(),
                want_key: Arc::new(AtomicBool::new(false)),
                user: "op".into(),
                controlling: true,
                notify: true,
                unasked: None,
                frame_tx: Some(tx),
                params: Some(p),
            },
        );
        r.detach_worker(&old);
        assert!(!stop.load(Ordering::Relaxed), "not ended at once");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let e = rt
            .block_on(r.input(br#"{"session":"s1","events":[]}"#))
            .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotConnected, "{e}");
        let (new, mut rx) = WorkerConn::for_tests();
        assert!(r.attach_worker(new, true));
        let sent = WorkerConn::sent(&mut rx);
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!(sent[0]["op"], "start");
        assert_eq!(sent[0]["session"], "s1");
        assert_eq!(sent[0]["user"], "op");
        node.stop();
    }

    /// A worker session stopped while its helper is away (its pump still closing) takes no
    /// more input: none reaches the Node's own injector.
    #[test]
    fn an_ended_session_takes_no_input_from_the_node() {
        let d = idn_common::testing::TempDir::new("remote-ended-input");
        let node = LinkClient::start(crate::link::client::LinkConfig {
            state_dir: d.to_path_buf(),
            name: "remote".into(),
            version: "test".into(),
            sites: None,
            settings: None,
            carrier: None,
        })
        .unwrap();
        let r = Remote::new(node.clone(), true, Arc::new(LogStation::default()));
        let (old, _old_rx) = WorkerConn::for_tests();
        assert!(r.attach_worker(old.clone(), false));
        let (tx, _frames) = tokio::sync::mpsc::channel(4);
        r.sessions.lock_ok().insert(
            "s1".into(),
            SessionHandle {
                stop: Arc::new(AtomicBool::new(false)),
                want_key: Arc::new(AtomicBool::new(false)),
                user: "op".into(),
                controlling: true,
                notify: true,
                unasked: None,
                frame_tx: Some(tx),
                params: Some(CaptureParams {
                    monitor: None,
                    fps: 15,
                    bitrate: 1_000_000,
                    pointer: true,
                }),
            },
        );
        r.detach_worker(&old);
        r.stop(br#"{"session":"s1"}"#).unwrap();
        // (Still listed until its pump closes.)
        assert!(r.sessions.lock_ok().contains_key("s1"));
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let e = rt
            .block_on(r.input(br#"{"session":"s1","events":[]}"#))
            .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied, "{e}");
        node.stop();
    }

    /// A view-only session presses nothing on this machine, nor through the desktop helper;
    /// neither does a session that isn't there. One that controls does.
    #[test]
    fn a_view_only_session_presses_nothing() {
        let d = idn_common::testing::TempDir::new("remote-view-only");
        let node = LinkClient::start(crate::link::client::LinkConfig {
            state_dir: d.to_path_buf(),
            name: "remote".into(),
            version: "test".into(),
            sites: None,
            settings: None,
            carrier: None,
        })
        .unwrap();
        let r = Remote::new(node.clone(), true, Arc::new(LogStation::default()));
        let recording = input::Recording::default();
        let pressed = recording.events.clone();
        *r.injector.lock_ok() = Box::new(recording);
        for (id, controlling) in [("view", false), ("control", true)] {
            r.sessions.lock_ok().insert(
                id.into(),
                SessionHandle {
                    stop: Arc::new(AtomicBool::new(false)),
                    want_key: Arc::new(AtomicBool::new(false)),
                    user: "op".into(),
                    controlling,
                    notify: true,
                    unasked: None,
                    frame_tx: None,
                    params: None,
                },
            );
        }
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let press = |session: &str| {
            let b = serde_json::json!({
                "session": session,
                "events": [{ "t": "key", "code": "KeyA", "down": true }],
            });
            rt.block_on(r.input(b.to_string().as_bytes()))
        };
        let refused = |session: &str, why: &str| {
            let e = press(session).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::PermissionDenied, "{e}");
            assert!(e.to_string().contains(why), "{e}");
        };
        refused("view", "view-only");
        refused("nobody", "no such screen session");
        assert!(pressed.lock_ok().is_empty());
        press("control").unwrap();
        let key = Event::Key {
            code: "KeyA".into(),
            down: true,
        };
        assert_eq!(*pressed.lock_ok(), [key]);
        // With a desktop helper connected: nothing is sent to it.
        let (worker, mut rx) = WorkerConn::for_tests();
        assert!(r.attach_worker(worker, false));
        let _ = WorkerConn::sent(&mut rx);
        refused("view", "view-only");
        refused("nobody", "no such screen session");
        assert!(WorkerConn::sent(&mut rx).is_empty());
        assert_eq!(pressed.lock_ok().len(), 1);
        node.stop();
    }

    /// A picture's record byte for byte (idn-node.md §N.48.1): keyframe flag, timestamp (8,
    /// LE), length (4, LE), the picture.
    #[test]
    fn a_picture_record_is_laid_out_as_specified() {
        assert_eq!(
            picture_record(true, 0x0102_0304_0506_0708, b"abc"),
            [1, 8, 7, 6, 5, 4, 3, 2, 1, 3, 0, 0, 0, b'a', b'b', b'c']
        );
        assert_eq!(
            picture_record(false, 1, b""),
            [0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]
        );
    }

    /// A stop that comes while the person at the machine is asked ends the start refused,
    /// the question taken off the screen (it went on, and opened the session for a viewer
    /// already gone).
    #[test]
    fn a_stop_while_the_person_is_asked_ends_the_start() {
        let d = idn_common::testing::TempDir::new("remote-stop-asking");
        let node = LinkClient::start(crate::link::client::LinkConfig {
            state_dir: d.to_path_buf(),
            name: "remote".into(),
            version: "test".into(),
            sites: None,
            settings: None,
            carrier: None,
        })
        .unwrap();
        let r = Remote::new(node.clone(), true, Arc::new(LogStation::default()));
        let (w, mut rx) = WorkerConn::for_tests();
        assert!(r.attach_worker(w, false));
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let start = r.handle_request(
            "remote.screen.start",
            br#"{"session":"s1","user":"op"}"#,
            Uplink::Link(node.clone()),
        );
        let stop = async {
            // (The question on screen by then.)
            tokio::time::sleep(Duration::from_millis(200)).await;
            r.handle_request(
                "remote.screen.stop",
                br#"{"session":"s1"}"#,
                Uplink::Link(node.clone()),
            )
            .await
        };
        let (started, stopped) = rt.block_on(async {
            tokio::join!(tokio::time::timeout(Duration::from_secs(5), start), stop)
        });
        let (status, why) = started.expect("the start ended at the stop").unwrap();
        assert_eq!(status, wire::ST_REFUSED);
        assert!(String::from_utf8_lossy(&why).contains("stopped"));
        assert_eq!(stopped.unwrap().0, wire::ST_OK);
        assert!(r.sessions.lock_ok().is_empty());
        let ops: Vec<String> = WorkerConn::sent(&mut rx)
            .iter()
            .map(|v| v["op"].as_str().unwrap_or("").to_owned())
            .collect();
        assert!(
            ops.iter().any(|o| o == "ask") && ops.iter().any(|o| o == "ask_end"),
            "{ops:?}"
        );
        node.stop();
    }

    /// Another site, or none, while the person at the machine is asked and another session
    /// runs: both end, the question off the screen, the helper told to stop the capture.
    #[test]
    fn every_session_ends_at_once_with_the_one_being_asked_for() {
        let d = idn_common::testing::TempDir::new("remote-stop-all");
        let node = LinkClient::start(crate::link::client::LinkConfig {
            state_dir: d.to_path_buf(),
            name: "remote".into(),
            version: "test".into(),
            sites: None,
            settings: None,
            carrier: None,
        })
        .unwrap();
        let r = Remote::new(node.clone(), true, Arc::new(LogStation::default()));
        let (w, mut rx) = WorkerConn::for_tests();
        assert!(r.attach_worker(w, false));
        let running = r.session_for_tests("s0");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let start = r.handle_request(
            "remote.screen.start",
            br#"{"session":"s1","user":"op"}"#,
            Uplink::Link(node.clone()),
        );
        let left = async {
            // (The question on screen by then.)
            tokio::time::sleep(Duration::from_millis(200)).await;
            r.stop_all();
        };
        let (started, ()) = rt.block_on(async {
            tokio::join!(tokio::time::timeout(Duration::from_secs(5), start), left)
        });
        let (status, why) = started.expect("the start ended").unwrap();
        assert_eq!(status, wire::ST_REFUSED);
        assert!(String::from_utf8_lossy(&why).contains("stopped"));
        assert!(running.load(Ordering::Relaxed));
        let ops: Vec<(String, String)> = WorkerConn::sent(&mut rx)
            .iter()
            .map(|v| {
                let of = |k: &str| v[k].as_str().unwrap_or("").to_owned();
                (of("op"), of("session"))
            })
            .collect();
        let has = |op: &str, s: &str| ops.iter().any(|(o, x)| o == op && x == s);
        assert!(has("ask_end", "s1") && has("stop", "s0"), "{ops:?}");
        assert!(!has("start", "s1"), "{ops:?}");
        node.stop();
    }

    /// While the person at the machine is asked to allow a session, one that controls the
    /// screen presses nothing (it could answer for them), and what it held is let go; once
    /// they answered it controls again.
    #[test]
    fn no_input_is_taken_while_the_person_is_asked() {
        let d = idn_common::testing::TempDir::new("remote-asking-input");
        let node = LinkClient::start(crate::link::client::LinkConfig {
            state_dir: d.to_path_buf(),
            name: "remote".into(),
            version: "test".into(),
            sites: None,
            settings: None,
            carrier: None,
        })
        .unwrap();
        let r = Remote::new(node.clone(), true, Arc::new(LogStation::default()));
        let recording = input::Recording::default();
        let pressed = recording.events.clone();
        *r.injector.lock_ok() = Box::new(recording);
        let _running = r.session_for_tests("s0");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let press = br#"{"session":"s0","events":[{"t":"key","code":"KeyA","down":true}]}"#;
        rt.block_on(r.input(press)).unwrap();
        assert_eq!(pressed.lock_ok().len(), 1);
        let (w, mut rx) = WorkerConn::for_tests();
        assert!(r.attach_worker(w.clone(), false));
        let _ = WorkerConn::sent(&mut rx);
        rt.block_on(async {
            let during = async {
                // (The question on screen by then.)
                tokio::time::sleep(Duration::from_millis(200)).await;
                let e = r.input(press).await.unwrap_err();
                assert!(e.to_string().contains("being asked"), "{e}");
                w.cancel_ask("s1");
            };
            let (allowed, ()) = tokio::join!(r.ask("s1", "op", false), during);
            assert!(allowed.is_err());
        });
        let ops: Vec<String> = WorkerConn::sent(&mut rx)
            .iter()
            .map(|v| v["op"].as_str().unwrap_or("").to_owned())
            .collect();
        assert_eq!(ops, ["ask", "ask_end"], "no input");
        // What was held is let go of.
        assert_eq!(pressed.lock_ok().len(), 2);
        assert!(r.not_asking().is_ok());
        node.stop();
    }

    /// Remote support turned off while a session's capture opens, with nobody asked (the
    /// site's unattended support on): the session is refused and its capture closed, not
    /// run on.
    #[test]
    fn turned_off_while_the_capture_opens_ends_the_start() {
        let d = idn_common::testing::TempDir::new("remote-off-opening");
        let node = LinkClient::start(crate::link::client::LinkConfig {
            state_dir: d.to_path_buf(),
            name: "remote".into(),
            version: "test".into(),
            sites: None,
            settings: None,
            carrier: None,
        })
        .unwrap();
        let r = Remote::new(node.clone(), true, Arc::new(LogStation::default()));
        r.set_unattended(true);
        let (w, mut rx) = WorkerConn::for_tests();
        assert!(r.attach_worker(w.clone(), false));
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let start = r.handle_request(
            "remote.screen.start",
            br#"{"session":"s1","user":"op"}"#,
            Uplink::Link(node.clone()),
        );
        let off = async {
            // (The helper asked for its capture by then; it answers once remote support is
            // off.)
            tokio::time::sleep(Duration::from_millis(200)).await;
            r.set_enabled(false);
            w.answer_size("s1", (640, 480));
        };
        let (started, ()) = rt.block_on(async {
            tokio::join!(tokio::time::timeout(Duration::from_secs(5), start), off)
        });
        let (status, why) = started.expect("the start ended").unwrap();
        assert_eq!(status, wire::ST_REFUSED);
        assert!(String::from_utf8_lossy(&why).contains("remote support is off"));
        assert!(r.sessions.lock_ok().is_empty());
        let ops: Vec<String> = WorkerConn::sent(&mut rx)
            .iter()
            .map(|v| v["op"].as_str().unwrap_or("").to_owned())
            .collect();
        assert_eq!(ops, ["start", "stop"], "its capture closed");
        node.stop();
    }

    /// The site's unattended support turned off ends the session that began without asking,
    /// its capture too; one the person at the machine allowed goes on.
    #[test]
    fn unattended_support_off_ends_what_began_without_asking() {
        let d = idn_common::testing::TempDir::new("remote-unattended-off");
        let node = LinkClient::start(crate::link::client::LinkConfig {
            state_dir: d.to_path_buf(),
            name: "remote".into(),
            version: "test".into(),
            sites: None,
            settings: None,
            carrier: None,
        })
        .unwrap();
        let r = Remote::new(node.clone(), true, Arc::new(LogStation::default()));
        r.set_unattended(true);
        let (w, mut rx) = WorkerConn::for_tests();
        assert!(r.attach_worker(w.clone(), false));
        let allowed = r.session_for_tests("asked");
        let unasked = r.session_for_tests("unasked");
        r.sessions.lock_ok().get_mut("unasked").unwrap().unasked = Some(Uplink::Link(node.clone()));
        r.set_unattended(true);
        r.end_not_allowed();
        assert!(!unasked.load(Ordering::Relaxed), "still allowed");
        r.set_unattended(false);
        assert!(unasked.load(Ordering::Relaxed));
        assert!(!allowed.load(Ordering::Relaxed), "the person allowed it");
        let ops: Vec<(String, String)> = WorkerConn::sent(&mut rx)
            .iter()
            .map(|v| {
                let of = |k: &str| v[k].as_str().unwrap_or("").to_owned();
                (of("op"), of("session"))
            })
            .collect();
        assert_eq!(ops, [("stop".to_owned(), "unasked".to_owned())]);
        node.stop();
    }

    /// The station's clipboard goes up only within the cap; over it, an error, never an
    /// answer the trust connection can't carry.
    #[test]
    fn a_clipboard_over_the_cap_is_answered_with_an_error() {
        assert_eq!(clipboard_answer(None).unwrap(), serde_json::json!({}));
        let fits = "x".repeat(MAX_REMOTE_TEXT);
        assert_eq!(
            clipboard_answer(Some(fits.clone())).unwrap()["clipboard"],
            fits.as_str()
        );
        let e = clipboard_answer(Some("x".repeat(MAX_REMOTE_TEXT + 1))).unwrap_err();
        assert!(e.to_string().contains("clipboard is too large"), "{e}");
        // Counted as it travels: escaped characters weigh more.
        assert!(clipboard_answer(Some("<".repeat(MAX_REMOTE_TEXT / 4 + 1))).is_err());
    }
}
