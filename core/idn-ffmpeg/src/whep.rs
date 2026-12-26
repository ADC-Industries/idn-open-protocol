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
//! **Without a password** the viewer listens on this machine only (`127.0.0.1`) unless
//! [`ViewerConfig::bind`] says otherwise, plays the sources its state lists and no other
//! address, and shows none that requires encryption unless [`ViewerConfig::share_secured`]
//! says so: it would pass them on to anyone. (One that encrypts only when the receiver can
//! takes an unencrypted receiver, this one too.)
//!
//! **Pages on another origin**: with no password, `/whep/*`, `/api/v1/state` and
//! `/api/v1/report` answer CORS (the preflight `OPTIONS`, `Location` exposed) to the
//! origins in [`ViewerConfig::origins`], so a host's page on its own server can watch. A
//! listening server with none given answers any page: its channels are an audience's.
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
use idn_common::backoff::retry_at_once;
use idn_common::sync::LockOk as _;
use idn_open_protocol::access::limits::address_key;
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
/// The least time between two playback reports taken for one session (a page sends one
/// every 5 s): each is a line in the log.
const REPORT_EVERY: Duration = Duration::from_secs(4);
/// Sources watched at once.
const MAX_FEEDS: usize = 16;
/// Of them, those one address started (this machine's own aren't counted).
const MAX_FEEDS_EACH: usize = 4;
/// Viewers from one address at once, unless [`ViewerConfig::per_address`] says.
const VIEWERS_EACH: usize = 8;
/// Listeners from one address at once: many phones may stand behind one router.
const LISTENERS_EACH: usize = 64;
/// Of one address's places, the part that may be held by sessions not connected yet: 1 in
/// so many, at least 4.
const UNCONNECTED_PART: usize = 4;

/// How the viewing server runs.
#[derive(Clone, Default)]
pub struct ViewerConfig {
    /// A password for the server (`None`: whoever reaches it may watch).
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
    /// The address to listen on. `None`: all of them with a password or for listening
    /// ([`listen`](Self::listen)), else this machine's own (`127.0.0.1`) only.
    pub bind: Option<IpAddr>,
    /// Without a password, show the sources that require encryption too, received with
    /// [`secure`](Self::secure): whoever reaches the server then sees them, with no
    /// credential. Listening channels are named one by one and need no such word.
    pub share_secured: bool,
    /// The pages on other origins that may use the server without a password
    /// (`http://player.example:8080`).
    pub origins: Vec<String>,
    /// Viewers (or listeners) from one address at once (default 8; listeners 64). This
    /// machine's own aren't counted.
    pub per_address: Option<usize>,
}

impl ViewerConfig {
    fn has_password(&self) -> bool {
        self.password.as_deref().is_some_and(|p| !p.is_empty())
    }

    /// Whether anyone who reaches the server may ask it for a source of their choosing.
    fn open_viewer(&self) -> bool {
        !self.has_password() && self.listen.is_empty()
    }

    fn listens_on(&self) -> IpAddr {
        self.bind.unwrap_or(if self.open_viewer() {
            std::net::Ipv4Addr::LOCALHOST.into()
        } else {
            std::net::Ipv4Addr::UNSPECIFIED.into()
        })
    }

    /// The identity sources are received with.
    fn identity(&self) -> Option<idn_open_protocol::secure::SecureConfig> {
        (!self.open_viewer() || self.share_secured)
            .then(|| self.secure.clone())
            .flatten()
    }

    /// Whether a page of `origin` gets answers it can read.
    fn answers_origin(&self, origin: &str) -> bool {
        !self.has_password()
            && (self
                .origins
                .iter()
                .any(|o| o.trim().trim_end_matches('/').eq_ignore_ascii_case(origin))
                || (self.origins.is_empty() && !self.listen.is_empty()))
    }

    /// The places there are.
    fn places(&self) -> Places {
        let (all, each) = if self.listen.is_empty() {
            (MAX_SESSIONS, VIEWERS_EACH)
        } else {
            (MAX_LISTENERS, LISTENERS_EACH)
        };
        let each = self.per_address.unwrap_or(each).max(1);
        Places {
            all,
            each,
            unconnected: (each / UNCONNECTED_PART).max(4),
        }
    }
}

/// How many sessions may run: in all, from one address, and of those not connected yet.
#[derive(Clone, Copy)]
struct Places {
    all: usize,
    each: usize,
    unconnected: usize,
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
/// machine's). What it receives goes to the session it is for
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
        // adds or moves an address (anyone on the network filled a
        // session's addresses or took a viewer's). One that isn't goes nowhere (str0m
        // would refuse it too).
        if !stun_signed(data, &r.key) {
            return None;
        }
        // A request seen before, from an address not the session's: one captured and sent
        // again from elsewhere (it filled a session's addresses or took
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
            // A timeout (to look at `stop`), one viewer's port gone (Windows tells of an
            // earlier send's ICMP at the next read), or one datagram larger than the buffer
            // (an error on Windows: anyone's ended every session): nothing for the others.
            Err(x) if retry_at_once(&x) || x.kind() == io::ErrorKind::ConnectionRefused => {}
            Err(x) => {
                log(&format!("the WebRTC socket failed: {x}"));
                udp.failed.store(true, Ordering::Relaxed);
                for r in udp.routes.lock_ok().sessions.values() {
                    let _ =
                        r.tx.try_send(Wake::Failed(io::Error::new(x.kind(), x.to_string())));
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
    /// The address whose viewer started it.
    by: IpAddr,
}

/// The browser-viewing server.
pub struct Viewer {
    port: u16,
    stop: Arc<AtomicBool>,
    state: Arc<State>,
}

/// A viewer's (or listener's) session, as the server's requests find it.
struct Session {
    /// Set to end it.
    stop: Arc<AtomicBool>,
    /// The address that asked for it.
    peer: IpAddr,
    /// Its browser has connected.
    connected: Arc<AtomicBool>,
    /// When a playback report was last taken for it.
    reported: Option<Instant>,
}

struct State {
    cfg: ViewerConfig,
    ff: Arc<Ffmpeg>,
    feeds: Mutex<HashMap<String, Arc<Feed>>>,
    sessions: Mutex<HashMap<String, Session>>,
    browser: Option<Arc<Browser>>,
    /// Sources that refused this viewer because they require encryption, and when: not
    /// listed and not given for [`KEPT_OUT`] (then asked again: the setting may change).
    kept_out: Mutex<HashMap<String, Instant>>,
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
    /// Serves WHEP and the state on TCP `port` (0: any), at [`ViewerConfig::bind`].
    pub fn start(port: u16, cfg: ViewerConfig, ff: Arc<Ffmpeg>) -> io::Result<Viewer> {
        install_crypto();
        let listener = std::net::TcpListener::bind((cfg.listens_on(), port))?;
        let port = listener.local_addr()?.port();
        let gate = cfg
            .password
            .as_deref()
            .filter(|p| !p.is_empty())
            .map(|p| {
                PasswordGate::new(
                    p,
                    idn_web::login_life(),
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
            kept_out: Mutex::default(),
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
            s.stop.store(true, Ordering::Relaxed);
        }
    }
}

fn install_crypto() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| str0m::crypto::from_feature_flags().install_process_default());
}

/// A path segment as the page encoded it (`encodeURIComponent`): `%XX` escapes only, a
/// `+` stays a plus (a path, not a form; the page writes a space as `%20` and a plus as
/// `%2B`). `None` for a bad escape or bytes that aren't UTF-8 (
/// the shared decoder; a bad escape was kept as typed).
fn percent_decode(s: &str) -> Option<String> {
    idn_common::text::percent_decode(s, false)
}

/// The paths a page on another origin (a host's watching and listening pages) uses: the
/// state, a WHEP offer, ending its session and its playback report.
fn cross_origin_path(path: &str) -> bool {
    path == "/api/v1/state" || path == "/api/v1/report" || path.starts_with("/whep/")
}

/// CORS for a page on another origin that may use the server
/// ([`ViewerConfig::answers_origin`]): its `Origin` echoed, the preflight `OPTIONS`
/// answered. (Every origin was: any web site open in a browser on the network could list
/// the sources and send their pictures out.) With a password the login's cookie is the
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
        .flatten()
        .filter(|o| st.cfg.answers_origin(o));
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
            names.retain(|n| !st.keeps_out(n));
            names.sort();
            let watching: HashMap<String, usize> = st
                .feeds
                .lock_ok()
                .iter()
                .filter(|(_, f)| !f.stop.load(Ordering::Relaxed))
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
            // choosing into the log.)
            let Some(source) = percent_decode(&p["/whep/".len()..]) else {
                return err("400 Bad Request", "the source's name is badly encoded");
            };
            let source: String = source.chars().filter(|c| !c.is_control()).collect();
            let Ok(sdp) = std::str::from_utf8(&r.body) else {
                return err("400 Bad Request", "the offer isn't text");
            };
            // Without a password only what the state lists: `HOST:PORT` reached what this
            // machine keeps to itself.
            if st.cfg.open_viewer() {
                let (name, _) = source_and_channel(&source);
                let known = st
                    .browser
                    .as_ref()
                    .is_some_and(|b| b.sources().iter().any(|s| s.name == name));
                if !known || st.keeps_out(name) {
                    return err("404 Not Found", "no such source");
                }
            }
            match start_session(st, &source, sdp, r.peer) {
                Ok((id, answer)) => Response::new("201 Created", "application/sdp", answer)
                    .with("Location", &format!("/whep/session/{id}")),
                Err(e) => err("400 Bad Request", &e.to_string()),
            }
        }
        // A viewer's playback, for the log: of a session that runs, from the address that
        // asked for it, so often. (Anyone could fill the log.)
        ("POST", "/api/v1/report") => {
            match may_report(&mut st.sessions.lock_ok(), r.peer, Instant::now()) {
                Some(true) => {}
                Some(false) => {
                    return err("429 Too Many Requests", "a report was taken just now");
                }
                None => return err("404 Not Found", "no session from this address"),
            }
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
                s.stop.store(true, Ordering::Relaxed);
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
    // Unguessable: the id is all it takes to end a viewer's session.
    let id = idn_open_protocol::random::token_hex(16);
    let stop = Arc::new(AtomicBool::new(false));
    let Some(connected) = take_place(&st.sessions, st.cfg.places(), &id, &stop, peer) else {
        return Err(io::Error::other(if listening {
            "too many listeners"
        } else {
            "too many viewers"
        }));
    };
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
    // outside it, and phones got the page but no sound or picture), the same one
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
    let pwd =
        sdp_pwd(&answer).ok_or_else(|| io::Error::other("an answer without its ICE password"))?;
    // One queue for the session: its source's packets, and (from the shared socket's
    // reader) what the viewer sends.
    let (tx, rx) = sync_channel::<Wake>(256);
    if !udp.routes.lock_ok().add(&ufrag, pwd, tx.clone()) {
        return Err(io::Error::other("a session with the same ICE ufrag runs"));
    }
    // Off the shared socket when the session ends, however it ends.
    let on_socket = OnSocket { udp, ufrag };
    let feed = feed_for(st, source, tx, peer)?;
    feed.keyframe.store(true, Ordering::Relaxed);
    let (st2, id2, name) = (st.clone(), id.clone(), source.to_owned());
    std::thread::Builder::new()
        .name("idn-whep".into())
        .spawn(move || {
            log(&format!("{peer} watching {name}"));
            let why = match run_session(rtc, &on_socket.udp, local, rx, &feed, &stop, &connected) {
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

/// Whether a playback report from `peer` is taken at `now`, and counted: one of its
/// sessions hasn't had one for [`REPORT_EVERY`]. `None`: no session of its runs.
fn may_report(sessions: &mut HashMap<String, Session>, peer: IpAddr, now: Instant) -> Option<bool> {
    let mut any = None;
    for s in sessions
        .values_mut()
        .filter(|s| s.peer == peer && !s.stop.load(Ordering::Relaxed))
    {
        if s.reported
            .is_none_or(|t| now.saturating_duration_since(t) >= REPORT_EVERY)
        {
            s.reported = Some(now);
            return Some(true);
        }
        any = Some(false);
    }
    any
}

/// A session's place (`id`, ended by `stop`, asked for by `peer`) taken among `sessions` if
/// one of `places` is free (this machine's own count among all only: a proxy here brings
/// everyone's): the flag to set once it is connected. Counted and taken under one lock, so offers that come together
/// can't all pass the count (counted, then added later under another).
fn take_place(
    sessions: &Mutex<HashMap<String, Session>>,
    places: Places,
    id: &str,
    stop: &Arc<AtomicBool>,
    peer: IpAddr,
) -> Option<Arc<AtomicBool>> {
    let mut s = sessions.lock_ok();
    if s.len() >= places.all {
        return None;
    }
    if !peer.to_canonical().is_loopback() {
        let key = address_key(peer);
        let (mut its, mut unconnected) = (0, 0);
        for x in s.values().filter(|x| address_key(x.peer) == key) {
            its += 1;
            unconnected += usize::from(!x.connected.load(Ordering::Relaxed));
        }
        if its >= places.each || unconnected >= places.unconnected {
            return None;
        }
    }
    let connected = Arc::new(AtomicBool::new(false));
    let session = Session {
        stop: stop.clone(),
        peer,
        connected: connected.clone(),
        reported: None,
    };
    s.insert(id.to_owned(), session);
    Some(connected)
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
/// whether it was ended. It sends from `udp`, whose address on this side is `local`, and
/// sets `is_connected` once the browser is.
fn run_session(
    mut rtc: Rtc,
    udp: &SharedUdp,
    local: SocketAddr,
    rx: Receiver<Wake>,
    feed: &Feed,
    stop: &AtomicBool,
    is_connected: &AtomicBool,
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
                    Event::Connected => {
                        connected = true;
                        is_connected.store(true, Ordering::Relaxed);
                    }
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
/// it, so it can't stop the feed between the two (a viewer given a feed
/// just let go got its answer and then nothing). A new one over [`MAX_FEEDS`]: refused.
/// Its thread can't be started: an error, and no feed is left behind.
fn feed_for(
    st: &Arc<State>,
    source: &str,
    viewer: SyncSender<Wake>,
    peer: IpAddr,
) -> io::Result<Arc<Feed>> {
    feed_in(&mut st.feeds.lock_ok(), source, viewer, peer, |f| {
        let (st, f, name) = (st.clone(), f.clone(), source.to_owned());
        std::thread::Builder::new()
            .name("idn-whep-feed".into())
            .spawn(move || {
                if let Err(e) = run_feed(&st, &name, &f) {
                    log(&format!("{name}: {e}"));
                }
                f.stop.store(true, Ordering::Relaxed);
            })
            .map(drop)
    })
}

/// [`feed_for`] among `feeds` (locked by the caller), a new feed's thread started by
/// `start` for the viewer at `peer`: one that didn't start isn't added. (It was added first, and the failure was a
/// panic with the feeds locked.)
fn feed_in(
    feeds: &mut HashMap<String, Arc<Feed>>,
    source: &str,
    viewer: SyncSender<Wake>,
    peer: IpAddr,
    start: impl FnOnce(&Arc<Feed>) -> io::Result<()>,
) -> io::Result<Arc<Feed>> {
    if let Some(f) = feeds
        .get(source)
        .filter(|f| !f.stop.load(Ordering::Relaxed))
    {
        f.viewers.lock_ok().push(viewer);
        *f.last_viewer.lock_ok() = Instant::now();
        return Ok(f.clone());
    }
    // The sources watched counted under the lock the new one is added under (
    // offers for new sources that came together all passed the count before).
    let live = feeds
        .values()
        .filter(|f| !f.stop.load(Ordering::Relaxed))
        .count();
    let by = address_key(peer);
    let its = feeds
        .values()
        .filter(|f| f.by == by && !f.stop.load(Ordering::Relaxed))
        .count();
    if live >= MAX_FEEDS || (its >= MAX_FEEDS_EACH && !by.is_loopback()) {
        return Err(io::Error::other("too many sources watched at once"));
    }
    let f = Arc::new(Feed {
        viewers: Mutex::new(vec![viewer]),
        keyframe: AtomicBool::new(true),
        stop: AtomicBool::new(false),
        last_viewer: Mutex::new(Instant::now()),
        by,
    });
    start(&f)?;
    feeds.insert(source.to_owned(), f.clone());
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

/// Whether `ev` is a picture or sound of the source.
fn is_media(ev: &InputEvent) -> bool {
    matches!(
        ev,
        InputEvent::Video(_)
            | InputEvent::Compressed(_)
            | InputEvent::Audio(_)
            | InputEvent::CompressedAudio(_)
    )
}

/// How long a source that required encryption is left out before it is asked again.
const KEPT_OUT: Duration = Duration::from_secs(600);

impl State {
    /// Whether `name` refused this viewer for want of encryption, not long ago.
    fn keeps_out(&self, name: &str) -> bool {
        let mut k = self.kept_out.lock_ok();
        k.retain(|_, at| at.elapsed() < KEPT_OUT);
        k.contains_key(name)
    }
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
    let open = |pass_through: bool| {
        Input::open(InputConfig {
            discovery_server: st.cfg.discovery_server.clone(),
            secure: st.cfg.identity(),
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
            codec: (pass_through && !listening).then(|| {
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
        })
    };
    let mut input = open(true)?;
    // The source's own H.264 passed on; off once its pictures turn out to be in colours a
    // browser doesn't show right.
    let mut passing = true;
    let mut receiving = false;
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
        if !receiving && is_media(&ev) {
            receiving = true;
            log(&format!("{name}: receiving"));
        }
        match ev {
            // A source that requires encryption, and no identity to receive it with: it
            // isn't shown (it was listed, and a watcher was answered as if it came).
            InputEvent::Error(e)
                if st.cfg.identity().is_none()
                    && e.contains(idn_open_protocol::secure::REQUIRES) =>
            {
                st.kept_out
                    .lock_ok()
                    .insert(name.to_owned(), Instant::now());
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "it requires encryption: not shown (--password, or --share-secured)",
                ));
            }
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
                    color: v.rgb,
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
            // The source's own H.264 in other colours (BT.601, HDR): taken as pictures
            // instead from here on, converted and encoded here. (An NDI|HX source has only
            // its H.264: it still comes so, and goes on as it is below.)
            InputEvent::Compressed(c)
                if passing
                    && c.codec == Codec::H264
                    && !plain_colour(c.header.metadata.as_deref()) =>
            {
                passing = false;
                log(&format!("{name}: not BT.709 SDR: converted for browsers"));
                input = open(false)?;
                f.keyframe.store(true, Ordering::Relaxed);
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

/// Whether a picture's metadata says BT.709 SDR, or nothing (which means the same).
fn plain_colour(metadata: Option<&str>) -> bool {
    let mut c = idn_open_protocol::ext::ColorInfo::default();
    c.apply_frame_metadata(metadata);
    c.ndi_color_info().is_none()
}

/// The least a viewer's picture is sent at, bits a second.
const MIN_BITRATE: u64 = 800_000;

/// Opus packets' length, ms (48 samples a millisecond at 48 kHz).
const OPUS_FRAME_MS: u32 = 20;

#[cfg(test)]
mod tests;
