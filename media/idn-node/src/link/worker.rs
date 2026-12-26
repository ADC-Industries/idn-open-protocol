//! The desktop worker channel (idn-node.md §N.48.2, idn-node.md §N.12.2): on Windows the Node runs as
//! a service in session 0, where it cannot capture, drive or show anything on the user's
//! screen, so the capture, input, chat and the question to the person at the machine
//! happen in the per-user helper's desktop worker (`idn-session --desktop`), which the
//! service starts on the interactive desktop ([`crate::link::session`]); off Windows the
//! session agent runs it in the user's session. The worker connects back to the Node's
//! local API over a WebSocket: the Node forwards each screen session's question,
//! start/stop, input and chat to it, and relays the pictures it sends up the IDN link to
//! the Site Manager.
//!
//! When no worker is connected (Linux, or before the helper starts) the Node captures and
//! injects directly ([`crate::link::remote`]'s own path), so the same code is testable without
//! a helper. The helper side ([`run_worker`]) uses the synthetic capture where there is no
//! display, so the whole relay is exercised in tests.
//!
//! Who may be the worker (loopback only): on Windows the process the service launched,
//! with the one-time secret the service handed it in its environment ([`SECRET_ENV`],
//! [`Launches`]) and, checked by the system's TCP table, from that process; off Windows
//! the session agent with the worker's token (`session/worker.token`, in the state folder
//! the agent's user may read). A worker the service launched replaces the one connected
//! (a desktop switch launches a new one); any other connection is refused while a worker
//! is connected.
//!
//! Protocol: the Node sends JSON commands as text —
//! `{"op":"ask",session,user,control,seconds}`, `{"op":"ask_end",session}`,
//! `{"op":"start",session,monitor,fps,bitrate,pointer,notify,user,control}` (`notify`: the
//! worker shows the session's notice until its stop, [`crate::link::notice`]),
//! `{"op":"stop",session}`,
//! `{"op":"input",session,events}`, `{"op":"chat",from,text}`. The helper sends JSON back
//! — `{"op":"answer",session,allow,why?}`, `{"op":"size",session,width,height}`,
//! `{"op":"clipboard",session,text}`, `{"op":"chatreply",text}`,
//! `{"op":"ended",session}` (its capture ended by itself, or never started) — and each
//! picture as one binary message: `sidlen (u8) | session | keyframe (u8) | pts_ms (i64 LE)
//! | H.264`.

use crate::link::input::{self, Event};
use crate::link::screen::{self, ScreenParams};
use crate::refused::{Code, Refusal};
use idn_common::sync::LockOk as _;
use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

/// One encoded picture from the worker, bound for a session's IDN stream.
pub struct ScreenFrame {
    pub keyframe: bool,
    pub pts_ms: i64,
    pub data: Vec<u8>,
}

/// How a session wants its screen captured, kept so the capture can be re-requested when a
/// new helper connects (a desktop switch relaunches the helper, idn-node.md §N.48.2).
#[derive(Debug, Clone, Copy)]
pub struct CaptureParams {
    pub monitor: Option<u32>,
    pub fps: u32,
    pub bitrate: u64,
    pub pointer: bool,
}

/// How long the Node waits for the helper's answer to a capture's start (its size).
pub const START_WAIT: Duration = Duration::from_secs(8);

/// The environment variable the service hands the desktop worker its one-time secret in
/// (Windows): the worker gives it as its bearer token.
pub const SECRET_ENV: &str = "IDN_WORKER_SECRET";

/// The desktop worker the service launched last (Windows): its one-time secret and its
/// process id. Each launch makes a new secret; the last one alone is taken.
#[derive(Default)]
pub struct Launches {
    current: Mutex<Option<(String, u32)>>,
}

impl Launches {
    /// A new secret for the next launch (32 random bytes, base32).
    pub fn new_secret() -> String {
        data_encoding::BASE32_NOPAD.encode(&idn_open_protocol::random::secure_random::<32>())
    }

    /// The worker launched with `secret` is process `pid`: the one taken from now on.
    pub fn set(&self, secret: String, pid: u32) {
        *self.current.lock_ok() = Some((secret, pid));
    }

    /// No worker launched (the service stopped supervising one).
    pub fn clear(&self) {
        *self.current.lock_ok() = None;
    }

    /// The launched worker's process id, when `given` is its secret.
    pub fn matches(&self, given: &str) -> Option<u32> {
        self.current.lock_ok().as_ref().and_then(|(s, pid)| {
            idn_open_protocol::trust::proto::same_secret(given.as_bytes(), s.as_bytes())
                .then_some(*pid)
        })
    }
}

/// Who started a screen session and whether the machine shows its notice (§N.48.3).
#[derive(Debug, Clone, Default)]
pub struct SessionNotice {
    /// The Site Manager's user.
    pub user: String,
    /// Viewing and controlling (else viewing).
    pub control: bool,
    /// The notice shown while the session lasts.
    pub notify: bool,
}

/// The Node's handle to a connected helper. Commands go out through `out` (written on the
/// socket by the serve loop); the helper's size and clipboard answers wake the waiters.
/// Pictures are routed by the session, through [`crate::link::remote::Remote`], not here, so they
/// keep flowing to the same session when the helper reconnects.
pub struct WorkerConn {
    out: mpsc::UnboundedSender<axum::extract::ws::Message>,
    sizes: Mutex<HashMap<String, oneshot::Sender<(u32, u32)>>>,
    clips: Mutex<HashMap<String, oneshot::Sender<String>>>,
    /// Questions to the person at the machine, waiting for their answer.
    asks: Mutex<HashMap<String, oneshot::Sender<(bool, String)>>>,
}

impl WorkerConn {
    fn send(&self, v: serde_json::Value) {
        let _ = self
            .out
            .send(axum::extract::ws::Message::Text(v.to_string().into()));
    }

    fn send_start(&self, session: &str, p: CaptureParams, n: &SessionNotice) {
        self.send(serde_json::json!({
            "op": "start", "session": session, "monitor": p.monitor,
            "fps": p.fps, "bitrate": p.bitrate, "pointer": p.pointer,
            "notify": n.notify, "user": n.user, "control": n.control,
        }));
    }

    /// Asks the helper to capture `session` (and to show its notice, `n`) and returns the
    /// picture size once it answers (within [`START_WAIT`]).
    pub async fn start_capture(
        &self,
        session: &str,
        p: CaptureParams,
        n: &SessionNotice,
    ) -> io::Result<(u32, u32)> {
        self.start_capture_within(session, p, n, START_WAIT).await
    }

    /// [`start_capture`](Self::start_capture), waiting `wait` for the size.
    async fn start_capture_within(
        &self,
        session: &str,
        p: CaptureParams,
        n: &SessionNotice,
        wait: Duration,
    ) -> io::Result<(u32, u32)> {
        let (tx, rx) = oneshot::channel();
        self.sizes.lock_ok().insert(session.to_owned(), tx);
        self.send_start(session, p, n);
        match tokio::time::timeout(wait, rx).await {
            Ok(Ok(size)) => Ok(size),
            _ => {
                // The helper may have started it all the same (a slow open): stopped, so
                // its capture and notice don't run on with no session, and a start sent
                // again isn't ignored as one it holds.
                self.stop_capture(session);
                Err(io::Error::other(
                    Code::Timeout.why("the helper didn't start the capture in time"),
                ))
            }
        }
    }

    /// Re-requests a capture (and its notice) on a freshly connected helper (its size
    /// answer is ignored, the session already knows it).
    pub fn resume_capture(&self, session: &str, p: CaptureParams, n: &SessionNotice) {
        self.send_start(session, p, n);
    }

    /// Stops a capture.
    pub fn stop_capture(&self, session: &str) {
        self.sizes.lock_ok().remove(session);
        self.clips.lock_ok().remove(session);
        self.send(serde_json::json!({ "op": "stop", "session": session }));
    }

    /// Forwards input to the helper; returns the clipboard text if a get was asked for.
    pub async fn input(&self, session: &str, events: &serde_json::Value) -> Option<String> {
        let wants_clip = events.as_array().is_some_and(|a| {
            a.iter()
                .any(|e| e.get("t").and_then(|t| t.as_str()) == Some("clipboardget"))
        });
        let rx = wants_clip.then(|| {
            let (tx, rx) = oneshot::channel();
            self.clips.lock_ok().insert(session.to_owned(), tx);
            rx
        });
        self.send(serde_json::json!({ "op": "input", "session": session, "events": events }));
        match rx {
            Some(rx) => tokio::time::timeout(Duration::from_secs(5), rx)
                .await
                .ok()
                .and_then(Result::ok),
            None => None,
        }
    }

    /// Asks the person at the machine whether `user` may view (`control`: and control) the
    /// screen for `session`: `Ok(())` once they allow it within `wait`; else why not.
    pub async fn ask(
        &self,
        session: &str,
        user: &str,
        control: bool,
        wait: Duration,
    ) -> Result<(), Refusal> {
        let (tx, rx) = oneshot::channel();
        self.asks.lock_ok().insert(session.to_owned(), tx);
        self.send(serde_json::json!({
            "op": "ask", "session": session, "user": user, "control": control,
            "seconds": wait.as_secs(),
        }));
        let r = tokio::time::timeout(wait, rx).await;
        self.asks.lock_ok().remove(session);
        match r {
            Ok(Ok((true, _))) => Ok(()),
            Ok(Ok((false, why))) if !why.is_empty() => Err(Code::MachineRefused.why(why)),
            Ok(Ok((false, _))) => {
                Err(Code::MachineRefused.why("refused by the person at the machine"))
            }
            Ok(Err(_)) => Err(Code::NotRunning.why("the desktop helper went away while asking")),
            Err(_) => {
                // The question taken off the screen.
                self.send(serde_json::json!({ "op": "ask_end", "session": session }));
                Err(Code::Timeout.why(format!(
                    "no answer from the person at the machine in {} s",
                    wait.as_secs()
                )))
            }
        }
    }

    /// Ends the question for `session`, if one is waiting, as not allowed (the session was
    /// stopped meanwhile), and takes it off the screen.
    pub fn cancel_ask(&self, session: &str) {
        let waiting = self.asks.lock_ok().remove(session);
        if let Some(tx) = waiting {
            let _ = tx.send((false, "stopped before it started".into()));
            self.send(serde_json::json!({ "op": "ask_end", "session": session }));
        }
    }

    /// Asks the helper to show a chat message on the station.
    pub fn chat(&self, from: &str, text: &str) {
        self.send(serde_json::json!({ "op": "chat", "from": from, "text": text }));
    }
}

#[cfg(test)]
impl WorkerConn {
    /// A connection with no socket: what the Node sends it comes out of the receiver.
    pub(crate) fn for_tests() -> (
        Arc<WorkerConn>,
        mpsc::UnboundedReceiver<axum::extract::ws::Message>,
    ) {
        let (out, rx) = mpsc::unbounded_channel();
        let conn = Arc::new(WorkerConn {
            out,
            sizes: Mutex::new(HashMap::new()),
            clips: Mutex::new(HashMap::new()),
            asks: Mutex::new(HashMap::new()),
        });
        (conn, rx)
    }

    /// The helper's answer to `session`'s start: its picture's size.
    pub(crate) fn answer_size(&self, session: &str, size: (u32, u32)) {
        if let Some(tx) = self.sizes.lock_ok().remove(session) {
            let _ = tx.send(size);
        }
    }

    /// The JSON commands sent so far.
    pub(crate) fn sent(
        rx: &mut mpsc::UnboundedReceiver<axum::extract::ws::Message>,
    ) -> Vec<serde_json::Value> {
        let mut v = Vec::new();
        while let Ok(m) = rx.try_recv() {
            if let axum::extract::ws::Message::Text(t) = m {
                v.push(serde_json::from_str(&t).unwrap());
            }
        }
        v
    }
}

/// Serves a helper's worker connection: registers it on `remote`, writes the Node's
/// commands to it, and dispatches its pictures and answers until it disconnects.
/// `replace`: the worker the service launched, which takes over from one connected;
/// otherwise the connection is closed at once while another worker is connected.
pub async fn serve(
    remote: Arc<crate::link::remote::Remote>,
    socket: axum::extract::ws::WebSocket,
    replace: bool,
) {
    use futures::{SinkExt, StreamExt};
    let (out, mut out_rx) = mpsc::unbounded_channel();
    let conn = Arc::new(WorkerConn {
        out,
        sizes: Mutex::new(HashMap::new()),
        clips: Mutex::new(HashMap::new()),
        asks: Mutex::new(HashMap::new()),
    });
    if !remote.attach_worker(conn.clone(), replace) {
        // (Dropping the socket closes it.)
        return;
    }
    let (mut sink, mut stream) = socket.split();
    let writer = tokio::spawn(async move {
        while let Some(m) = out_rx.recv().await {
            if sink.send(m).await.is_err() {
                break;
            }
        }
    });
    while let Some(Ok(msg)) = stream.next().await {
        // Replaced by a newer launch: this one's pictures and answers no longer count.
        if !remote.is_worker(&conn) {
            break;
        }
        use axum::extract::ws::Message;
        match msg {
            Message::Binary(b) => route_frame(&remote, &b),
            Message::Text(t) => {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&t) {
                    let session = v.get("session").and_then(|s| s.as_str()).unwrap_or("");
                    match v.get("op").and_then(|o| o.as_str()) {
                        Some("size") => {
                            let w = v.get("width").and_then(|x| x.as_u64()).unwrap_or(0) as u32;
                            let h = v.get("height").and_then(|x| x.as_u64()).unwrap_or(0) as u32;
                            if let Some(tx) = conn.sizes.lock_ok().remove(session) {
                                let _ = tx.send((w, h));
                            }
                        }
                        Some("clipboard") => {
                            let text = v
                                .get("text")
                                .and_then(|t| t.as_str())
                                .unwrap_or("")
                                .to_owned();
                            if let Some(tx) = conn.clips.lock_ok().remove(session) {
                                let _ = tx.send(text);
                            }
                        }
                        // The person at the machine answered a question.
                        Some("answer") => {
                            let allow = v.get("allow").and_then(|a| a.as_bool()).unwrap_or(false);
                            let why = v
                                .get("why")
                                .and_then(|w| w.as_str())
                                .unwrap_or("")
                                .to_owned();
                            if let Some(tx) = conn.asks.lock_ok().remove(session) {
                                let _ = tx.send((allow, why));
                            }
                        }
                        // The operator typed a reply in the chat window.
                        Some("chatreply") => {
                            let text = v.get("text").and_then(|t| t.as_str()).unwrap_or("");
                            if let Err(e) = remote.chat_reply(text) {
                                idn_open_protocol::log::log(&format!("remote: {e}"));
                            }
                        }
                        // Its capture there ended by itself.
                        Some("ended") => remote.capture_ended(&conn, session),
                        _ => {}
                    }
                }
            }
            Message::Close(_) => break,
            _ => {}
        }
    }
    writer.abort();
    remote.detach_worker(&conn);
}

/// Parses a binary picture `sidlen | session | keyframe | pts_ms | H.264` and hands it to
/// the session's pump through the Node (dropped if the pump is behind, so a slow link
/// never blocks the helper).
fn route_frame(remote: &crate::link::remote::Remote, b: &[u8]) {
    if b.is_empty() {
        return;
    }
    let sl = b[0] as usize;
    if b.len() < 1 + sl + 9 {
        return;
    }
    let session = String::from_utf8_lossy(&b[1..1 + sl]).into_owned();
    let p = 1 + sl;
    let keyframe = b[p] != 0;
    let pts_ms = i64::from_le_bytes(b[p + 1..p + 9].try_into().unwrap());
    let data = b[p + 9..].to_vec();
    remote.feed_frame(
        &session,
        ScreenFrame {
            keyframe,
            pts_ms,
            data,
        },
    );
}

// ---------------------------------------------------------------------------------------
// The helper side.

/// Runs the helper's worker loop: connects to the Node's local API and serves screen
/// captures, input and chat on the interactive desktop until `stop` is set. Reconnects if
/// the link drops. `base` is like `http://127.0.0.1:29208`; `token` the local API token.
pub async fn run_worker(base: &str, token: &str, stop: Arc<AtomicBool>) {
    run_worker_with(base, || Ok(token.to_owned()), stop).await
}

/// [`run_worker`] with the token read again before each connect: the session agent's
/// worker, started before the Node wrote its token, or kept past a new API token and a
/// restart, picks up the current one.
pub async fn run_worker_with(
    base: &str,
    token: impl Fn() -> io::Result<String>,
    stop: Arc<AtomicBool>,
) {
    let url = base
        .replacen("http://", "ws://", 1)
        .replacen("https://", "wss://", 1)
        + "/remote/worker";
    // A missing token said once, not every round.
    let mut told = false;
    while !stop.load(Ordering::Relaxed) {
        match token() {
            Ok(token) => {
                told = false;
                match connect(&url, &token).await {
                    Ok(ws) => session_loop(ws, &stop).await,
                    Err(e) => {
                        idn_open_protocol::log::log(&format!("helper: connecting to the Node: {e}"))
                    }
                }
            }
            Err(e) if !told => {
                told = true;
                idn_open_protocol::log::log(&format!("helper: the worker's token: {e}"));
            }
            Err(_) => {}
        }
        if stop.load(Ordering::Relaxed) {
            break;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn connect(url: &str, token: &str) -> io::Result<Ws> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut req = url.into_client_request().map_err(idn_common::err::other)?;
    req.headers_mut().insert(
        "authorization",
        format!("Bearer {token}")
            .parse()
            .map_err(|_| io::Error::other("bad token"))?,
    );
    let (ws, _) = tokio_tungstenite::connect_async(req)
        .await
        .map_err(idn_common::err::other)?;
    Ok(ws)
}

/// Bytes of pictures the helper's captures may have waiting to go to the Node: past
/// this a capture waits for room, as the Node's own capture waits on its channel (
/// a slow socket grew the queue without end). One picture always goes.
const PICTURES_QUEUED: usize = 16 << 20;
/// How often a capture waiting for room looks again.
const ROOM_POLL: Duration = Duration::from_millis(5);
/// How often a connection's loop looks whether the worker is to stop.
const STOP_LOOK: Duration = Duration::from_millis(500);

/// One connection: serves commands until it drops.
async fn session_loop(ws: Ws, stop: &AtomicBool) {
    use futures::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    let (mut sink, mut stream) = ws.split();
    // Pictures and answers from the captures go out through this channel.
    let (out, mut out_rx) = mpsc::unbounded_channel::<Message>();
    let queued = Arc::new(AtomicUsize::new(0));
    let mut desk = Desk {
        captures: HashMap::new(),
        injector: Arc::new(Mutex::new(input::injector())),
        held: HashMap::new(),
        chat: None,
        asks: HashMap::new(),
        notices: HashMap::new(),
        queued: queued.clone(),
    };
    // Sent by a task of its own, in order: the commands (a stop, input) are handled while
    // a picture waits on a slow socket, not after it. It ends when the
    // socket fails.
    let mut sending = tokio::spawn(async move {
        while let Some(m) = out_rx.recv().await {
            let n = match &m {
                Message::Binary(b) => b.len(),
                _ => 0,
            };
            let sent = sink.send(m).await;
            queued.fetch_sub(n, Ordering::Relaxed);
            if sent.is_err() {
                break;
            }
        }
    });
    let mut sending_ended = false;
    loop {
        tokio::select! {
            _ = &mut sending => {
                sending_ended = true;
                break;
            }
            msg = stream.next() => match msg {
                Some(Ok(Message::Text(t))) => handle_command(&t, &mut desk, &out),
                Some(Ok(Message::Close(_))) | None => break,
                Some(Ok(_)) => {}
                Some(Err(_)) => break,
            },
            // (The stop looked at now and then: the pictures sent no longer wake this.)
            _ = tokio::time::sleep(STOP_LOOK) => {}
        }
        if stop.load(Ordering::Relaxed) {
            break;
        }
    }
    // (Its half of the socket let go before the next connection is made.)
    if !sending_ended {
        sending.abort();
        let _ = sending.await;
    }
    for (_, c) in desk.captures.drain() {
        c.stop();
    }
    // (The Node gone: its questions and notices taken off the screen.)
    for (_, q) in desk.asks.drain() {
        q.close();
    }
    desk.notices.clear();
    // (The Node gone: everything held let go.)
    let mut inj = desk.injector.lock_ok();
    for (_, mut h) in desk.held.drain() {
        for e in h.release() {
            let _ = inj.inject(&e);
        }
    }
}

/// What the helper has going on the desktop for one connection to the Node.
struct Desk {
    captures: HashMap<String, Capture>,
    injector: Arc<Mutex<Box<dyn input::Injector>>>,
    /// What each session's viewers hold down, let go of when it stops.
    held: HashMap<String, input::Held>,
    /// The chat window, opened on the first message. Replies go back as `chatreply`.
    chat: Option<crate::link::chat::ChatWindow>,
    /// The questions on the screen now, by session.
    asks: HashMap<String, idn_input::ask::Question>,
    /// The sessions' notices on the screen now (§N.48.3), by session.
    notices: HashMap<String, crate::link::notice::Banner>,
    /// Bytes of pictures in the out channel, not yet sent ([`PICTURES_QUEUED`]).
    queued: Arc<AtomicUsize>,
}

/// A running capture on the helper: a thread encoding, feeding the out channel.
struct Capture {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Capture {
    fn runs(&self) -> bool {
        self.thread.as_ref().is_some_and(|t| !t.is_finished())
    }

    fn stop(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            // (It may be in the middle of a picture: waited for with the runtime told,
            // so its other tasks, the sending among them, go on meanwhile.)
            blocking(|| {
                let _ = t.join();
            });
        }
    }
}

/// `f` on this thread, a multi-threaded runtime told first that it may block.
fn blocking<T>(f: impl FnOnce() -> T) -> T {
    use tokio::runtime::{Handle, RuntimeFlavor};
    match Handle::try_current() {
        Ok(h) if h.runtime_flavor() == RuntimeFlavor::MultiThread => tokio::task::block_in_place(f),
        _ => f(),
    }
}

fn handle_command(
    text: &str,
    desk: &mut Desk,
    out: &mpsc::UnboundedSender<tokio_tungstenite::tungstenite::Message>,
) {
    let Desk {
        captures,
        injector,
        held,
        chat,
        asks,
        notices,
        queued,
    } = desk;
    let Ok(v) = serde_json::from_str::<serde_json::Value>(text) else {
        return;
    };
    let op = v.get("op").and_then(|o| o.as_str()).unwrap_or("");
    let session = v
        .get("session")
        .and_then(|s| s.as_str())
        .unwrap_or("")
        .to_owned();
    match op {
        "ask" => {
            asks.retain(|_, q| q.open());
            // (No input is taken while it is asked: what viewers hold down is let go.)
            for (_, mut h) in held.drain() {
                let mut inj = injector.lock_ok();
                for e in h.release() {
                    let _ = inj.inject(&e);
                }
            }
            let user = v.get("user").and_then(|u| u.as_str()).unwrap_or("someone");
            let control = v.get("control").and_then(|c| c.as_bool()).unwrap_or(false);
            let seconds = v.get("seconds").and_then(|s| s.as_u64()).unwrap_or(60);
            let out = out.clone();
            let sid = session.clone();
            let q = idn_input::ask::Question::ask(
                idn_input::ask::remote_text(user, control),
                Duration::from_secs(seconds),
                move |allow, why| {
                    let _ = out.send(tungstenite_text(serde_json::json!({
                        "op": "answer", "session": sid, "allow": allow, "why": why,
                    })));
                },
            );
            asks.insert(session, q);
        }
        "ask_end" => {
            if let Some(q) = asks.remove(&session) {
                q.close();
            }
        }
        "start" => {
            // (One that ended by itself isn't running: asked for again, it starts again.)
            if captures.get(&session).is_some_and(Capture::runs) {
                return;
            }
            let params = ScreenParams {
                monitor: v.get("monitor").and_then(|m| m.as_u64()).map(|m| m as u32),
                fps: v
                    .get("fps")
                    .and_then(|f| f.as_u64())
                    .unwrap_or(15)
                    .clamp(1, 60) as u32,
                bitrate: v
                    .get("bitrate")
                    .and_then(|b| b.as_u64())
                    .unwrap_or(4_000_000),
                pointer: v.get("pointer").and_then(|p| p.as_bool()).unwrap_or(true),
            };
            // The session's notice, while it lasts (§N.48.3).
            if v.get("notify").and_then(|n| n.as_bool()).unwrap_or(false) {
                let user = v.get("user").and_then(|u| u.as_str()).unwrap_or("someone");
                let control = v.get("control").and_then(|c| c.as_bool()).unwrap_or(false);
                notices.insert(
                    session.clone(),
                    crate::link::notice::Banner::show(user, control),
                );
            }
            let c = start_capture(session.clone(), params, out.clone(), queued.clone());
            captures.insert(session, c);
        }
        "stop" => {
            if let Some(c) = captures.remove(&session) {
                c.stop();
            }
            notices.remove(&session);
            if let Some(mut h) = held.remove(&session) {
                let mut inj = injector.lock_ok();
                for e in h.release() {
                    let _ = inj.inject(&e);
                }
            }
        }
        "input" => {
            let mut clip = None;
            if let Some(events) = v.get("events").and_then(|e| e.as_array()) {
                let mut inj = injector.lock_ok();
                let h = held.entry(session.clone()).or_default();
                for e in events {
                    if let Ok(ev) = serde_json::from_value::<Event>(e.clone()) {
                        match inj.inject(&ev) {
                            Ok(Some(text)) => {
                                h.note(&ev);
                                clip = Some(text);
                            }
                            Ok(None) => h.note(&ev),
                            Err(_) => {}
                        }
                    }
                }
            }
            if let Some(text) = clip {
                let _ = out.send(tungstenite_text(serde_json::json!({
                    "op": "clipboard", "session": session, "text": text,
                })));
            }
        }
        "chat" => {
            let from = v.get("from").and_then(|f| f.as_str()).unwrap_or("support");
            let txt = v.get("text").and_then(|t| t.as_str()).unwrap_or("");
            // The popup is opened on the first message; the operator's replies go back as
            // `chatreply`, which the Node relays to the Site Manager.
            let window = chat.get_or_insert_with(|| {
                let out = out.clone();
                crate::link::chat::ChatWindow::open(move |reply| {
                    let _ = out.send(tungstenite_text(serde_json::json!({
                        "op": "chatreply", "text": reply,
                    })));
                })
            });
            window.show(from, txt);
        }
        _ => {}
    }
}

fn tungstenite_text(v: serde_json::Value) -> tokio_tungstenite::tungstenite::Message {
    tokio_tungstenite::tungstenite::Message::Text(v.to_string().into())
}

/// Opens a capture on a thread; sends its size, then each picture as a binary message
/// (`sidlen | session | keyframe | pts_ms | H.264`), counted in `queued` until sent.
fn start_capture(
    session: String,
    params: ScreenParams,
    out: mpsc::UnboundedSender<tokio_tungstenite::tungstenite::Message>,
    queued: Arc<AtomicUsize>,
) -> Capture {
    use tokio_tungstenite::tungstenite::Message;
    let stop = Arc::new(AtomicBool::new(false));
    let cap_stop = stop.clone();
    let ended = tungstenite_text(serde_json::json!({ "op": "ended", "session": session }));
    let not_started = (out.clone(), ended.clone());
    let thread = std::thread::Builder::new()
        .name("idn-desktop-capture".into())
        .spawn(move || {
            let mut cap = screen::open(&params);
            let (w, h) = cap.size();
            let _ = out.send(tungstenite_text(serde_json::json!({
                "op": "size", "session": session, "width": w, "height": h,
            })));
            let sid = session.as_bytes();
            while !cap_stop.load(Ordering::Relaxed) {
                match cap.next() {
                    Ok(pic) => {
                        let mut buf = Vec::with_capacity(10 + sid.len() + pic.data.len());
                        buf.push(sid.len() as u8);
                        buf.extend_from_slice(sid);
                        buf.push(pic.keyframe as u8);
                        buf.extend_from_slice(&pic.pts_ms.to_le_bytes());
                        buf.extend_from_slice(&pic.data);
                        // The socket behind: wait for room ([`PICTURES_QUEUED`]).
                        let n = buf.len();
                        loop {
                            let q = queued.load(Ordering::Relaxed);
                            if q == 0 || q + n <= PICTURES_QUEUED {
                                break;
                            }
                            if cap_stop.load(Ordering::Relaxed) {
                                return;
                            }
                            std::thread::sleep(ROOM_POLL);
                        }
                        queued.fetch_add(n, Ordering::Relaxed);
                        if out.send(Message::Binary(buf.into())).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        idn_open_protocol::log::log(&format!("helper: capture ended: {e}"));
                        // (The Node is told: the viewer's picture stood still for good.)
                        let _ = out.send(ended);
                        return;
                    }
                }
            }
        })
        .map_err(|e| {
            idn_open_protocol::log::log(&format!("helper: no thread for a capture: {e}"));
            let (out, ended) = not_started;
            let _ = out.send(ended);
        })
        .ok();
    Capture { stop, thread }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_capture_start_that_times_out_is_stopped_on_the_helper() {
        let (conn, mut rx) = WorkerConn::for_tests();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let p = CaptureParams {
            monitor: None,
            fps: 15,
            bitrate: 1_000_000,
            pointer: true,
        };
        // No helper answers: the wait runs out whatever its length.
        let e = rt
            .block_on(conn.start_capture_within(
                "s1",
                p,
                &SessionNotice::default(),
                Duration::from_millis(10),
            ))
            .unwrap_err();
        assert!(e.to_string().contains("in time"), "{e}");
        let sent = WorkerConn::sent(&mut rx);
        assert_eq!(
            sent.iter()
                .map(|v| v["op"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["start", "stop"]
        );
        assert_eq!(sent[1]["session"], "s1");
        assert!(conn.sizes.lock_ok().is_empty());
    }

    #[test]
    fn the_worker_reads_its_token_again_each_round() {
        // No token yet (the Node not started): the worker keeps asking for it instead of
        // giving up (about 2 s: one wait between rounds).
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let reads = std::sync::atomic::AtomicUsize::new(0);
        let s = stop.clone();
        rt.block_on(run_worker_with(
            "http://127.0.0.1:9",
            || {
                if reads.fetch_add(1, Ordering::Relaxed) == 1 {
                    s.store(true, Ordering::Relaxed);
                }
                Err(io::Error::from(io::ErrorKind::NotFound))
            },
            stop,
        ));
        assert_eq!(reads.load(Ordering::Relaxed), 2);
    }

    /// The helper's capture waits while its pictures not yet sent fill the room, and goes
    /// on once they are sent (queued without end behind a slow socket).
    /// About half a second of real time.
    #[test]
    fn a_capture_waits_while_its_pictures_fill_the_room() {
        use tokio_tungstenite::tungstenite::Message;
        let (out, mut rx) = mpsc::unbounded_channel::<Message>();
        let queued = Arc::new(AtomicUsize::new(PICTURES_QUEUED));
        let p = ScreenParams {
            monitor: None,
            fps: 30,
            ..Default::default()
        };
        let c = start_capture("s1".into(), p, out, queued.clone());
        std::thread::sleep(Duration::from_millis(300));
        let mut pictures = 0;
        while let Ok(m) = rx.try_recv() {
            pictures += matches!(m, Message::Binary(_)) as usize;
        }
        assert_eq!(pictures, 0, "sent with no room");
        // Sent: room again.
        queued.store(0, Ordering::Relaxed);
        let end = std::time::Instant::now() + Duration::from_secs(5);
        while pictures == 0 {
            assert!(std::time::Instant::now() < end, "never went on");
            std::thread::sleep(Duration::from_millis(20));
            while let Ok(m) = rx.try_recv() {
                pictures += matches!(m, Message::Binary(_)) as usize;
            }
        }
        assert!(queued.load(Ordering::Relaxed) > 0);
        c.stop();
    }
}
