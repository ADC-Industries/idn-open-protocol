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
use crate::opus_feed::source_and_channel;
use idn_common::sync::LockOk as _;
use idn_open_protocol::access::limits::address_key;
use idn_open_protocol::discovery::{Browser, BrowserConfig};
use idn_web::{Handler, PasswordGate, serve};
use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use str0m::media::MediaTime;

mod feed;
mod http;
mod session;
mod udp;
use http::handle;
use udp::SharedUdp;

/// The default port of the viewing server (WHEP).
pub const DEFAULT_PORT: u16 = idn_common::ports::VIEW;

/// The default port of the listening server (WHEP).
pub const LISTEN_PORT: u16 = idn_common::ports::LISTEN;

/// Viewers at once.
const MAX_SESSIONS: usize = 64;
/// Listeners at once (sound only: a thread and 64 kbit/s each).
const MAX_LISTENERS: usize = 500;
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
    /// The Discovery Server to list sources from; `None`: the IDN Node's when `secure` has its
    /// membership (followed as it changes), else mDNS.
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
            secure: cfg.secure.clone(),
            mdns_fallback: None,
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

#[cfg(test)]
mod tests;
