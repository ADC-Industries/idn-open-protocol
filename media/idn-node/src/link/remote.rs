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

mod ask;
mod start;
mod station;
#[cfg(test)]
mod tests;
mod uplink;
mod viewer_input;
mod worker;

pub use station::{ChatMessage, LogStation, Station};
pub use uplink::{REMOTE_UNATTENDED_OPTION, Uplink, picture_record, trust_answer};

use crate::link::client::{Command, LinkClient};
use crate::link::input::{self, Injector};
use crate::link::screen;
use crate::refused::{Code, link_payload};
use idn_common::sync::LockOk as _;
use idn_link::wire;
use idn_open_protocol::trust::{Enrollment, MAX_REMOTE_PAYLOAD, remote_payload_size};
use serde::Deserialize;
use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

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

/// How long a disconnected desktop worker's sessions wait for the next worker (the
/// service launches it after the old one exits, on a desktop switch) before they end.
pub const WORKER_RETURN_WAIT: Duration = Duration::from_secs(15);

/// How long the person at the machine has to allow a screen session (§N.48.3); no answer
/// in that time refuses it.
pub const ASK_WAIT: Duration = idn_input::ask::ASK_WAIT;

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
    frame_tx: Option<Pictures>,
    params: Option<crate::link::worker::CaptureParams>,
}

/// Where a worker session's pictures go (the pump's end), and whether one found no room
/// there: the pictures after it build on it, so none is handed on until a whole one (a
/// keyframe) comes. (They were handed on: the viewer's picture smeared until the next
/// keyframe.)
#[derive(Clone)]
struct Pictures {
    tx: tokio::sync::mpsc::Sender<crate::link::worker::ScreenFrame>,
    lost: Arc<AtomicBool>,
}

impl Pictures {
    fn new(tx: tokio::sync::mpsc::Sender<crate::link::worker::ScreenFrame>) -> Self {
        Self {
            tx,
            lost: Arc::new(AtomicBool::new(false)),
        }
    }

    /// `frame` to the pump, or dropped: the pump behind, or one before it dropped and
    /// this not a keyframe.
    fn hand(&self, frame: crate::link::worker::ScreenFrame) {
        if self.lost.load(Ordering::Relaxed) && !frame.keyframe {
            return;
        }
        self.lost
            .store(self.tx.try_send(frame).is_err(), Ordering::Relaxed);
    }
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

#[derive(Deserialize)]
struct StopBody {
    session: String,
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
