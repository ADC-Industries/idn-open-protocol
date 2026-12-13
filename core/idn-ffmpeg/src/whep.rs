//! Viewing in a web browser (roadmap R.12): any source on the network, watched on a
//! phone, tablet or computer with no app, over WebRTC: a WHEP request (an SDP offer
//! POSTed to `/whep/SOURCE`, the answer back), as WHEP players and OBS's WHEP source make
//! too; `GET /api/v1/state` lists the sources. No page of its own: the watching and the
//! listening pages are the host program's.
//!
//! Each watched source is received once and shared by everyone watching it: its
//! pictures encoded on the GPU as H.264 (no B-frames, a keyframe every 2 s and when a
//! viewer asks), its sound as Opus (48 kHz stereo); NDI|HX H.264 sources go out as they
//! came. A source no one watches for 10 s is let go. The server side is ICE-lite with
//! a host candidate on the interface the viewer reached it by, so it is for the local
//! network (and VPNs), not the internet.
//!
//! **Listening on phones** (G3, idn-node.md §N.19): with [`ViewerConfig::listen`] the page
//! is for an audience instead: the channels named there (each an IDN source: the main mix,
//! an interpreter's, a hearing-assistance mix), sound only — the sources are asked for
//! no pictures, each channel received and encoded once (Opus, 64 kbit/s by default) for
//! everyone listening; its state's `url` is this server's own address as the asker reached
//! it (this machine's network address when asked on the machine itself), for the page to
//! build its link and QR code from — not a page served here.
//!
//! **Pages on another origin**: with no password, `/whep/*`, `/api/v1/state` and
//! `/api/v1/report` answer CORS (the preflight `OPTIONS`, the asking page's `Origin`
//! allowed, `Location` exposed), so a host's page on its own server can watch and listen.
//! With a password: same-origin only (the login is a cookie of this server's).
//!
//! ```no_run
//! # fn run(ff: std::sync::Arc<idn_ffmpeg::Ffmpeg>) -> std::io::Result<()> {
//! let viewer = idn_ffmpeg::whep::Viewer::start(29218, idn_ffmpeg::whep::ViewerConfig::default(), ff)?;
//! // A WHEP player (or a host's page) POSTs its offer to http://THIS-MACHINE:29218/whep/SOURCE
//! # Ok(()) }
//! ```

use crate::Ffmpeg;
use crate::opus_feed::{OpusFeed, source_and_channel};
use idn_common::sync::LockOk as _;
use idn_open_protocol::codec::{Codec, bitrate_for};
use idn_open_protocol::discovery::{Browser, BrowserConfig};
use idn_open_protocol::input::{Input, InputConfig, InputEvent};
use idn_web::{Handler, PasswordGate, Request, Response, serve};
use serde_json::json;
use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use str0m::change::SdpOffer;
use str0m::format::Codec as RtcCodec;
use str0m::media::{MediaKind, MediaTime, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{
    Candidate, Event, IceConnectionState, Input as RtcInput, Output as RtcOutput, Rtc, RtcConfig,
};

/// The default port of the viewing server (WHEP).
pub const DEFAULT_PORT: u16 = idn_common::ports::VIEW;

/// The default port of the listening server (WHEP).
pub const LISTEN_PORT: u16 = idn_common::ports::LISTEN;

/// Viewers at once.
const MAX_SESSIONS: usize = 64;
/// Listeners at once (sound only: a thread and 64 kbit/s each).
const MAX_LISTENERS: usize = 500;
/// The longest a session sleeps with nothing to send and nothing come in before it looks
/// whether it was ended (from its page, or its source let go).
const SESSION_LOOK: Duration = Duration::from_millis(100);
/// The longest the shared socket's reader waits for a datagram before it looks whether
/// the server has stopped.
const READER_LOOK: Duration = Duration::from_millis(250);
/// The viewer's addresses one session is found by on the shared socket, at most (a
/// browser's candidates: a few). A new one past it, from a request signed for the
/// session, takes the place of the one longest without a signed request.
const MAX_PEER_ADDRS: usize = 8;
/// The signed STUN requests one session remembers (their transaction ids), at most: a
/// browser's checks, one every 2.5 to 5 s, for about three to six hours.
const MAX_SEEN_REQUESTS: usize = 4096;
/// Sources watched at once.
const MAX_FEEDS: usize = 16;

/// How the viewing server runs.
#[derive(Clone, Default)]
pub struct ViewerConfig {
    /// A password for the server (`None`: anyone on the network may watch).
    pub password: Option<String>,
    /// 1080p's bit rate, Mbit/s (default 4; scaled by picture area).
    pub mbps_1080p: Option<f64>,
    /// The Discovery Server to list sources from; `None`: mDNS.
    pub discovery_server: Option<String>,
    /// This machine's identity, to receive site-secured sources.
    pub secure: Option<idn_open_protocol::secure::SecureConfig>,
    /// Listening on phones: the channels offered (none: the viewer for every source).
    pub listen: Vec<ListenChannel>,
    /// The title given in the state, for a listening page's heading (default "Listen").
    pub title: Option<String>,
    /// The listening channels' Opus rate, kbit/s (default 64).
    pub listen_kbps: Option<u32>,
}

/// A listening channel: what listeners see, and the IDN source it plays.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListenChannel {
    pub name: String,
    pub source: String,
}

impl ListenChannel {
    /// `Name=SOURCE` or `Name=SOURCE|ch=N` (as `idn listen` and the Node's
    /// `listen.channels` take it: `|ch=N` takes channels N and N+1, from 1).
    pub fn parse(s: &str) -> Option<ListenChannel> {
        let (n, src) = s.split_once('=')?;
        let (name, source) = (n.trim(), src.trim());
        (!name.is_empty() && !source.is_empty()).then(|| ListenChannel {
            name: name.to_owned(),
            source: source.to_owned(),
        })
    }
}

/// One encoded piece of a source, shared by its viewers.
#[derive(Clone)]
enum Media {
    Video {
        data: Arc<[u8]>,
        t: MediaTime,
        wall: Instant,
    },
    Audio {
        data: Arc<[u8]>,
        t: MediaTime,
        wall: Instant,
    },
}

/// What wakes a session: a piece of its source to send, or what the shared socket
/// received for it.
enum Wake {
    Media(Media),
    /// A datagram from the viewer: from where, its bytes.
    Datagram {
        source: std::net::SocketAddr,
        data: Vec<u8>,
    },
    /// The socket failed (the session ends with this error).
    Failed(io::Error),
}

/// The viewers' and listeners' one UDP socket on a local address, the media port they all
/// share (each session had a port of its own, and 500 listeners took all 200 of the
/// machine's: bug run 2026-12). What it receives goes to the session it is for
/// ([`Routes`]); each session sends from it.
struct SharedUdp {
    socket: UdpSocket,
    routes: Mutex<Routes>,
    /// Its reader ended on an error: the next session makes a new socket.
    failed: AtomicBool,
}

/// Where the shared socket's datagrams go: a STUN request (a session's first datagram,
/// and its consent checks after) signed with a session's ICE password to the session whose
/// ICE ufrag its username starts with, noting the address it came from; anything else to
/// the session of its address.
#[derive(Default)]
struct Routes {
    /// By the session's ICE ufrag (its answer's).
    sessions: HashMap<String, Route>,
    /// The viewers' addresses: the ufrag of each one's session.
    by_peer: HashMap<SocketAddr, String>,
}

/// A session on the shared socket: its queue, the key its viewer's STUN requests are
/// signed with, the viewer's addresses seen, and its signed requests seen (the first 8
/// bytes of their transaction ids, the newest [`MAX_SEEN_REQUESTS`]).
struct Route {
    tx: SyncSender<Wake>,
    key: ring::hmac::Key,
    peers: Vec<SocketAddr>,
    seen: std::collections::VecDeque<u64>,
}

impl Routes {
    /// A session with ICE ufrag `ufrag` and ICE password `pwd` (its answer's); `false` if
    /// one has the ufrag already.
    fn add(&mut self, ufrag: &str, pwd: &str, tx: SyncSender<Wake>) -> bool {
        if self.sessions.contains_key(ufrag) {
            return false;
        }
        let r = Route {
            tx,
            key: ring::hmac::Key::new(ring::hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, pwd.as_bytes()),
            peers: Vec::new(),
            seen: Default::default(),
        };
        self.sessions.insert(ufrag.to_owned(), r);
        true
    }

    /// The session `ufrag` ended: nothing goes to it any more.
    fn remove(&mut self, ufrag: &str) {
        let Some(r) = self.sessions.remove(ufrag) else {
            return;
        };
        for p in r.peers {
            if self.by_peer.get(&p).is_some_and(|u| u == ufrag) {
                self.by_peer.remove(&p);
            }
        }
    }

    /// The queue of the session that `data`, from `source`, is for (`None`: none's).
    fn session_for(&mut self, source: SocketAddr, data: &[u8]) -> Option<SyncSender<Wake>> {
        let Some(ufrag) = stun_request_ufrag(data) else {
            let u = self.by_peer.get(&source)?;
            return self.sessions.get(u).map(|r| r.tx.clone());
        };
        let r = self.sessions.get_mut(ufrag)?;
        // The ufrag travels in clear: only a request signed with the session's password
        // adds or moves an address (bug run 2026-12: anyone on the network filled a
        // session's addresses or took a viewer's). One that isn't goes nowhere (str0m
        // would refuse it too).
        if !stun_signed(data, &r.key) {
            return None;
        }
        // A request seen before, from an address not the session's: one captured and sent
        // again from elsewhere (bug run 2026-12: it filled a session's addresses or took
        // another session's). Each check has a new transaction id and a retransmission
        // comes from where the first did, so a viewer's own new address is never refused.
        // (`stun_request_ufrag` saw the 20-byte header: the id is bytes 8 to 20.)
        let id = u64::from_be_bytes(data[8..16].try_into().unwrap_or_default());
        let known = r.peers.contains(&source);
        if r.seen.contains(&id) {
            if !known {
                return None;
            }
        } else {
            if r.seen.len() >= MAX_SEEN_REQUESTS {
                r.seen.pop_front();
            }
            r.seen.push_back(id);
        }
        let tx = r.tx.clone();
        if known {
            // Signed again from it: the newest, the last to be forgotten.
            if let Some(i) = r.peers.iter().position(|p| *p == source) {
                let p = r.peers.remove(i);
                r.peers.push(p);
            }
        } else {
            // A full list forgets its oldest address (the one longest without a signed
            // request), not the new one: a viewer whose address kept changing (a phone
            // between networks) was no longer routed at its ninth.
            if r.peers.len() >= MAX_PEER_ADDRS {
                let oldest = r.peers.remove(0);
                if self.by_peer.get(&oldest).is_some_and(|u| u == ufrag) {
                    self.by_peer.remove(&oldest);
                }
            }
            r.peers.push(source);
            // The address was another session's (a port used again): that one's no more.
            if let Some(old) = self.by_peer.insert(source, ufrag.to_owned())
                && old != ufrag
                && let Some(o) = self.sessions.get_mut(&old)
            {
                o.peers.retain(|p| *p != source);
            }
        }
        Some(tx)
    }
}

/// The ICE ufrag a STUN binding request is for: its USERNAME's first part (the receiver's
/// ufrag, a colon, the sender's; RFC 8445 §7.2.2). `None` for any other datagram.
fn stun_request_ufrag(d: &[u8]) -> Option<&str> {
    // The header: its type (a binding request: 1), length, magic cookie, transaction id.
    if d.len() < 20 || d[0..2] != [0, 1] || d[4..8] != [0x21, 0x12, 0xa4, 0x42] {
        return None;
    }
    let len = u16::from_be_bytes([d[2], d[3]]) as usize;
    let mut a = d.get(20..20 + len)?;
    // Attributes: type, length, the value padded to 4 bytes.
    while a.len() >= 4 {
        let t = u16::from_be_bytes([a[0], a[1]]);
        let n = u16::from_be_bytes([a[2], a[3]]) as usize;
        let v = a.get(4..4 + n)?;
        if t == STUN_USERNAME {
            let user = std::str::from_utf8(v).ok()?;
            return user.split_once(':').map(|(ours, _)| ours);
        }
        a = a.get((4 + n).next_multiple_of(4)..)?;
    }
    None
}

/// STUN's USERNAME attribute.
const STUN_USERNAME: u16 = 0x0006;
/// STUN's MESSAGE-INTEGRITY attribute (an HMAC-SHA1, 20 bytes).
const STUN_MESSAGE_INTEGRITY: u16 = 0x0008;

/// Whether STUN request `d` carries a MESSAGE-INTEGRITY made with `key` (the session's ICE
/// password: short-term credentials, RFC 8489 §9.1), with its USERNAME before it (signed).
/// The HMAC covers the message up to that attribute, the header's length set as if the
/// attribute ended the message (a FINGERPRINT may follow it; RFC 8489 §14.5); compared
/// in constant time.
fn stun_signed(d: &[u8], key: &ring::hmac::Key) -> bool {
    if d.len() < 20 {
        return false;
    }
    let len = u16::from_be_bytes([d[2], d[3]]) as usize;
    let Some(mut a) = d.get(20..20 + len) else {
        return false;
    };
    // Where attribute `a` starts in `d`; a USERNAME seen.
    let (mut at, mut user) = (20, false);
    while a.len() >= 4 {
        let t = u16::from_be_bytes([a[0], a[1]]);
        let n = u16::from_be_bytes([a[2], a[3]]) as usize;
        let Some(v) = a.get(4..4 + n) else {
            return false;
        };
        if t == STUN_USERNAME {
            user = true;
        } else if t == STUN_MESSAGE_INTEGRITY {
            if !user || n != 20 {
                return false;
            }
            let mut signed = d[..at].to_vec();
            signed[2..4].copy_from_slice(&((at - 20 + 24) as u16).to_be_bytes());
            return ring::hmac::verify(key, &signed, v).is_ok();
        }
        let step = (4 + n).next_multiple_of(4);
        let Some(rest) = a.get(step..) else {
            return false;
        };
        (a, at) = (rest, at + step);
    }
    false
}

/// An SDP's ICE ufrag (its first `a=ice-ufrag:`).
fn sdp_ufrag(sdp: &str) -> Option<&str> {
    sdp.lines()
        .find_map(|l| l.trim_end().strip_prefix("a=ice-ufrag:"))
        .filter(|u| !u.is_empty())
}

/// An SDP's ICE password (its first `a=ice-pwd:`).
fn sdp_pwd(sdp: &str) -> Option<&str> {
    sdp.lines()
        .find_map(|l| l.trim_end().strip_prefix("a=ice-pwd:"))
        .filter(|p| !p.is_empty())
}

/// The shared socket on `ip` (made, with its reader, for the first session there): on the
/// same port as the one on another of the machine's addresses where that is free, else
/// the next free media port (idn-ports.md P.4).
fn shared_udp(
    all: &Mutex<HashMap<IpAddr, Arc<SharedUdp>>>,
    stop: &Arc<AtomicBool>,
    ip: IpAddr,
) -> io::Result<Arc<SharedUdp>> {
    let mut all = all.lock_ok();
    if let Some(u) = all.get(&ip).filter(|u| !u.failed.load(Ordering::Relaxed)) {
        return Ok(u.clone());
    }
    let port = all
        .values()
        .find_map(|u| u.socket.local_addr().ok())
        .map(|a| a.port());
    let socket = match port.and_then(|p| UdpSocket::bind((ip, p)).ok()) {
        Some(s) => s,
        None => idn_common::ports::media_udp(ip)?,
    };
    socket.set_read_timeout(Some(READER_LOOK))?;
    let udp = Arc::new(SharedUdp {
        socket,
        routes: Mutex::default(),
        failed: AtomicBool::new(false),
    });
    let (u, stop) = (udp.clone(), stop.clone());
    std::thread::Builder::new()
        .name("idn-whep-read".into())
        .spawn(move || read_shared(&u, &stop))?;
    all.insert(ip, udp.clone());
    Ok(udp)
}

/// A shared socket's reader: each datagram into its session's queue, dropped when that
/// queue is full (waiting, one slow session held up every other's), until the server
/// stops (looked at every [`READER_LOOK`]). A socket error ends every session on it.
fn read_shared(udp: &SharedUdp, stop: &AtomicBool) {
    let mut buf = vec![0u8; 2000];
    while !stop.load(Ordering::Relaxed) {
        match udp.socket.recv_from(&mut buf) {
            Ok((n, source)) => {
                let tx = udp.routes.lock_ok().session_for(source, &buf[..n]);
                if let Some(tx) = tx {
                    let data = buf[..n].to_vec();
                    let _ = tx.try_send(Wake::Datagram { source, data });
                }
            }
            // A timeout (to look at `stop`), or one viewer's port gone (Windows tells of an
            // earlier send's ICMP at the next read): nothing for the others.
            Err(x)
                if matches!(
                    x.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::ConnectionRefused
                ) => {}
            Err(x) => {
                log(&format!("the WebRTC socket failed: {x}"));
                udp.failed.store(true, Ordering::Relaxed);
                for r in udp.routes.lock_ok().sessions.values() {
                    let _ = r.tx.try_send(Wake::Failed(io::Error::new(x.kind(), x.to_string())));
                }
                return;
            }
        }
    }
}

/// A source being watched: received once, encoded once, fanned out.
struct Feed {
    viewers: Mutex<Vec<SyncSender<Wake>>>,
    keyframe: AtomicBool,
    stop: AtomicBool,
    last_viewer: Mutex<Instant>,
}

/// The browser-viewing server.
pub struct Viewer {
    port: u16,
    stop: Arc<AtomicBool>,
    state: Arc<State>,
}

struct State {
    cfg: ViewerConfig,
    ff: Arc<Ffmpeg>,
    feeds: Mutex<HashMap<String, Arc<Feed>>>,
    sessions: Mutex<HashMap<String, Arc<AtomicBool>>>,
    browser: Option<Arc<Browser>>,
    gate: Option<PasswordGate>,
    /// Listeners dropped (their connection lost, not left; idn-node.md §N.41): numbered,
    /// the newest 200, and the count per channel.
    drops: Mutex<Drops>,
    /// Set when the server stops (the shared sockets' readers end).
    stop: Arc<AtomicBool>,
    /// The sessions' shared UDP sockets, one per local address they are reached by.
    udp: Mutex<HashMap<IpAddr, Arc<SharedUdp>>>,
}

/// Listeners dropped: the last number given, the newest ones, and counts per channel.
#[derive(Default)]
struct Drops {
    seq: u64,
    recent: std::collections::VecDeque<(u64, ListenerDrop)>,
    per_channel: HashMap<String, u64>,
}

/// A listener dropped (its phone's connection lost, not a listener leaving): for the
/// typed event `listener_dropped` (idn-node.md §N.41).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListenerDrop {
    /// The channel's name (as listeners see it).
    pub channel: String,
    /// The listener's address.
    pub peer: IpAddr,
    /// Why: the connection's error, or `disconnected`.
    pub why: String,
}

fn log(m: &str) {
    idn_open_protocol::log::log(&format!("view: {m}"));
}

impl Viewer {
    /// Serves WHEP and the state on TCP `port` (0: any), all interfaces.
    pub fn start(port: u16, cfg: ViewerConfig, ff: Arc<Ffmpeg>) -> io::Result<Viewer> {
        install_crypto();
        let listener = std::net::TcpListener::bind(("0.0.0.0", port))?;
        let port = listener.local_addr()?.port();
        let gate = cfg
            .password
            .as_deref()
            .filter(|p| !p.is_empty())
            .map(|p| {
                PasswordGate::new(
                    p,
                    Duration::from_secs(12 * 3600),
                    idn_web::guard::VIEW.session(),
                    idn_web::guard::VIEW.header,
                )
            })
            .transpose()?;
        let browser = idn_open_protocol::discovery::shared(BrowserConfig {
            interface: None,
            discovery_server: cfg.discovery_server.clone(),
        })
        .ok();
        let stop = Arc::new(AtomicBool::new(false));
        let state = Arc::new(State {
            cfg,
            ff,
            feeds: Default::default(),
            sessions: Default::default(),
            browser,
            gate,
            drops: Mutex::default(),
            stop: stop.clone(),
            udp: Mutex::default(),
        });
        let st = state.clone();
        let handler: Handler = Arc::new(move |r| handle(&st, r));
        serve(listener, None, handler, stop.clone())?;
        // Sources no one watches any more are let go.
        {
            let (st, stop) = (state.clone(), stop.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_secs(2));
                    st.feeds.lock_ok().retain(|name, f| {
                        f.viewers.lock_ok().retain(|v| {
                            !matches!(
                                v.try_send(Wake::Media(Media::Audio {
                                    data: Arc::from(&[][..]),
                                    t: MediaTime::ZERO,
                                    wall: Instant::now()
                                })),
                                Err(TrySendError::Disconnected(_))
                            )
                        });
                        let idle = f.viewers.lock_ok().is_empty()
                            && f.last_viewer.lock_ok().elapsed() > Duration::from_secs(10);
                        if idle {
                            f.stop.store(true, Ordering::Relaxed);
                            log(&format!("{name}: no one watching; let go"));
                        }
                        !idle
                    });
                }
            });
        }
        Ok(Viewer { port, stop, state })
    }

    /// The TCP port the page is on.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Listeners dropped after place `seq` (oldest first), and the place now (§N.41).
    pub fn drops_since(&self, seq: u64) -> (Vec<ListenerDrop>, u64) {
        let d = self.state.drops.lock_ok();
        (
            d.recent
                .iter()
                .filter(|(s, _)| *s > seq)
                .map(|(_, x)| x.clone())
                .collect(),
            d.seq,
        )
    }

    /// The sources being watched and their viewers.
    pub fn watching(&self) -> Vec<(String, usize)> {
        self.state
            .feeds
            .lock_ok()
            .iter()
            .map(|(n, f)| (n.clone(), f.viewers.lock_ok().len()))
            .collect()
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for f in self.state.feeds.lock_ok().values() {
            f.stop.store(true, Ordering::Relaxed);
        }
        for s in self.state.sessions.lock_ok().values() {
            s.store(true, Ordering::Relaxed);
        }
    }
}

fn install_crypto() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| str0m::crypto::from_feature_flags().install_process_default());
}

/// A path segment as the page encoded it (`encodeURIComponent`): `%XX` escapes only, a
/// `+` stays a plus (a path, not a form; the page writes a space as `%20` and a plus as
/// `%2B`). `None` for a bad escape or bytes that aren't UTF-8 (consistency round
/// 2026-12-02: the shared decoder; a bad escape was kept as typed).
fn percent_decode(s: &str) -> Option<String> {
    idn_common::text::percent_decode(s, false)
}

/// The paths a page on another origin (a host's watching and listening pages) uses: the
/// state, a WHEP offer, ending its session and its playback report.
fn cross_origin_path(path: &str) -> bool {
    path == "/api/v1/state" || path == "/api/v1/report" || path.starts_with("/whep/")
}

/// CORS for a page on another origin (bug run O): with no password the server is open to
/// anyone on the network anyway, so the asking page's origin is allowed (its `Origin`
/// echoed; the preflight `OPTIONS` answered). With a password the login's cookie is the
/// gate: same-origin only (no CORS), the page served from this server's address.
fn with_cors(resp: Response, origin: &str) -> Response {
    resp.with("Access-Control-Allow-Origin", origin)
        .with("Access-Control-Allow-Methods", "GET, POST, DELETE, OPTIONS")
        .with("Access-Control-Allow-Headers", "Content-Type")
        .with("Access-Control-Expose-Headers", "Location")
        .with("Access-Control-Max-Age", "600")
        .with("Vary", "Origin")
}

fn handle(st: &Arc<State>, r: Request) -> Response {
    let origin = (st.gate.is_none() && cross_origin_path(&r.path))
        .then(|| r.header("origin").map(str::to_owned))
        .flatten();
    if r.method == "OPTIONS" && origin.is_some() && idn_web::lan_host_ok(r.header("host")) {
        return with_cors(
            Response::new("204 No Content", "text/plain", ""),
            origin.as_deref().unwrap_or(""),
        );
    }
    let resp = handle_request(st, r);
    match origin {
        Some(o) => with_cors(resp, &o),
        None => resp,
    }
}

fn handle_request(st: &Arc<State>, r: Request) -> Response {
    let err = Response::json_err;
    // Open without a password: only to names of this machine (DNS rebinding).
    if st.gate.is_none() && !idn_web::lan_host_ok(r.header("host")) {
        return err(
            "421 Misdirected Request",
            "this page answers to this machine's address or name; add the name to IDN_VIEW_HOSTS, or set a password",
        );
    }
    if let Some(g) = &st.gate {
        if let Some(resp) = g.handle(&r, &log) {
            return resp;
        }
        let page = r.method == "GET" && matches!(r.path.as_str(), "/" | "/api/v1/state");
        if !page && !g.allowed(&r) {
            return err("401 Unauthorized", "log in first");
        }
    }
    if !st.cfg.listen.is_empty()
        && let Some(resp) = handle_listen(st, &r)
    {
        return resp;
    }
    match (r.method.as_str(), r.path.as_str()) {
        // No page of its own (the watching page is the host program's): what this is.
        ("GET", "/") => Response::json(
            json!({"service": "IDN view (WHEP)", "state": "/api/v1/state", "whep": "/whep/SOURCE"})
                .to_string(),
        ),
        ("GET", "/api/v1/state") if st.gate.as_ref().is_some_and(|g| !g.allowed(&r)) => {
            // Locked: nothing about the sources until the login.
            Response::json(json!({ "sources": [], "watching": {}, "locked": true }).to_string())
                .with("Cache-Control", "no-store")
        }
        ("GET", "/api/v1/state") => {
            let mut names: Vec<String> = st
                .browser
                .as_ref()
                .map(|b| b.sources().into_iter().map(|s| s.name).collect())
                .unwrap_or_default();
            names.sort();
            let watching: HashMap<String, usize> = st
                .feeds
                .lock_ok()
                .iter()
                .map(|(n, f)| (n.clone(), f.viewers.lock_ok().len()))
                .collect();
            Response::json(
                json!({
                    "sources": names,
                    "watching": watching,
                    "locked": false,
                })
                .to_string(),
            )
            .with("Cache-Control", "no-store")
        }
        ("POST", p) if p.starts_with("/whep/") && !p.starts_with("/whep/session/") => {
            // (No control characters: a `%0A` in the name wrote lines of the caller's
            // choosing into the log; bug run 4.)
            let Some(source) = percent_decode(&p["/whep/".len()..]) else {
                return err("400 Bad Request", "the source's name is badly encoded");
            };
            let source: String = source.chars().filter(|c| !c.is_control()).collect();
            let Ok(sdp) = std::str::from_utf8(&r.body) else {
                return err("400 Bad Request", "the offer isn't text");
            };
            match start_session(st, &source, sdp, r.peer) {
                Ok((id, answer)) => Response::new("201 Created", "application/sdp", answer)
                    .with("Location", &format!("/whep/session/{id}")),
                Err(e) => err("400 Bad Request", &e.to_string()),
            }
        }
        // A viewer's playback, for the log.
        ("POST", "/api/v1/report") => {
            if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&r.body) {
                let n = |k: &str| v[k].as_f64().unwrap_or(0.0);
                log(&format!(
                    "{}: {:.0} pictures/s ({}x{}), {} decoded, {} video packets lost, {} freezes; sound {} packets, {} lost",
                    r.peer,
                    n("fps"),
                    n("width"),
                    n("height"),
                    n("frames"),
                    n("video_lost"),
                    n("freezes"),
                    n("audio_packets"),
                    n("audio_lost")
                ));
            }
            Response::json("{}")
        }
        ("DELETE", p) if p.starts_with("/whep/session/") => {
            if let Some(s) = st.sessions.lock_ok().remove(&p["/whep/session/".len()..]) {
                s.store(true, Ordering::Relaxed);
            }
            Response::new("200 OK", "application/json", "{}")
        }
        _ => err("404 Not Found", "no such page"),
    }
}

/// The listening page's own requests (§N.19); `None`: the viewer's (reports, ending a
/// session).
fn handle_listen(st: &Arc<State>, r: &Request) -> Option<Response> {
    let title = st.cfg.title.clone().unwrap_or_else(|| "Listen".into());
    Some(match (r.method.as_str(), r.path.as_str()) {
        // No page of its own (the listening page is the host program's): what this is.
        ("GET", "/") => Response::json(
            json!({"service": "IDN listening (WHEP)", "title": title, "state": "/api/v1/state", "whep": "/whep/CHANNEL"})
                .to_string(),
        ),
        ("GET", "/api/v1/state") => {
            let feeds = st.feeds.lock_ok();
            let channels: Vec<serde_json::Value> = st
                .cfg
                .listen
                .iter()
                .map(|c| {
                    let n = feeds
                        .get(&c.source)
                        .filter(|f| !f.stop.load(Ordering::Relaxed))
                        .map_or(0, |f| f.viewers.lock_ok().len());
                    // Listeners dropped (their connection lost) since the start (§N.41).
                    let dropped = st.drops.lock_ok().per_channel.get(&c.name).copied().unwrap_or(0);
                    json!({"name": c.name, "listening": n, "dropped": dropped})
                })
                .collect();
            let locked = st.gate.as_ref().is_some_and(|g| !g.allowed(r));
            Response::json(
                json!({"title": title, "channels": if locked { Vec::new() } else { channels }, "locked": locked, "url": page_url(r)}).to_string(),
            )
            .with("Cache-Control", "no-store")
        }
        // Only the channels: an audience's page doesn't open other sources.
        ("POST", p) if p.starts_with("/whep/") && !p.starts_with("/whep/session/") => {
            // A badly encoded name names no channel.
            let name = percent_decode(&p["/whep/".len()..]);
            let Some(c) = st
                .cfg
                .listen
                .iter()
                .find(|c| name.as_deref() == Some(c.name.as_str()))
            else {
                return Some(Response::json_err("404 Not Found", "no such channel"));
            };
            let Ok(sdp) = std::str::from_utf8(&r.body) else {
                return Some(Response::json_err("400 Bad Request", "the offer isn't text"));
            };
            match start_session(st, &c.source.clone(), sdp, r.peer) {
                Ok((id, answer)) => Response::new("201 Created", "application/sdp", answer)
                    .with("Location", &format!("/whep/session/{id}")),
                Err(e) => Response::json_err("503 Service Unavailable", &e.to_string()),
            }
        }
        _ => return None,
    })
}

/// The state's `url`: this server's address as the asker reached it — this machine's
/// network address when that was this machine itself (a QR code with 127.0.0.1 takes a
/// phone nowhere). Not a page here (the listening page is the host's): the base its link
/// and QR code are built from.
fn page_url(r: &Request) -> String {
    let (name, port) = idn_web::split_host(r.header("host").unwrap_or(""));
    let name = if name.is_empty() || idn_web::is_loopback_name(name) {
        idn_common::net::outgoing_ip()
            .map_or_else(idn_open_protocol::discovery::hostname, |a| a.to_string())
    } else {
        name.to_owned()
    };
    // An IPv6 address goes in brackets in an address.
    let name = if name.parse::<std::net::Ipv6Addr>().is_ok() {
        format!("[{name}]")
    } else {
        name
    };
    match port {
        Some(p) if p != 80 => format!("http://{name}:{p}/"),
        _ => format!("http://{name}/"),
    }
}

/// A viewer for `source`: the SDP answer, its session running on a thread.
fn start_session(
    st: &Arc<State>,
    source: &str,
    offer: &str,
    peer: IpAddr,
) -> io::Result<(String, String)> {
    // Each viewer is a thread, each source watched a receiver and an encoder: only so
    // many, whoever asks (without a password, anyone on the network).
    let listening = !st.cfg.listen.is_empty();
    let most = if listening {
        MAX_LISTENERS
    } else {
        MAX_SESSIONS
    };
    // Unguessable: the id is all it takes to end a viewer's session.
    let id = idn_open_protocol::random::token_hex(16);
    let stop = Arc::new(AtomicBool::new(false));
    if !take_place(&st.sessions, most, &id, &stop) {
        return Err(io::Error::other(if listening {
            "too many listeners"
        } else {
            "too many viewers"
        }));
    }
    // Given back if the session doesn't start.
    let mut place = Place {
        st,
        id: Some(id.clone()),
    };
    {
        let feeds = st.feeds.lock_ok();
        let live = feeds
            .values()
            .filter(|f| !f.stop.load(Ordering::Relaxed))
            .count();
        if !feeds.contains_key(source) && live >= MAX_FEEDS {
            return Err(io::Error::other("too many sources watched at once"));
        }
    }
    let offer =
        SdpOffer::from_sdp_string(offer).map_err(|e| io::Error::other(format!("offer: {e}")))?;
    let mut rtc = RtcConfig::new()
        .set_ice_lite(true)
        .clear_codecs()
        .enable_h264(!listening)
        .enable_opus(true, false)
        .build(Instant::now());
    let mut ip = idn_common::net::local_addr_towards(peer)
        .ok_or_else(|| io::Error::other("no address of this machine's toward the viewer"))?;
    if ip.is_loopback() {
        // Firefox won't use 127.0.0.1 for WebRTC: the machine's own address instead.
        ip = idn_common::net::outgoing_ip().unwrap_or(ip);
    }
    // One of IDN's media ports (a firewall rule names the range; the system's pick was
    // outside it, and phones got the page but no sound or picture; F1-3), the same one
    // for every session ([`SharedUdp`]).
    let udp = shared_udp(&st.udp, &st.stop, ip)?;
    let local = udp.socket.local_addr()?;
    rtc.add_local_candidate(
        Candidate::host(local, "udp").map_err(|e| io::Error::other(e.to_string()))?,
    );
    let answer = rtc
        .sdp_api()
        .accept_offer(offer)
        .map_err(|e| io::Error::other(format!("offer: {e}")))?
        .to_sdp_string();
    let ufrag = sdp_ufrag(&answer)
        .ok_or_else(|| io::Error::other("an answer without its ICE ufrag"))?
        .to_owned();
    // The viewer's STUN requests are signed with it (checked before they route).
    let pwd = sdp_pwd(&answer)
        .ok_or_else(|| io::Error::other("an answer without its ICE password"))?;
    // One queue for the session: its source's packets, and (from the shared socket's
    // reader) what the viewer sends.
    let (tx, rx) = sync_channel::<Wake>(256);
    if !udp.routes.lock_ok().add(&ufrag, pwd, tx.clone()) {
        return Err(io::Error::other("a session with the same ICE ufrag runs"));
    }
    // Off the shared socket when the session ends, however it ends.
    let on_socket = OnSocket { udp, ufrag };
    let feed = feed_for(st, source, tx)?;
    feed.keyframe.store(true, Ordering::Relaxed);
    let (st2, id2, name) = (st.clone(), id.clone(), source.to_owned());
    std::thread::Builder::new()
        .name("idn-whep".into())
        .spawn(move || {
            log(&format!("{peer} watching {name}"));
            let why = match run_session(rtc, &on_socket.udp, local, rx, &feed, &stop) {
                Ok(()) => "left".to_owned(),
                Err(e) => e.to_string(),
            };
            log(&format!("{peer} stopped watching {name}: {why}"));
            st2.sessions.lock_ok().remove(&id2);
            // A listener whose connection was lost (not ended from its page, not the
            // source let go): dropped (§N.41).
            if listening && !stop.load(Ordering::Relaxed) && !feed.stop.load(Ordering::Relaxed) {
                let channel = st2
                    .cfg
                    .listen
                    .iter()
                    .find(|c| c.source == name)
                    .map_or_else(|| name.clone(), |c| c.name.clone());
                let mut d = st2.drops.lock_ok();
                d.seq += 1;
                let s = d.seq;
                *d.per_channel.entry(channel.clone()).or_default() += 1;
                d.recent.push_back((
                    s,
                    ListenerDrop {
                        channel,
                        peer,
                        why: if why == "left" {
                            "disconnected".into()
                        } else {
                            why
                        },
                    },
                ));
                while d.recent.len() > 200 {
                    d.recent.pop_front();
                }
            }
        })?;
    place.id = None;
    Ok((id, answer))
}

/// A session's place (`id`, ended by `stop`) taken among `sessions` if fewer than `most`
/// run: counted and taken under one lock, so offers that come together can't all pass the
/// count (bug run 2026-12: counted, then added later under another).
fn take_place(
    sessions: &Mutex<HashMap<String, Arc<AtomicBool>>>,
    most: usize,
    id: &str,
    stop: &Arc<AtomicBool>,
) -> bool {
    let mut s = sessions.lock_ok();
    if s.len() >= most {
        return false;
    }
    s.insert(id.to_owned(), stop.clone());
    true
}

/// A session's place taken ([`take_place`]), given back when dropped unless the session
/// started (`id` taken out).
struct Place<'a> {
    st: &'a Arc<State>,
    id: Option<String>,
}

impl Drop for Place<'_> {
    fn drop(&mut self) {
        if let Some(id) = &self.id {
            self.st.sessions.lock_ok().remove(id);
        }
    }
}

/// A session's place on the shared socket, given up when dropped: however the session
/// ends (a panic too), nothing more goes to it.
struct OnSocket {
    udp: Arc<SharedUdp>,
    ufrag: String,
}

impl Drop for OnSocket {
    fn drop(&mut self) {
        self.udp.routes.lock_ok().remove(&self.ufrag);
    }
}

/// One viewer's (or listener's) WebRTC session, until it ends, its source is let go or
/// the browser goes. It sleeps until something wakes it: a packet of its source to send
/// (sent at once), a datagram from the viewer (from the shared socket's reader,
/// [`read_shared`]), or str0m's next timeout; and at least every [`SESSION_LOOK`], to see
/// whether it was ended. It sends from `udp`, whose address on this side is `local`.
fn run_session(
    mut rtc: Rtc,
    udp: &SharedUdp,
    local: SocketAddr,
    rx: Receiver<Wake>,
    feed: &Feed,
    stop: &AtomicBool,
) -> io::Result<()> {
    let e = |x: str0m::RtcError| io::Error::other(x.to_string());
    type Track = Option<(Mid, str0m::format::PayloadParams)>;
    let (mut video, mut audio): (Track, Track) = (None, None);
    let mut mids: Vec<(Mid, MediaKind)> = Vec::new();
    let mut connected = false;
    let started = Instant::now();
    while !stop.load(Ordering::Relaxed) && !feed.stop.load(Ordering::Relaxed) {
        let timeout = match rtc.poll_output().map_err(e)? {
            RtcOutput::Timeout(t) => t,
            RtcOutput::Transmit(t) => {
                let _ = udp.socket.send_to(&t.contents, t.destination);
                continue;
            }
            RtcOutput::Event(ev) => {
                match ev {
                    Event::IceConnectionStateChange(IceConnectionState::Disconnected) => {
                        return Ok(());
                    }
                    Event::Connected => connected = true,
                    Event::MediaAdded(m) => mids.push((m.mid, m.kind)),
                    Event::KeyframeRequest(_) => feed.keyframe.store(true, Ordering::Relaxed),
                    _ => {}
                }
                continue;
            }
        };
        if !connected && started.elapsed() > Duration::from_secs(20) {
            return Err(io::Error::other(
                "the browser never connected (a firewall on UDP?)",
            ));
        }
        // The payload types once the media are known.
        for (mid, kind) in mids.drain(..) {
            let Some(w) = rtc.writer(mid) else { continue };
            let pick = |want: RtcCodec| {
                let mut ps: Vec<_> = w
                    .payload_params()
                    .filter(|p| p.spec().codec == want)
                    .cloned()
                    .collect();
                // H.264: packetization mode 1, the High profile first (the GPU's), then any.
                ps.sort_by_key(|p| {
                    let f = p.spec().format;
                    (
                        f.packetization_mode != Some(1),
                        f.profile_level_id.map(|x| x >> 16) != Some(0x64),
                    )
                });
                ps.into_iter().next()
            };
            match kind {
                MediaKind::Video => video = pick(RtcCodec::H264).map(|p| (mid, p)),
                MediaKind::Audio => audio = pick(RtcCodec::Opus).map(|p| (mid, p)),
            }
        }
        let wait = timeout
            .saturating_duration_since(Instant::now())
            .min(SESSION_LOOK);
        if wait.is_zero() {
            rtc.handle_input(RtcInput::Timeout(Instant::now()))
                .map_err(e)?;
            continue;
        }
        // Asleep until a packet to send, a datagram from the viewer, or the timeout.
        match rx.recv_timeout(wait) {
            // Media from the feed (dropped until the browser is connected).
            Ok(Wake::Media(m)) => {
                if !connected {
                    continue;
                }
                let (target, data, t, wall) = match &m {
                    Media::Video { data, t, wall } => (&video, data, *t, *wall),
                    Media::Audio { data, t, wall } => (&audio, data, *t, *wall),
                };
                if data.is_empty() {
                    continue;
                }
                if let Some((mid, p)) = target
                    && let Some(w) = rtc.writer(*mid)
                {
                    let _ = w.write(p.pt(), wall, t, data.clone());
                }
            }
            Ok(Wake::Datagram { source, data }) => {
                let Ok(contents) = data[..].try_into() else {
                    continue;
                };
                rtc.handle_input(RtcInput::Receive(
                    Instant::now(),
                    Receive {
                        proto: Protocol::Udp,
                        source,
                        destination: local,
                        contents,
                    },
                ))
                .map_err(e)?;
            }
            Ok(Wake::Failed(x)) => return Err(x),
            Err(RecvTimeoutError::Timeout) => {
                rtc.handle_input(RtcInput::Timeout(Instant::now()))
                    .map_err(e)?;
            }
            // (Not while it is on the shared socket, whose routes hold a sender.)
            Err(RecvTimeoutError::Disconnected) => {
                return Err(io::Error::other("the session's socket reader ended"));
            }
        }
    }
    Ok(())
}

/// The feed for `source` with `viewer` among its viewers, started if no one watches it
/// yet. The viewer is added under the feeds' lock: the pass that lets idle feeds go holds
/// it, so it can't stop the feed between the two (bug run 2026-12: a viewer given a feed
/// just let go got its answer and then nothing). A new one over [`MAX_FEEDS`]: refused.
fn feed_for(st: &Arc<State>, source: &str, viewer: SyncSender<Wake>) -> io::Result<Arc<Feed>> {
    let mut feeds = st.feeds.lock_ok();
    if let Some(f) = feeds
        .get(source)
        .filter(|f| !f.stop.load(Ordering::Relaxed))
    {
        f.viewers.lock_ok().push(viewer);
        *f.last_viewer.lock_ok() = Instant::now();
        return Ok(f.clone());
    }
    // The sources watched counted under the lock the new one is added under (bug run
    // 2026-12: offers for new sources that came together all passed the count before).
    let live = feeds
        .values()
        .filter(|f| !f.stop.load(Ordering::Relaxed))
        .count();
    if live >= MAX_FEEDS {
        return Err(io::Error::other("too many sources watched at once"));
    }
    let f = Arc::new(Feed {
        viewers: Mutex::new(vec![viewer]),
        keyframe: AtomicBool::new(true),
        stop: AtomicBool::new(false),
        last_viewer: Mutex::new(Instant::now()),
    });
    feeds.insert(source.to_owned(), f.clone());
    let (st, f2, name) = (st.clone(), f.clone(), source.to_owned());
    std::thread::Builder::new()
        .name("idn-whep-feed".into())
        .spawn(move || {
            if let Err(e) = run_feed(&st, &name, &f2) {
                log(&format!("{name}: {e}"));
            }
            f2.stop.store(true, Ordering::Relaxed);
        })
        .expect("thread");
    Ok(f)
}

/// `m` to every viewer of `f` (a viewer's full queue skips it; one gone is let go).
fn fan_out(f: &Feed, m: Media) {
    f.viewers.lock_ok().retain(|v| {
        !matches!(
            v.try_send(Wake::Media(m.clone())),
            Err(TrySendError::Disconnected(_))
        )
    });
}

/// Receives `name` and feeds its viewers until no one watches.
fn run_feed(st: &State, feed: &str, f: &Feed) -> io::Result<()> {
    // A listening channel may name its channels (`|ch=N`); each such choice is a feed.
    let (name, first) = source_and_channel(feed);
    let listening = !st.cfg.listen.is_empty();
    let kbps = if listening {
        st.cfg.listen_kbps.unwrap_or(64)
    } else {
        128
    };
    let input = Input::open(InputConfig {
        discovery_server: st.cfg.discovery_server.clone(),
        secure: st.cfg.secure.clone(),
        receiver_name: if listening {
            "listening on phones".into()
        } else {
            "browser viewing".into()
        },
        // Listening: the sources send no pictures (none received, none decoded).
        receive_video: !listening,
        queue: 4,
        // (Made Opus for the browser: lossless would only double the network's load.)
        lossless_audio: false,
        // The two channels it plays, not all of a desk's 32 or 64 sent and decoded.
        audio_channels: Some(vec![first as u16, first as u16 + 1]),
        // A source that sends H.264 (codec/1, NDI|HX) passes through as it comes, not
        // decoded and encoded again here; the others come as SpeedHQ and are encoded.
        codec: (!listening).then(|| {
            let decoder: Arc<dyn idn_open_protocol::codec::DecoderFactory> = st.ff.clone();
            idn_open_protocol::codec::CodecInput {
                prefer: vec![Codec::H264],
                pass_through: true,
                ..idn_open_protocol::codec::CodecInput::new(
                    decoder,
                    idn_open_protocol::codec::CodecUse::Prefer,
                )
            }
        }),
        ..InputConfig::new(name)
    })?;
    log(&format!("{name}: receiving"));
    let t0 = Instant::now();
    let since = |w: Instant| w.duration_since(t0);
    let mut enc = crate::live::LiveEncoder::new(Codec::H264, &format!("view: {name}"));
    // Its sound (float, or an NDI|HX source's AAC) as stereo 48 kHz Opus, the one way
    // every program does it (opus_feed).
    let mut opus = OpusFeed::new(&format!("view: {name}"), first, kbps, OPUS_FRAME_MS);
    let mbps = st.cfg.mbps_1080p.unwrap_or(4.0);
    let mut sent_audio_samples: u64 = 0;
    while !f.stop.load(Ordering::Relaxed) {
        let Some(ev) = input.recv(Duration::from_millis(200)) else {
            continue;
        };
        match ev {
            InputEvent::Video(v) => {
                let p = &v.picture;
                let wall = Instant::now();
                let pts = since(wall).as_nanos() as i64 / 100;
                let force = f.keyframe.swap(false, Ordering::Relaxed);
                let pic = crate::live::LivePicture {
                    planes: &p.planes,
                    layout: p.fourcc,
                    width: p.width,
                    height: p.height,
                    fps: (v.header.frame_rate_n, v.header.frame_rate_d),
                };
                let out = enc.encode(
                    &st.ff,
                    &pic,
                    |(w, h)| bitrate_for(mbps, w, h, MIN_BITRATE),
                    pts,
                    force,
                )?;
                // Its memory back to the decoder for the next picture.
                v.picture.recycle();
                for e in out.into_iter().flatten() {
                    fan_out(
                        f,
                        Media::Video {
                            data: crate::h264::with_params(e).into(),
                            t: MediaTime::from_90khz((since(wall).as_micros() * 9 / 100) as u64),
                            wall,
                        },
                    );
                }
            }
            // H.264 from the source (codec/1, NDI|HX): as it came, its parameter sets in
            // band on keyframes (keyframe requests can't reach it; its own interval).
            InputEvent::Compressed(c) if c.codec == Codec::H264 => {
                let wall = Instant::now();
                let data = crate::h264::with_params(idn_open_protocol::codec::Encoded {
                    data: c.data,
                    keyframe: c.keyframe,
                    extra: c.extra,
                    pts: None,
                });
                fan_out(
                    f,
                    Media::Video {
                        data: data.into(),
                        t: MediaTime::from_90khz((since(wall).as_micros() * 9 / 100) as u64),
                        wall,
                    },
                );
            }
            ev @ (InputEvent::Audio(_) | InputEvent::CompressedAudio(_)) => {
                let ch = opus.sound(&ev)?;
                let packet_samples = u64::from(opus.frame_ms()) * 48;
                for pkt in opus.encode(&ch)? {
                    let wall = Instant::now();
                    fan_out(
                        f,
                        Media::Audio {
                            data: pkt.into(),
                            t: MediaTime::new(
                                sent_audio_samples,
                                str0m::media::Frequency::FORTY_EIGHT_KHZ,
                            ),
                            wall,
                        },
                    );
                    sent_audio_samples += packet_samples;
                }
            }
            _ => {}
        }
        if !f.viewers.lock_ok().is_empty() {
            *f.last_viewer.lock_ok() = Instant::now();
        }
    }
    Ok(())
}

/// The least a viewer's picture is sent at, bits a second.
const MIN_BITRATE: u64 = 800_000;

/// Opus packets' length, ms (48 samples a millisecond at 48 kHz).
const OPUS_FRAME_MS: u32 = 20;

#[cfg(test)]
mod tests {
    use super::*;

    /// Offers that come together never take more places than the most allowed (bug run
    /// 2026-12: each counted, then added later, and all passed).
    #[test]
    fn sessions_together_stay_under_the_most() {
        let sessions: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>> = Arc::default();
        let taken: usize = std::thread::scope(|sc| {
            let all: Vec<_> = (0..4 * MAX_SESSIONS)
                .map(|n| {
                    let sessions = &sessions;
                    sc.spawn(move || {
                        let stop = Arc::new(AtomicBool::new(false));
                        take_place(sessions, MAX_SESSIONS, &format!("s{n}"), &stop)
                    })
                })
                .collect();
            all.into_iter().map(|t| t.join().unwrap() as usize).sum()
        });
        assert_eq!(taken, MAX_SESSIONS);
        assert_eq!(sessions.lock_ok().len(), MAX_SESSIONS);
    }

    fn request(host: &str) -> Request {
        Request {
            method: "GET".into(),
            path: "/api/v1/state".into(),
            query: String::new(),
            headers: [("host".to_owned(), host.to_owned())].into(),
            body: Vec::new(),
            peer: "127.0.0.1".parse().unwrap(),
            tls: false,
        }
    }

    #[test]
    fn listening_page_address_and_channels() {
        assert_eq!(
            page_url(&request("192.168.1.20:29216")),
            "http://192.168.1.20:29216/"
        );
        assert_eq!(page_url(&request("church.local")), "http://church.local/");
        assert_eq!(
            page_url(&request("church.local:80")),
            "http://church.local/"
        );
        assert_eq!(
            page_url(&request("[fd00::5]:29216")),
            "http://[fd00::5]:29216/"
        );
        // Opened on this machine: its network address, which a phone can reach.
        for own in ["127.0.0.1:29216", "localhost:29216", "[::1]:29216"] {
            let u = page_url(&request(own));
            assert!(
                u.ends_with(":29216/") && !u.contains("127.0.0.1") && !u.contains("localhost"),
                "{own}: {u}"
            );
        }
        assert_eq!(
            ListenChannel::parse(" Español = MIXER (Matrix 2) "),
            Some(ListenChannel {
                name: "Español".into(),
                source: "MIXER (Matrix 2)".into()
            })
        );
        assert_eq!(ListenChannel::parse("English"), None);
        assert_eq!(ListenChannel::parse("=X (1)"), None);
    }

    #[test]
    fn cross_origin_paths_and_headers() {
        for p in [
            "/api/v1/state",
            "/api/v1/report",
            "/whep/CAM",
            "/whep/session/1",
        ] {
            assert!(cross_origin_path(p), "{p}");
        }
        for p in ["/", "/login", "/api/v1/other"] {
            assert!(!cross_origin_path(p), "{p}");
        }
        let r = with_cors(Response::json("{}"), "http://player.local:8080");
        let h = |k: &str| {
            r.headers
                .iter()
                .find(|(n, _)| n == k)
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(
            h("Access-Control-Allow-Origin"),
            Some("http://player.local:8080")
        );
        assert_eq!(h("Access-Control-Expose-Headers"), Some("Location"));
        assert!(h("Access-Control-Allow-Methods").is_some_and(|m| m.contains("DELETE")));
    }

    #[test]
    fn names_and_parameter_sets() {
        assert_eq!(
            percent_decode("CAM-1%20(Pulpit%20%2B%20wide)").as_deref(),
            Some("CAM-1 (Pulpit + wide)")
        );
        // A path: a plus stays one; a bad escape is refused.
        assert_eq!(percent_decode("a+b").as_deref(), Some("a+b"));
        assert_eq!(percent_decode("CAM%2"), None);
        assert!(crate::h264::has_sps(&[0, 0, 0, 1, 0x67, 1, 2]));
        assert!(!crate::h264::has_sps(&[0, 0, 0, 1, 0x65, 1, 2]));
    }

    /// A STUN binding request as a browser sends it, with `attrs`.
    fn binding_request(attrs: &[(u16, &[u8])]) -> Vec<u8> {
        let mut body = Vec::new();
        for (t, v) in attrs {
            body.extend_from_slice(&t.to_be_bytes());
            body.extend_from_slice(&(v.len() as u16).to_be_bytes());
            body.extend_from_slice(v);
            body.resize(body.len().next_multiple_of(4), 0);
        }
        let mut m = vec![0, 1];
        m.extend_from_slice(&(body.len() as u16).to_be_bytes());
        m.extend_from_slice(&[0x21, 0x12, 0xa4, 0x42]);
        m.extend_from_slice(&[7; 12]);
        m.extend_from_slice(&body);
        m
    }

    /// A STUN binding request with `attrs`, signed with ICE password `pwd`: its
    /// MESSAGE-INTEGRITY last, as a browser signs it.
    fn signed_request(attrs: &[(u16, &[u8])], pwd: &str) -> Vec<u8> {
        signed_request_with_id(attrs, pwd, [7; 12])
    }

    /// [`signed_request`] with transaction id `id` (each check a browser makes has its own).
    fn signed_request_with_id(attrs: &[(u16, &[u8])], pwd: &str, id: [u8; 12]) -> Vec<u8> {
        let blank = [0u8; 20];
        let mut all = attrs.to_vec();
        all.push((STUN_MESSAGE_INTEGRITY, &blank[..]));
        let mut m = binding_request(&all);
        m[8..20].copy_from_slice(&id);
        let at = m.len() - 20;
        let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, pwd.as_bytes());
        let tag = ring::hmac::sign(&key, &m[..at - 4]);
        m[at..].copy_from_slice(tag.as_ref());
        m
    }

    /// The sample request of RFC 5769 §2.1 (USERNAME `evtj:h6vY`, password
    /// `VOkJxbRl1RmTxUk/WvJxBt`), up to its MESSAGE-INTEGRITY.
    const RFC5769_REQUEST: [u8; 100] = [
        0x00, 0x01, 0x00, 0x58, 0x21, 0x12, 0xa4, 0x42, 0xb7, 0xe7, 0xa7, 0x01, 0xbc, 0x34,
        0xd6, 0x86, 0xfa, 0x87, 0xdf, 0xae, 0x80, 0x22, 0x00, 0x10, 0x53, 0x54, 0x55, 0x4e,
        0x20, 0x74, 0x65, 0x73, 0x74, 0x20, 0x63, 0x6c, 0x69, 0x65, 0x6e, 0x74, 0x00, 0x24,
        0x00, 0x04, 0x6e, 0x00, 0x01, 0xff, 0x80, 0x29, 0x00, 0x08, 0x93, 0x2f, 0xf9, 0xb1,
        0x51, 0x26, 0x3b, 0x36, 0x00, 0x06, 0x00, 0x09, 0x65, 0x76, 0x74, 0x6a, 0x3a, 0x68,
        0x36, 0x76, 0x59, 0x20, 0x20, 0x20, 0x00, 0x08, 0x00, 0x14, 0x9a, 0xea, 0xa7, 0x0c,
        0xbf, 0xd8, 0xcb, 0x56, 0x78, 0x1e, 0xf2, 0xb5, 0xb2, 0xd3, 0xf2, 0x49, 0xc1, 0xb5,
        0x71, 0xa2,
    ];

    /// MESSAGE-INTEGRITY as RFC 8489 has it: the RFC 5769 sample passes with its password
    /// (with its FINGERPRINT after, and without it), not with another password, nor with
    /// a byte changed, its MESSAGE-INTEGRITY missing or its USERNAME only after it.
    #[test]
    fn stun_message_integrity() {
        let key = |p: &str| {
            ring::hmac::Key::new(ring::hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, p.as_bytes())
        };
        let right = key("VOkJxbRl1RmTxUk/WvJxBt");
        // With its FINGERPRINT (the header's length counts it: 0x58).
        let mut m = RFC5769_REQUEST.to_vec();
        m.extend_from_slice(&[0x80, 0x28, 0x00, 0x04, 0x90, 0xd3, 0xc7, 0xc9]);
        assert_eq!(stun_request_ufrag(&m), Some("evtj"));
        assert!(stun_signed(&m, &right));
        // Without it (the length 0x50).
        let mut short = RFC5769_REQUEST.to_vec();
        short[3] = 0x50;
        assert!(stun_signed(&short, &right));
        assert!(!stun_signed(&m, &key("VOkJxbRl1RmTxUk/WvJxBu")));
        // A byte of the signed part changed (the priority).
        let mut changed = m.clone();
        changed[47] ^= 1;
        assert!(!stun_signed(&changed, &right));
        // The HMAC's last byte changed.
        let mut changed = m.clone();
        changed[99] ^= 1;
        assert!(!stun_signed(&changed, &right));
        // No MESSAGE-INTEGRITY; a USERNAME only after it.
        let user = (STUN_USERNAME, &b"evtj:h6vY"[..]);
        assert!(!stun_signed(&binding_request(&[user]), &right));
        let pwd = "VOkJxbRl1RmTxUk/WvJxBt";
        assert!(stun_signed(&signed_request(&[user], pwd), &right));
        let mut late = signed_request(&[], pwd);
        assert!(!stun_signed(&late, &right));
        late.extend_from_slice(&[0x00, 0x06, 0x00, 0x09]);
        late.extend_from_slice(b"evtj:h6vY\0\0\0");
        late[3] += 16;
        assert_eq!(stun_request_ufrag(&late), Some("evtj"));
        assert!(!stun_signed(&late, &right));
    }

    /// A STUN request without its session's MESSAGE-INTEGRITY (none, or made with another
    /// password) adds no address and takes over none; a signed one does both.
    #[test]
    fn only_signed_requests_route() {
        let mut routes = Routes::default();
        let (tx1, _rx1) = sync_channel(16);
        let (tx2, _rx2) = sync_channel(16);
        assert!(routes.add("one", "password-one", tx1));
        assert!(routes.add("two", "password-two", tx2));
        let a: SocketAddr = "192.168.1.50:50000".parse().unwrap();
        let to_one = (STUN_USERNAME, &b"one:a"[..]);
        let to_two = (STUN_USERNAME, &b"two:a"[..]);
        let peers = |r: &Routes, u: &str| r.sessions[u].peers.clone();
        // Unsigned, or signed with another session's password: nothing.
        assert!(routes.session_for(a, &binding_request(&[to_one])).is_none());
        let forged = signed_request(&[to_one], "password-two");
        assert!(routes.session_for(a, &forged).is_none());
        assert!(peers(&routes, "one").is_empty() && routes.by_peer.is_empty());
        // Signed: the address noted.
        let signed = signed_request(&[to_one], "password-one");
        assert!(routes.session_for(a, &signed).is_some());
        assert_eq!(peers(&routes, "one"), [a]);
        assert_eq!(routes.by_peer.get(&a).map(String::as_str), Some("one"));
        // Its datagrams go to it by its address.
        assert!(routes.session_for(a, b"\x16one").is_some());
        // Another session's ufrag from that address, unsigned or forged: not taken over.
        assert!(routes.session_for(a, &binding_request(&[to_two])).is_none());
        let forged = signed_request(&[to_two], "password-one");
        assert!(routes.session_for(a, &forged).is_none());
        assert_eq!(routes.by_peer.get(&a).map(String::as_str), Some("one"));
        assert!(peers(&routes, "two").is_empty());
        // Forged requests from many addresses fill nothing.
        for port in 1..=2 * MAX_PEER_ADDRS as u16 {
            let from = SocketAddr::new(a.ip(), port);
            assert!(routes.session_for(from, &binding_request(&[to_one])).is_none());
        }
        assert_eq!(peers(&routes, "one"), [a]);
        // Signed by session two (a port used again): the address is two's now.
        let signed = signed_request(&[to_two], "password-two");
        assert!(routes.session_for(a, &signed).is_some());
        assert_eq!(routes.by_peer.get(&a).map(String::as_str), Some("two"));
        assert!(peers(&routes, "one").is_empty());
        assert_eq!(peers(&routes, "two"), [a]);
    }

    /// A signed request sent again (captured: the same transaction id) from other addresses
    /// adds none and takes over none; sent again from its own address (a retransmission) it
    /// still goes to its session, and the viewer's new check from a new address is noted.
    #[test]
    fn a_signed_request_sent_again_from_elsewhere_goes_nowhere() {
        let mut routes = Routes::default();
        let (tx1, _rx1) = sync_channel(16);
        let (tx2, _rx2) = sync_channel(16);
        assert!(routes.add("one", "password-one", tx1));
        assert!(routes.add("two", "password-two", tx2));
        let a: SocketAddr = "192.168.1.50:50000".parse().unwrap();
        let b: SocketAddr = "192.168.1.60:50000".parse().unwrap();
        let to_one = (STUN_USERNAME, &b"one:a"[..]);
        let to_two = (STUN_USERNAME, &b"two:b"[..]);
        let peers = |r: &Routes, u: &str| r.sessions[u].peers.clone();
        let first = signed_request_with_id(&[to_one], "password-one", [1; 12]);
        assert!(routes.session_for(a, &first).is_some());
        let theirs = signed_request_with_id(&[to_two], "password-two", [2; 12]);
        assert!(routes.session_for(b, &theirs).is_some());
        // Again from its own address: still its session's.
        assert!(routes.session_for(a, &first).is_some());
        // From many other addresses, and from session two's viewer's: nothing.
        let other: IpAddr = "192.168.1.99".parse().unwrap();
        for port in 1..=2 * MAX_PEER_ADDRS as u16 {
            let from = SocketAddr::new(other, port);
            assert!(routes.session_for(from, &first).is_none());
        }
        assert!(routes.session_for(b, &first).is_none());
        assert_eq!(peers(&routes, "one"), [a]);
        assert_eq!(peers(&routes, "two"), [b]);
        assert_eq!(routes.by_peer.get(&b).map(String::as_str), Some("two"));
        // The viewer's own new check from a new address (its network changed): noted.
        let c: SocketAddr = "10.0.0.7:40000".parse().unwrap();
        let moved = signed_request_with_id(&[to_one], "password-one", [3; 12]);
        assert!(routes.session_for(c, &moved).is_some());
        assert_eq!(peers(&routes, "one"), [a, c]);
        // What is remembered stays bounded.
        for n in 0..MAX_SEEN_REQUESTS as u32 + 10 {
            let mut id = [0u8; 12];
            id[..4].copy_from_slice(&n.to_be_bytes());
            let m = signed_request_with_id(&[to_one], "password-one", id);
            assert!(routes.session_for(a, &m).is_some());
        }
        assert_eq!(routes.sessions["one"].seen.len(), MAX_SEEN_REQUESTS);
    }

    /// A viewer whose address changes more than [`MAX_PEER_ADDRS`] times is still routed
    /// at its newest: the oldest address is forgotten (and goes nowhere any more), not the
    /// new one refused; an address it keeps using stays. An unsigned request from a new
    /// address still adds none and pushes none out.
    #[test]
    fn a_full_address_list_forgets_its_oldest() {
        let mut routes = Routes::default();
        let (tx, _rx) = sync_channel(64);
        assert!(routes.add("one", "password-one", tx));
        let to_one = (STUN_USERNAME, &b"one:a"[..]);
        let at = |n: u16| -> SocketAddr { SocketAddr::new("10.1.0.1".parse().unwrap(), n) };
        let mut id = 0u32;
        let mut signed = || {
            id += 1;
            let mut t = [0u8; 12];
            t[..4].copy_from_slice(&id.to_be_bytes());
            signed_request_with_id(&[to_one], "password-one", t)
        };
        let n = MAX_PEER_ADDRS as u16;
        for p in 1..=n {
            assert!(routes.session_for(at(p), &signed()).is_some());
        }
        // The first one keeps being used: the newest now.
        assert!(routes.session_for(at(1), &signed()).is_some());
        // Unsigned from a new address: nothing added, nothing forgotten.
        assert!(routes.session_for(at(99), &binding_request(&[to_one])).is_none());
        assert_eq!(routes.sessions["one"].peers.len(), MAX_PEER_ADDRS);
        assert!(routes.by_peer.contains_key(&at(2)));
        // The ninth: routed, and the one longest unused (2) forgotten.
        assert!(routes.session_for(at(n + 1), &signed()).is_some());
        let peers = routes.sessions["one"].peers.clone();
        assert_eq!(peers.len(), MAX_PEER_ADDRS);
        assert!(peers.contains(&at(n + 1)) && peers.contains(&at(1)));
        assert!(!peers.contains(&at(2)));
        assert!(!routes.by_peer.contains_key(&at(2)));
        assert!(routes.session_for(at(2), b"\x16one").is_none(), "forgotten");
        // Its datagrams from the new address go to it.
        assert!(routes.session_for(at(n + 1), b"\x16one").is_some());
        // More: still bounded, each newest routed.
        for p in n + 2..n + 20 {
            assert!(routes.session_for(at(p), &signed()).is_some());
            assert!(routes.session_for(at(p), b"\x16one").is_some());
        }
        assert_eq!(routes.sessions["one"].peers.len(), MAX_PEER_ADDRS);
        assert_eq!(routes.by_peer.len(), MAX_PEER_ADDRS);
    }

    /// A STUN binding request names its session by the ufrag its username starts with
    /// (found past other attributes and their padding); nothing else does.
    #[test]
    fn stun_requests_name_their_session() {
        let m = binding_request(&[
            (0x0024, &b"\x6e\x00\x1e\xff"[..]),
            (0x8029, &b"abc"[..]),
            (STUN_USERNAME, &b"Ab3x:browser1"[..]),
        ]);
        assert_eq!(stun_request_ufrag(&m), Some("Ab3x"));
        // A response (type 0x0101), DTLS, a request cut short: none.
        let mut response = m.clone();
        response[1] = 0x01;
        response[0] = 0x01;
        assert_eq!(stun_request_ufrag(&response), None);
        assert_eq!(stun_request_ufrag(&[22, 254, 253, 0, 0]), None);
        assert_eq!(stun_request_ufrag(&m[..m.len() - 4]), None);
        let sdp = "v=0\r\na=ice-ufrag:Ab3x\r\na=ice-pwd:secret\r\n";
        assert_eq!(sdp_ufrag(sdp), Some("Ab3x"));
    }

    /// Sessions share one socket (one media port, however many listen): each gets its
    /// viewer's STUN request by its ufrag, then that viewer's other datagrams by its
    /// address; a viewer's datagram before its STUN request, or after its session ended,
    /// goes nowhere, and the other session goes on.
    #[test]
    fn sessions_share_one_socket() {
        let all = Mutex::default();
        let stop = Arc::new(AtomicBool::new(false));
        let ip: IpAddr = "127.0.0.1".parse().unwrap();
        let udp = shared_udp(&all, &stop, ip).unwrap();
        let again = shared_udp(&all, &stop, ip).unwrap();
        assert!(Arc::ptr_eq(&udp, &again), "one socket");
        let to = udp.socket.local_addr().unwrap();
        let (tx1, rx1) = sync_channel(16);
        let (tx2, rx2) = sync_channel(16);
        assert!(udp.routes.lock_ok().add("one", "pwd-one", tx1));
        assert!(udp.routes.lock_ok().add("two", "pwd-two", tx2.clone()));
        assert!(
            !udp.routes.lock_ok().add("two", "pwd-two", tx2),
            "a ufrag once"
        );
        let a = UdpSocket::bind("127.0.0.1:0").unwrap();
        let b = UdpSocket::bind("127.0.0.1:0").unwrap();
        let got = |rx: &Receiver<Wake>| match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(Wake::Datagram { source, data }) => Some((source, data)),
            _ => None,
        };
        a.send_to(b"\x16early", to).unwrap();
        let one = signed_request(&[(STUN_USERNAME, &b"one:a"[..])], "pwd-one");
        let two = signed_request(&[(STUN_USERNAME, &b"two:b"[..])], "pwd-two");
        a.send_to(&one, to).unwrap();
        b.send_to(&two, to).unwrap();
        let (from, d) = got(&rx1).expect("the STUN request");
        assert_eq!(
            (from, stun_request_ufrag(&d)),
            (a.local_addr().unwrap(), Some("one"))
        );
        let (from, d) = got(&rx2).expect("the STUN request");
        assert_eq!(
            (from, stun_request_ufrag(&d)),
            (b.local_addr().unwrap(), Some("two"))
        );
        a.send_to(b"\x16one", to).unwrap();
        b.send_to(b"\x16two", to).unwrap();
        assert_eq!(got(&rx1).expect("a's datagram").1, b"\x16one");
        assert_eq!(got(&rx2).expect("b's datagram").1, b"\x16two");
        // Session one ends: its viewer's datagrams go nowhere; two's still go to two.
        udp.routes.lock_ok().remove("one");
        a.send_to(b"\x16one", to).unwrap();
        b.send_to(b"\x16two", to).unwrap();
        assert_eq!(got(&rx2).expect("b's datagram").1, b"\x16two");
        assert!(rx1.try_recv().is_err());
        stop.store(true, Ordering::Relaxed);
    }
}
