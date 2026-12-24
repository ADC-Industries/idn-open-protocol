//! The site link (roadmap R.18, spec/extensions/idn-remote.md): a remote site's sources
//! at the main site and the main site's at the remote one. It crosses the internet on the
//! remote machine's link to the Site Manager (the site's one door, idn-node.md §N.14.2): the IDN Node at
//! the remote end and the Site Manager at the main one hand it to `idn link` on loopback.
//!
//! Both ends run the same session. Each tells the other which of its sources may cross
//! (its catalogue, X.3); the other offers each as an ordinary IDN source under its own
//! name (`HOST (name)`), and asks for it once a receiver there connects. The end that
//! has the source receives it, encodes it on its GPU at the link's bit rate (NDI|HX
//! sources cross as they are), and sends it on a stream of its own; the far end decodes
//! it for SpeedHQ receivers and passes the H.264/HEVC on as it is to receivers that take
//! it (`codec/1`). Sound crosses as 24-bit samples.
//!
//! ```no_run
//! # fn run(s: idn_ffmpeg::sitelink::LinkSettings, ff: std::sync::Arc<idn_ffmpeg::Ffmpeg>) -> std::io::Result<()> {
//! use idn_ffmpeg::sitelink::{Gateway, RemoteLink};
//! // The main site: the Site Manager hands it each remote end's link (idn-node.md §N.14.2).
//! let gateway = Gateway::serve_local("127.0.0.1:0".parse().unwrap(), "token".into(), s.clone(), ff.clone())?;
//! // A remote site: through its IDN Node's relay to the Site Manager.
//! let remote = RemoteLink::connect_via("127.0.0.1:29299".parse().unwrap(), "token".into(), s, ff);
//! # Ok(()) }
//! ```

use crate::Ffmpeg;
use idn_common::backoff::Backoff;
use idn_common::sync::LockOk as _;
use idn_open_protocol::api::{
    AudioBlock, Output, OutputConfig, PlanarFrame, Publisher, PublisherConfig,
};
use idn_open_protocol::codec::{
    Codec, CodedPicture, DecoderFactory, EncoderFactory, VideoDecoder, bitrate_for,
};
use idn_open_protocol::discovery::{Browser, BrowserConfig, groups_match};
use idn_open_protocol::input::{ConnectionState, Input, InputConfig, InputEvent};
use idn_open_protocol::link::{Handoff, LinkConfig, SITE_MEDIA, SITE_TRUST, SiteConn, SiteSend};
use idn_open_protocol::secure::SecureConfig;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

mod wire;
use wire::*;

mod direct;
mod media;
mod offers;
pub use direct::DIRECT_MBPS;
mod rate;
mod video;

/// A hand-off's first line is read within this.
const HANDOFF_WAIT: Duration = Duration::from_secs(5);

/// Bit rate reserved for a stream before its picture size is known (1080p).
const FIRST_RESERVE: u64 = 8_000_000;
/// A source one side refused (it can't send it, or can't decode it) is tried again after
/// this.
const REFUSED_RETRY: Duration = idn_open_protocol::link::site_media::REFUSED_WAIT;
/// How long a refusal stays in the status when it isn't said again: over two tries.
const REFUSED_KEPT: Duration = Duration::from_secs(75);
/// The most refusals kept.
const REFUSED_MOST: usize = 256;
/// Sound packets that can't be decoded are logged at most this often a stream.
const DECODE_LOG_EVERY: Duration = Duration::from_secs(60);
/// How often a source that never opens the link's encoder (sound alone, NDI|HX as it
/// came) has its reservation set to what it sent.
const RESERVE_EVERY: Duration = Duration::from_secs(2);
/// Such a source's reservation: what it sent, this many percent (its peaks)…
const CARRIED_HEADROOM_PCT: u64 = 125;
/// …and at least this, bits a second.
const MIN_CARRIED: u64 = 250_000;
/// The lowest bit rate a video stream is given when the link is nearly full.
const MIN_VIDEO: u64 = 1_500_000;
/// The least a picture is encoded at, however full the link, bits a second (scaled by
/// its size from 1 Mbit/s at 1080p).
const MIN_BITRATE: u64 = 300_000;

/// How a link end runs.
#[derive(Clone)]
pub struct LinkSettings {
    /// The link's bandwidth each way, Mbit/s (X.4; default 40, for an upload of 50+).
    pub limit_mbps: f64,
    /// The groups whose sources cross (default `public`).
    pub groups: Vec<String>,
    /// This site's Discovery Server, where the far side's sources are registered and
    /// this side's are found; `None`: mDNS.
    pub discovery_server: Option<String>,
    /// This machine's site identity (`secure/2`): the link's and the sources'.
    pub secure: SecureConfig,
    /// This machine's link key.
    pub link: LinkConfig,
    /// The codec video crosses in (H.264 by default: every GPU decodes it).
    pub codec: Codec,
    /// 1080p's bit rate across the link, Mbit/s (default 8; scaled by picture area).
    pub mbps_1080p: f64,
    /// Remote link: the TCP port of the campus Discovery Server it runs (discovery for
    /// the campus, trust relayed to the main site, the site announced on the campus's
    /// LAN); `None`: none (default 5959).
    pub campus_server: Option<u16>,
    /// How sound crosses (X.12.8).
    pub sound: SoundCoding,
    /// A remote end takes a source straight from its machine (a hole punched between
    /// the two; idn-link.md §L.4.6), at full quality, when the link's limit is at least
    /// this many Mbit/s; else, or when no path can be made, the link's copy. `None`: never
    /// (the main site's end; `idn link connect --direct off`).
    pub direct_mbps: Option<f64>,
    /// mDNS as well as `discovery_server`: this side's sources are found on both, and the
    /// far side's announced on both. A remote end whose server is its own campus server
    /// sets it: its machine's programs, with no server of their own, announce and look on
    /// mDNS, so a sender there was never offered and the main site's sources were found
    /// only on the campus server (a lab check).
    pub mdns_too: bool,
}

/// How a source's sound crosses the link (X.12.8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SoundCoding {
    /// 24-bit samples while the link has room; Opus once it is tight: a limit under
    /// 20 Mbit/s, or the video lowered to fit (adaptation). Stereo 48 kHz sound only;
    /// other sound always as samples.
    #[default]
    Auto,
    /// Always as 24-bit samples (about 2.3 Mbit/s for stereo).
    Pcm,
    /// Always Opus where it can (stereo 48 kHz, about 128 kbit/s; the far side's hello
    /// says it decodes Opus).
    Opus,
}

impl SoundCoding {
    /// From `auto`, `pcm` or `opus`.
    pub fn from_name(s: &str) -> Option<Self> {
        match s {
            "auto" => Some(SoundCoding::Auto),
            "pcm" => Some(SoundCoding::Pcm),
            "opus" => Some(SoundCoding::Opus),
            _ => None,
        }
    }
}

/// A link under this is tight: its sound goes as Opus (`SoundCoding::Auto`).
const TIGHT_MBPS: f64 = 20.0;

impl LinkSettings {
    /// The defaults for this machine's identity.
    pub fn new(secure: SecureConfig) -> Self {
        LinkSettings {
            limit_mbps: 40.0,
            groups: vec!["public".into()],
            discovery_server: None,
            campus_server: Some(idn_open_protocol::discovery::ds::DEFAULT_PORT),
            secure,
            link: LinkConfig::default(),
            codec: Codec::H264,
            mbps_1080p: 8.0,
            sound: SoundCoding::Auto,
            direct_mbps: None,
            mdns_too: false,
        }
    }

    /// Where this side's sources are looked for: the Discovery Server (else mDNS), and
    /// mDNS too with `mdns_too`.
    fn browser_configs(&self) -> Vec<BrowserConfig> {
        let mut v = vec![BrowserConfig {
            interface: None,
            discovery_server: self.discovery_server.clone(),
        }];
        if self.mdns_too && self.discovery_server.is_some() {
            v.push(BrowserConfig::default());
        }
        v
    }
}

/// One link's state, for the panels and the command line (X.8).
#[derive(Debug, Clone, Default)]
pub struct LinkStatus {
    /// The far end's name (from its site certificate) and address.
    pub peer: String,
    /// Connected now.
    pub connected: bool,
    /// What happened last (connecting, refused, lost, …).
    pub note: String,
    /// Round trip, ms.
    pub rtt_ms: f64,
    /// Bandwidth in use each way, Mbit/s, and the limit.
    pub out_mbps: f64,
    pub in_mbps: f64,
    pub limit_mbps: f64,
    /// Sources sent across now.
    pub sending: Vec<String>,
    /// The far side's sources offered here, and those being received.
    pub offered: Vec<String>,
    pub receiving: Vec<String>,
    /// Lost bytes over the last 2 s, %.
    pub loss_pct: f64,
    /// The video's bit rate as a share of its target now (adaptation, X.12.4), %.
    pub video_pct: u32,
    /// Sources that don't come across, with why: those the far side won't send, those
    /// this side can't decode, and those sent that the far side can't decode.
    pub refused: Vec<(String, String)>,
    /// The far side's pictures that couldn't be decoded here since the link connected, also
    /// those of a video said in `refused` (its errors are logged no more).
    pub video_errors: u64,
}

impl LinkStatus {
    /// As JSON, for the Node's report and the Site Manager (X.12.5).
    pub fn to_json(&self) -> serde_json::Value {
        json!({
            "peer": self.peer, "connected": self.connected, "note": self.note,
            "rtt_ms": self.rtt_ms, "out_mbps": self.out_mbps, "in_mbps": self.in_mbps, "limit_mbps": self.limit_mbps,
            "sending": self.sending, "offered": self.offered.len(), "receiving": self.receiving,
            "loss_pct": self.loss_pct, "video_pct": self.video_pct,
            "refused": self.refused.iter().map(|(source, why)| json!({"source": source, "why": why})).collect::<Vec<_>>(),
            "video_errors": self.video_errors,
        })
    }
}

/// Names this machine offers on behalf of a far site: never sent back across.
fn offered_here() -> &'static Mutex<HashSet<String>> {
    static S: std::sync::OnceLock<Mutex<HashSet<String>>> = std::sync::OnceLock::new();
    S.get_or_init(Default::default)
}

fn log(m: &str) {
    idn_open_protocol::log::log(&format!("site link: {m}"));
}

/// `HOST (name)` → (`HOST`, `name`).
fn split_name(full: &str) -> Option<(&str, &str)> {
    let (host, rest) = full.split_once(" (")?;
    Some((host, rest.strip_suffix(')')?))
}

/// The main site's end: takes the remote ends' links the Site Manager hands it (idn-node.md §N.14.2).
pub struct Gateway {
    port: u16,
    stop: Arc<AtomicBool>,
    sessions: Arc<Mutex<Vec<Arc<Session>>>>,
}

impl Gateway {
    /// Listens on loopback `addr` (port 0: any) for hand-offs carrying `token`.
    pub fn serve_local(
        addr: SocketAddr,
        token: String,
        settings: LinkSettings,
        ff: Arc<Ffmpeg>,
    ) -> io::Result<Gateway> {
        let l = std::net::TcpListener::bind(addr)?;
        let port = l.local_addr()?.port();
        l.set_nonblocking(true)?;
        let sessions: Arc<Mutex<Vec<Arc<Session>>>> = Default::default();
        let stop = Arc::new(AtomicBool::new(false));
        let settings = Arc::new(settings);
        let (list, halt) = (sessions.clone(), stop.clone());
        std::thread::Builder::new()
            .name("idn-site-gateway".into())
            .spawn(move || {
                while !halt.load(Ordering::Relaxed) {
                    let Some((mut tcp, from)) = idn_common::net::accept_or_wait(&l) else {
                        continue;
                    };
                    let (settings, ff, list, token) =
                        (settings.clone(), ff.clone(), list.clone(), token.clone());
                    std::thread::spawn(move || {
                        let _ = tcp.set_nonblocking(false);
                        let h = match Handoff::read_from(&mut tcp, HANDOFF_WAIT) {
                            Ok(h)
                                if from.ip().is_loopback()
                                    && h.token_is(&token)
                                    && h.service == SITE_MEDIA =>
                            {
                                h
                            }
                            Ok(_) => return log("a hand-off refused: not ours"),
                            Err(e) => return log(&format!("a hand-off: {e}")),
                        };
                        let peer = h.peer(from);
                        let conn = match SiteConn::over_tcp(tcp, false, h.name, h.fingerprint, peer)
                        {
                            Ok(c) => c,
                            Err(e) => return log(&format!("a hand-off: {e}")),
                        };
                        log(&format!("{} connected from {}", conn.peer_name, conn.peer));
                        let s = Arc::new(Session::new(conn, settings, ff));
                        list.lock_ok().push(s.clone());
                        let why = s.run(false);
                        log(&format!("{}: {why}", s.conn.peer_name));
                        list.lock_ok().retain(|x| !Arc::ptr_eq(x, &s));
                    });
                }
            })?;
        Ok(Gateway {
            port,
            stop,
            sessions,
        })
    }

    /// The loopback TCP port listened on.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// The links connected now.
    pub fn status(&self) -> Vec<LinkStatus> {
        self.sessions.lock_ok().iter().map(|s| s.status()).collect()
    }
}

impl Gateway {
    /// Closes every link, telling the remote sites (they reconnect when it is back).
    pub fn close(&self) {
        self.stop.store(true, Ordering::Relaxed);
        for s in self.sessions.lock_ok().drain(..) {
            s.stop.store(true, Ordering::Relaxed);
            s.conn.close("the gateway stopped");
        }
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        self.close();
    }
}

/// A remote site's end: reaches the main site's gateway through its IDN Node's relay
/// and stays connected, reconnecting by itself (back-off to a minute).
pub struct RemoteLink {
    _campus: Option<idn_open_protocol::discovery::DiscoveryServer>,
    stop: Arc<AtomicBool>,
    current: Arc<Mutex<Option<Arc<Session>>>>,
    status: Arc<Mutex<LinkStatus>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl RemoteLink {
    /// Connects through the IDN Node's relay on loopback `via`, with its `token`.
    pub fn connect_via(
        via: SocketAddr,
        token: String,
        mut settings: LinkSettings,
        ff: Arc<Ffmpeg>,
    ) -> RemoteLink {
        let stop = Arc::new(AtomicBool::new(false));
        let addr = "the main site".to_owned();
        let campus = settings
            .campus_server
            .and_then(|port| campus_server(via, &token, port, &settings.secure, &stop));
        // The campus's sources are found, and the main site's offered, on its server; and
        // on mDNS too, where this machine's own programs are (its Node gave no server).
        if let Some(c) = &campus
            && settings.discovery_server.is_none()
        {
            settings.discovery_server = Some(format!("127.0.0.1:{}", c.port()));
            settings.mdns_too = true;
        }
        let current: Arc<Mutex<Option<Arc<Session>>>> = Default::default();
        let status = Arc::new(Mutex::new(LinkStatus {
            peer: addr.to_owned(),
            note: "connecting".into(),
            limit_mbps: settings.limit_mbps,
            ..Default::default()
        }));
        let thread = {
            let (stop, current, status, addr) = (
                stop.clone(),
                current.clone(),
                status.clone(),
                addr.to_owned(),
            );
            let settings = Arc::new(settings);
            std::thread::Builder::new()
                .name("idn-site-link".into())
                .spawn(move || {
                    // Waits of 2 s, doubling to 60 s; `fails` paces the log.
                    let mut backoff = Backoff::new(Duration::from_secs(2), Duration::from_secs(60));
                    let mut fails = 0u32;
                    while !stop.load(Ordering::Relaxed) {
                        let r = handoff(via, &token, SITE_MEDIA).and_then(|tcp| {
                            SiteConn::over_tcp(tcp, true, addr.clone(), String::new(), via)
                        });
                        let wait = match r {
                            Ok(conn) => {
                                log(&format!("connected to {} at {}", conn.peer_name, conn.peer));
                                let s = Arc::new(Session::new(conn, settings.clone(), ff.clone()));
                                *current.lock_ok() = Some(s.clone());
                                // Closed while it connected (close() found none to end):
                                // ended here, not run on with nobody to stop it.
                                if stop.load(Ordering::Relaxed) {
                                    *current.lock_ok() = None;
                                    break;
                                }
                                let started = Instant::now();
                                let why = s.run(true);
                                *current.lock_ok() = None;
                                log(&format!("{why}; reconnecting"));
                                status.lock_ok().note = format!("lost: {why}");
                                // A link that held a while starts the back-off again;
                                // one refused at once (no gateway) backs off.
                                let held = started.elapsed();
                                if held > Duration::from_secs(60) {
                                    fails = 0;
                                    backoff.reset();
                                }
                                fails += 1;
                                let grown = backoff.next();
                                if held < Duration::from_secs(10) {
                                    grown
                                } else {
                                    Duration::from_secs(1)
                                }
                            }
                            Err(e) => {
                                fails += 1;
                                status.lock_ok().note = e.to_string();
                                if fails <= 3 || fails.is_multiple_of(10) {
                                    log(&format!("{addr}: {e}"));
                                }
                                backoff.next()
                            }
                        };
                        let until = Instant::now() + wait;
                        while Instant::now() < until && !stop.load(Ordering::Relaxed) {
                            std::thread::sleep(Duration::from_millis(100));
                        }
                    }
                })
                .expect("thread")
        };
        RemoteLink {
            _campus: campus,
            stop,
            current,
            status,
            thread: Some(thread),
        }
    }

    /// The link's state.
    pub fn status(&self) -> LinkStatus {
        match &*self.current.lock_ok() {
            Some(s) => s.status(),
            None => self.status.lock_ok().clone(),
        }
    }
}

impl RemoteLink {
    /// Closes the link for good, telling the gateway.
    pub fn close(&self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(s) = self.current.lock_ok().take() {
            s.stop.store(true, Ordering::Relaxed);
            s.conn.close("the remote link stopped");
        }
    }
}

impl Drop for RemoteLink {
    fn drop(&mut self) {
        self.close();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// A hand-off connection for `service` to the IDN Node's relay at `via`.
fn handoff(via: SocketAddr, token: &str, service: &str) -> io::Result<std::net::TcpStream> {
    let mut tcp = std::net::TcpStream::connect_timeout(&via, HANDOFF_WAIT)?;
    Handoff {
        token: token.to_owned(),
        service: service.to_owned(),
        ..Default::default()
    }
    .write_to(&mut tcp)?;
    Ok(tcp)
}

/// The campus Discovery Server (X.12.2): discovery answered here, trust connections
/// relayed to the main site's authority through the IDN Node's relay at `via` (the
/// machine link), and the site announced on the campus's LAN (so its machines find it
/// and join by themselves).
fn campus_server(
    via: SocketAddr,
    token: &str,
    port: u16,
    secure: &SecureConfig,
    stop: &Arc<AtomicBool>,
) -> Option<idn_open_protocol::discovery::DiscoveryServer> {
    let (t, sec) = (token.to_owned(), secure.clone());
    let relay: Arc<dyn Fn(std::net::TcpStream, Vec<u8>) + Send + Sync> =
        Arc::new(move |tcp, hello| {
            if let Err(e) = relay_trust(via, &t, &sec, tcp, &hello) {
                log(&format!("trust relay: {e}"));
            }
        });
    let ds = match idn_open_protocol::discovery::DiscoveryServer::start_with_relay(port, relay) {
        Ok(d) => d,
        Err(e) => {
            log(&format!(
                "campus Discovery Server on TCP {port}: {e} (another one runs there? then it is the campus's)"
            ));
            return None;
        }
    };
    log(&format!(
        "campus Discovery Server on TCP {}; joining and membership go to the main site through the link",
        ds.port()
    ));
    // The site CA (fingerprint): this machine's own membership's.
    let ca = secure
        .site
        .as_ref()
        .and_then(|e| e.creds())
        .map(|c| c.anchor.ca_fp.clone());
    let (stop, p) = (stop.clone(), ds.port());
    match ca {
        Some(ca) => {
            std::thread::spawn(move || {
                match idn_open_protocol::discovery::site::SiteAnnouncer::start(p, &ca) {
                    Ok(ann) => {
                        log("the site announced on the campus's network");
                        // Kept until the link stops.
                        while !stop.load(Ordering::Relaxed) {
                            std::thread::sleep(Duration::from_millis(500));
                        }
                        drop(ann);
                    }
                    Err(e) => log(&format!("announcing the site: {e}")),
                }
            });
        }
        None => log("the site isn't announced on the campus's network: no site membership here"),
    }
    Some(ds)
}

/// One trust connection (its `hello` read, without its NUL) carried to the main site's
/// authority through the IDN Node's relay at `via`, until either side closes. The hello
/// goes on vouched for with this machine's site credentials: the campus machine's
/// address, signed, stands in for the relay's at the authority (§E.10.10).
fn relay_trust(
    via: SocketAddr,
    token: &str,
    secure: &SecureConfig,
    tcp: std::net::TcpStream,
    hello: &[u8],
) -> io::Result<()> {
    use idn_open_protocol::trust::proto::{unvouched, vouched};
    use std::io::Write as _;
    let said = std::str::from_utf8(hello)
        .ok()
        .and_then(idn_open_protocol::xml::parse)
        .filter(|e| e.name == "idn_trust")
        .ok_or_else(|| io::Error::other("not a trust connection"))?;
    let from = tcp.peer_addr()?.ip();
    let relayed = match secure.site.as_ref().and_then(|e| e.creds()) {
        Some(c) => vouched(&said, &c.key, &c.cert_der, from).unwrap_or_else(|e| {
            log(&format!(
                "couldn't vouch for a trust connection's address ({e})"
            ));
            unvouched(&said)
        }),
        None => unvouched(&said),
    };
    let mut up = handoff(via, token, SITE_TRUST)?;
    up.write_all(relayed.to_xml().as_bytes())?;
    up.write_all(&[0])?;
    let (mut up_r, mut down_w) = (up.try_clone()?, tcp.try_clone()?);
    let (mut down_r, mut up_w) = (tcp, up);
    let t = std::thread::spawn(move || {
        let _ = std::io::copy(&mut down_r, &mut up_w);
        let _ = up_w.shutdown(std::net::Shutdown::Write);
    });
    let _ = std::io::copy(&mut up_r, &mut down_w);
    let _ = down_w.shutdown(std::net::Shutdown::Write);
    let _ = t.join();
    Ok(())
}

/// A `want` message's size and one-in-N, as taken.
fn want_of(v: &Value) -> Ask {
    let side = |i: usize| v["size"][i].as_u64().and_then(|x| u32::try_from(x).ok());
    let every = v["every"]
        .as_u64()
        .map(|n| n.min(u64::from(u32::MAX)) as u32);
    ask_taken(side(0).zip(side(1)), every)
}

/// A source sent across.
struct Sub {
    stop: Arc<AtomicBool>,
    /// Bits a second reserved for it.
    reserved: Arc<AtomicU64>,
    /// The far end asked for a keyframe.
    keyframe: Arc<AtomicBool>,
    /// What the far side's receivers send the source: tally, metadata (PTZ…), X.12.3.
    back: Arc<Mutex<Vec<Back>>>,
    /// What the far end wants it as (`want`), and whether that is still to be taken up.
    want: Arc<Mutex<(Ask, bool)>>,
}

/// From a far receiver to the real source.
enum Back {
    Tally(bool, bool),
    Meta(String),
}

/// A far source offered here.
struct Offer {
    output: Arc<Output>,
    /// The source's address at the far end (for a direct path), as its catalogue said.
    to: Option<SocketAddr>,
    /// Fed straight from the source's machine now (stopped by setting it).
    direct: Option<Arc<AtomicBool>>,
    /// The last direct feed failed then (the link's copy used meanwhile).
    direct_failed: Arc<Mutex<Option<Instant>>>,
    /// Its receivers' tally as last told to the far end.
    tally: (bool, bool),
    subscribed: bool,
    unused_since: Option<Instant>,
    /// Refused by the far end: not asked again before then.
    retry_at: Option<Instant>,
    receiving: Arc<AtomicBool>,
}

impl Drop for Offer {
    /// A far source no longer offered here (gone from the catalogue, the link ended): its
    /// direct feed stops with it.
    fn drop(&mut self) {
        if let Some(d) = &self.direct {
            d.store(true, Ordering::Relaxed);
        }
    }
}

/// Why sources don't come across, each with when it was last said: a source refused is
/// tried again every [`REFUSED_RETRY`], so one not said again for [`REFUSED_KEPT`] is over.
#[derive(Default)]
struct Refusals(Vec<(String, String, Instant)>);

impl Refusals {
    /// `source` refused for `why`; whether that is news.
    fn said(&mut self, source: &str, why: &str, now: Instant) -> bool {
        let news = !self
            .at(now)
            .iter()
            .any(|(s, w)| (s.as_str(), w.as_str()) == (source, why));
        self.0
            .retain(|r| r.0 != source && now.saturating_duration_since(r.2) < REFUSED_KEPT);
        if self.0.len() < REFUSED_MOST {
            self.0.push((source.to_owned(), why.to_owned(), now));
        }
        news
    }

    fn over(&mut self, source: &str) {
        self.0.retain(|r| r.0 != source);
    }

    /// Those that hold at `now`, by source.
    fn at(&self, now: Instant) -> Vec<(String, String)> {
        let mut l: Vec<_> = self
            .0
            .iter()
            .filter(|r| now.saturating_duration_since(r.2) < REFUSED_KEPT)
            .map(|r| (r.0.clone(), r.1.clone()))
            .collect();
        l.sort();
        l
    }
}

/// A catalogue: each source's name → what was found of it.
type Catalogue = HashMap<String, Listed>;

/// A source in this side's catalogue.
#[derive(Debug, Clone, PartialEq)]
struct Listed {
    groups: Vec<String>,
    /// Its address, for a direct path from the far end.
    at: Option<String>,
    /// Where it was found: this Discovery Server, or `None` for mDNS. The source is
    /// received from the same place when the far end asks for it: a remote end looking
    /// on its campus server and mDNS found its machine's own senders on mDNS only, and
    /// looked for them on the campus server (a lab check).
    server: Option<String>,
}

/// One connected link, the same at both ends.
struct Session {
    conn: SiteConn,
    settings: Arc<LinkSettings>,
    ff: Arc<Ffmpeg>,
    ctl: Mutex<Option<SiteSend>>,
    stop: AtomicBool,
    subs: Mutex<HashMap<String, Sub>>,
    offers: Mutex<HashMap<String, Offer>>,
    publishers: Mutex<HashMap<String, Publisher>>,
    /// Our catalogue as last sent.
    catalogue: Mutex<Catalogue>,
    received: AtomicU64,
    rates: Mutex<(Instant, u64, u64, f64, f64)>,
    /// Adaptation (X.12.4): the video bit rate as a share of each stream's target, in %,
    /// and whether a picture's send blocked lately (the link's back-pressure).
    scale: std::sync::atomic::AtomicU32,
    blocked: AtomicBool,
    /// Bytes sent and lost at the last measurement, the loss then (%), clean since.
    adapt: Mutex<(u64, u64, f64, Option<Instant>)>,
    /// The far side decodes Opus sound (its hello said so; X.12.8).
    far_opus: AtomicBool,
    /// The far side takes AAC as it came (its hello said so): an NDI|HX source's sound
    /// crosses as AAC, as its video crosses as it came, not decoded and coded again.
    far_aac: AtomicBool,
    refusals: Mutex<Refusals>,
    /// [`LinkStatus::video_errors`].
    video_errors: AtomicU64,
}

impl Session {
    fn new(conn: SiteConn, settings: Arc<LinkSettings>, ff: Arc<Ffmpeg>) -> Self {
        Session {
            conn,
            settings,
            ff,
            ctl: Mutex::new(None),
            stop: AtomicBool::new(false),
            subs: Default::default(),
            offers: Default::default(),
            publishers: Default::default(),
            catalogue: Default::default(),
            received: AtomicU64::new(0),
            rates: Mutex::new((Instant::now(), 0, 0, 0.0, 0.0)),
            scale: std::sync::atomic::AtomicU32::new(100),
            blocked: AtomicBool::new(false),
            adapt: Mutex::new((0, 0, 0.0, None)),
            far_opus: AtomicBool::new(false),
            far_aac: AtomicBool::new(false),
            refusals: Default::default(),
            video_errors: AtomicU64::new(0),
        }
    }

    fn send_ctl(&self, v: Value) {
        if let Some(s) = self.ctl.lock_ok().as_mut()
            && s.send(v.to_string().as_bytes()).is_err()
        {
            self.stop.store(true, Ordering::Relaxed);
        }
    }

    /// Runs until the link closes; says why.
    fn run(self: &Arc<Self>, dialer: bool) -> String {
        let opened = if dialer {
            self.conn.open_bi()
        } else {
            self.conn.accept_bi()
        };
        let (send, mut recv) = match opened {
            Ok(x) => x,
            Err(e) => return format!("no control stream: {e}"),
        };
        *self.ctl.lock_ok() = Some(send);
        self.send_ctl(json!({"t": "hello", "version": 1, "limit_mbps": self.settings.limit_mbps, "opus": crate::opus::AVAILABLE, "aac": true, "want": true}));
        // The control stream.
        {
            let me = self.clone();
            std::thread::spawn(move || {
                while let Ok(Some(m)) = recv.recv() {
                    if let Ok(v) = serde_json::from_slice::<Value>(&m) {
                        me.control(&v);
                    }
                }
                me.stop.store(true, Ordering::Relaxed);
            });
        }
        // Media from the far side.
        {
            let me = self.clone();
            std::thread::spawn(move || {
                while let Ok(r) = me.conn.accept_uni() {
                    let me = me.clone();
                    std::thread::spawn(move || me.receive(r));
                }
                me.stop.store(true, Ordering::Relaxed);
            });
        }
        // Each with the Discovery Server it asks (`None`: mDNS). (One that can't start is
        // left out: the others still list.)
        let browsers: Vec<(Option<String>, Arc<Browser>)> = self
            .settings
            .browser_configs()
            .into_iter()
            .filter_map(|c| {
                let server = c.discovery_server.clone();
                idn_open_protocol::discovery::shared(c)
                    .ok()
                    .map(|b| (server, b))
            })
            .collect();
        let mut tick = 0u64;
        let why = loop {
            if let Some(why) = self.conn.closed() {
                break why;
            }
            if self.stop.load(Ordering::Relaxed) {
                break "the far end went away".to_owned();
            }
            if tick.is_multiple_of(10) && self.conn.revoked() {
                self.conn.close("revoked");
                break format!("{} is revoked", self.conn.peer_name);
            }
            if tick.is_multiple_of(4) && !browsers.is_empty() {
                self.send_catalogue(&browsers);
            }
            self.use_offers();
            self.measure();
            tick += 1;
            std::thread::sleep(Duration::from_millis(500));
        };
        self.stop.store(true, Ordering::Relaxed);
        for (_, s) in self.subs.lock_ok().drain() {
            s.stop.store(true, Ordering::Relaxed);
        }
        // `offers` before `offered_here`, as `offer` takes them (the
        // other order deadlocked with a catalogue arriving as the link dropped). Taken out
        // first, so neither is held while the outputs are dropped.
        let gone: Vec<_> = self.offers.lock_ok().drain().collect();
        {
            let mut offered = offered_here().lock_ok();
            for (name, _) in &gone {
                offered.remove(name);
            }
        }
        drop(gone);
        // The connection closed on every way out (ended by `stop`, it stayed open with its
        // stream threads while the next link was dialled).
        self.conn.close(&why);
        why
    }

    fn control(self: &Arc<Self>, v: &Value) {
        let source = v["source"].as_str().unwrap_or_default().to_owned();
        match v["t"].as_str().unwrap_or_default() {
            // First on the stream, before any subscription.
            "hello" => {
                self.far_opus
                    .store(v["opus"].as_bool().unwrap_or(false), Ordering::Relaxed);
                self.far_aac
                    .store(v["aac"].as_bool().unwrap_or(false), Ordering::Relaxed);
            }
            "catalogue" => self.offer(v["sources"].as_array().cloned().unwrap_or_default()),
            "subscribe" => self.subscribe(&source),
            "unsubscribe" => {
                if let Some(s) = self.subs.lock_ok().remove(&source) {
                    s.stop.store(true, Ordering::Relaxed);
                    self.refusals.lock_ok().over(&source);
                }
            }
            "keyframe" => {
                if let Some(s) = self.subs.lock_ok().get(&source) {
                    s.keyframe.store(true, Ordering::Relaxed);
                }
            }
            // The far end wants it smaller, or with fewer pictures (a subscribed source;
            // its sender takes it up and answers).
            "want" => {
                if let Some(s) = self.subs.lock_ok().get(&source) {
                    *s.want.lock_ok() = (want_of(v), true);
                }
            }
            // The far receivers' tally and metadata, for the real source (X.12.3).
            "tally" | "meta" => {
                if let Some(s) = self.subs.lock_ok().get(&source) {
                    let b = if v["t"] == "tally" {
                        Back::Tally(
                            v["program"].as_bool().unwrap_or(false),
                            v["preview"].as_bool().unwrap_or(false),
                        )
                    } else {
                        Back::Meta(v["xml"].as_str().unwrap_or_default().to_owned())
                    };
                    s.back.lock_ok().push(b);
                }
            }
            "refused" => {
                let why = v["why"].as_str().unwrap_or_default();
                let news = self.refusals.lock_ok().said(&source, why, Instant::now());
                // One sent across: the far end can't decode it (said again at each of its
                // tries). It goes on: what else it has (its sound) may be of use there.
                // (Said by the message: both sides may have a source of that name.)
                if v["cant_decode"].as_bool().unwrap_or(false) {
                    if news {
                        log(&format!(
                            "{} can't use {source}: {why}",
                            self.conn.peer_name
                        ));
                    }
                    return;
                }
                log(&format!(
                    "{} won't send {source}: {why}",
                    self.conn.peer_name
                ));
                if let Some(o) = self.offers.lock_ok().get_mut(&source) {
                    o.subscribed = false;
                    o.retry_at = Some(Instant::now() + REFUSED_RETRY);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests;
