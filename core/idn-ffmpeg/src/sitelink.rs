//! The site link (roadmap R.18, idn-node.md §N.14.2): a remote site's sources
//! at the main site and the main site's at the remote one. It crosses the internet on the
//! remote machine's link to the Site Manager (the site's one door, §N.14.2): the IDN Node at
//! the remote end and the Site Manager at the main one hand it to `idn link` on loopback.
//!
//! Both ends run the same session. Each tells the other which of its sources may cross
//! (its catalogue, X.3); the other offers each as an ordinary IDN source under its own
//! name (`HOST (name)`), and asks for it once a receiver there connects. The end that
//! has the source receives it, encodes it on its GPU at the link's bit rate (NDI|HX
//! sources cross as they are), and sends it on a stream of its own: in the best codec both
//! ends can do, and in 10 bits and its own colours where the source has more than 8 bits.
//! The far end decodes it for SpeedHQ receivers and passes the compressed video on as it is
//! to receivers that take it (`codec/1`). Sound crosses as 24-bit samples. Both cross with
//! the times the source gave them, and keep what is between them ([`TimeSettings`]).
//!
//! ```no_run
//! # fn run(s: idn_ffmpeg::sitelink::LinkSettings, ff: std::sync::Arc<idn_ffmpeg::Ffmpeg>) -> std::io::Result<()> {
//! use idn_ffmpeg::sitelink::{Gateway, RemoteLink};
//! // The main site: the Site Manager hands it each remote end's link (§N.14.2).
//! let gateway = Gateway::serve_local("127.0.0.1:0".parse().unwrap(), "token".into(), s.clone(), ff.clone())?;
//! // A remote site: through its IDN Node's relay to the Site Manager.
//! let remote = RemoteLink::connect_via("127.0.0.1:29299".parse().unwrap(), "token".into(), s, ff);
//! # Ok(()) }
//! ```

use crate::Ffmpeg;
use crate::gateway::Bits;
use idn_common::backoff::Backoff;
use idn_common::sync::LockOk as _;
use idn_open_protocol::access::limits::{ConnSlot, ConnSlots};
use idn_open_protocol::api::{
    AudioBlock, Output, OutputConfig, PlanarFrame, Publisher, PublisherConfig,
};
use idn_open_protocol::codec::{
    Codec, CodedPicture, DecoderFactory, EncoderFactory, VideoDecoder, bitrate_for,
};
use idn_open_protocol::color::ColorConfig;
use idn_open_protocol::discovery::site::SiteAnnouncer;
use idn_open_protocol::discovery::{Browser, BrowserConfig, DiscoveryServer, groups_match};
use idn_open_protocol::input::{ConnectionState, Input, InputConfig, InputEvent};
use idn_open_protocol::link::site_media::Reconnect;
use idn_open_protocol::link::{Handoff, LinkConfig, SITE_MEDIA, SITE_TRUST, SiteConn, SiteSend};
use idn_open_protocol::secure::SecureConfig;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

mod wire;
use wire::*;

mod choice;
mod direct;
mod media;
mod offers;
pub use direct::DIRECT_MBPS;
mod rate;
mod times;
mod video;
pub use times::TimeSettings;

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
/// The most messages of far receivers waiting for one source, and their bytes together.
const BACK_MOST: usize = 256;
const BACK_BYTES: usize = 1 << 20;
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

/// A far source's name is kept out of this side's catalogue this long after its output
/// here is gone: until the browsers have taken in that it went.
const NAME_KEPT: Duration = Duration::from_secs(3);
/// The most sources of one far end offered here by default ([`LinkSettings::sources_most`]).
pub const FAR_SOURCES: usize = 256;
/// The longest name of a far source, and its groups' names together, bytes: a source with
/// longer ones isn't offered here.
const FAR_NAME_MOST: usize = 255;
const FAR_GROUPS_MOST: usize = 1024;
/// A far source that couldn't be offered here is tried again after this.
const OFFER_AGAIN: Duration = Duration::from_secs(5);
/// The waits before what couldn't start (a browser, the campus's Discovery Server, the
/// site's announcement) is tried again: from the first to the longest.
const START_AGAIN: (Duration, Duration) = (Duration::from_secs(2), Duration::from_secs(30));

/// Trust connections relayed for the campus at once whose machine the authority may not know
/// yet, in all and from one address (this machine's own programs count in all only). Beside
/// the places a Discovery Server gives connections that last, some are always left for new
/// ones.
const TRUST_UNKNOWN: usize = 192;
const TRUST_UNKNOWN_EACH: usize = 24;
/// A relayed peer's first message after its hello is due within this (the authority waits as
/// long).
const TRUST_FIRST: Duration = Duration::from_secs(30);
/// A connection still open this long after it asked for TLS is a machine's of the site: the
/// authority ends any other before (its handshake takes 10 s at most).
const TRUST_KNOWN: Duration = Duration::from_secs(20);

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
    /// The codec this side's sources cross in; `None`, the default: the best the two ends can
    /// do (AV1, else HEVC, where this one encodes and the far one decodes it, else H.264). A
    /// far end that doesn't take the one set gets the best; one that doesn't say what it takes
    /// gets the one set, else H.264.
    pub codec: Option<Codec>,
    /// Bits a sample. [`Bits::Auto`], the default: a source above 8 bits, or in HDR, crosses
    /// in 10 and its own colours where the two ends have a codec for it (the one set, else
    /// HEVC), else in 8 bits, SDR.
    pub bits: Bits,
    /// 1080p's bit rate across the link, Mbit/s (default 8; scaled by picture area).
    pub mbps_1080p: f64,
    /// Remote link: the TCP port of the campus Discovery Server it runs (discovery for
    /// the campus, trust relayed to the main site, the site announced on the campus's
    /// LAN); `None`: none (default 5959).
    pub campus_server: Option<u16>,
    /// How sound crosses (§N.14.2).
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
    /// The most sources of one far end offered here (default [`FAR_SOURCES`]): each takes
    /// threads of its own here. The rest of its catalogue is left out, said once.
    pub sources_most: usize,
    /// How the far side's sources are given their times here.
    pub times: TimeSettings,
}

/// How a source's sound crosses the link (§N.14.2).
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
            codec: None,
            bits: Bits::Auto,
            mbps_1080p: 8.0,
            sound: SoundCoding::Auto,
            direct_mbps: None,
            mdns_too: false,
            sources_most: FAR_SOURCES,
            times: TimeSettings::default(),
        }
    }

    /// Where this side's sources are looked for: the Discovery Server (else mDNS), and
    /// mDNS too with `mdns_too`.
    fn browser_configs(&self) -> Vec<BrowserConfig> {
        let mut v = vec![BrowserConfig {
            interface: None,
            discovery_server: self.discovery_server.clone(),
            secure: None,
            mdns_fallback: None,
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
    /// The video's bit rate as a share of its target now (adaptation, §N.14.2), %.
    pub video_pct: u32,
    /// Sources that don't come across, with why: those the far side won't send, those
    /// this side can't decode, and those sent that the far side can't decode.
    pub refused: Vec<(String, String)>,
    /// The far side's pictures that couldn't be decoded here since the link connected, also
    /// those of a video said in `refused` (its errors are logged no more).
    pub video_errors: u64,
    /// Messages of the far side's receivers to a source (tally, metadata) dropped since the
    /// link connected: more came than the source was handed.
    pub messages_dropped: u64,
}

impl LinkStatus {
    /// As JSON, for the Node's report and the Site Manager (§N.14.2).
    pub fn to_json(&self) -> serde_json::Value {
        json!({
            "peer": self.peer, "connected": self.connected, "note": self.note,
            "rtt_ms": self.rtt_ms, "out_mbps": self.out_mbps, "in_mbps": self.in_mbps, "limit_mbps": self.limit_mbps,
            "sending": self.sending, "offered": self.offered.len(), "receiving": self.receiving,
            "loss_pct": self.loss_pct, "video_pct": self.video_pct,
            "refused": self.refused.iter().map(|(source, why)| json!({"source": source, "why": why})).collect::<Vec<_>>(),
            "video_errors": self.video_errors,
            "messages_dropped": self.messages_dropped,
        })
    }
}

/// A name this machine offers on behalf of a far site.
struct HeldName {
    /// The outputs under it (two links may offer the same one for a moment).
    outputs: usize,
    /// When the last of them went.
    left: Instant,
}

/// Names this machine offers on behalf of a far site: never sent back across.
fn offered_here() -> &'static Mutex<HashMap<String, HeldName>> {
    static S: std::sync::OnceLock<Mutex<HashMap<String, HeldName>>> = std::sync::OnceLock::new();
    S.get_or_init(Default::default)
}

/// The names in [`offered_here`] now, with those whose output went a moment ago.
fn offered_names() -> HashSet<String> {
    let mut all = offered_here().lock_ok();
    all.retain(|_, h| h.outputs > 0 || h.left.elapsed() < NAME_KEPT);
    all.keys().cloned().collect()
}

/// Holds a name in [`offered_here`] while it lives.
struct OfferedName(String);

impl OfferedName {
    fn hold(name: &str) -> OfferedName {
        offered_here()
            .lock_ok()
            .entry(name.to_owned())
            .or_insert_with(|| HeldName {
                outputs: 0,
                left: Instant::now(),
            })
            .outputs += 1;
        OfferedName(name.to_owned())
    }
}

impl Drop for OfferedName {
    fn drop(&mut self) {
        if let Some(h) = offered_here().lock_ok().get_mut(&self.0) {
            h.outputs = h.outputs.saturating_sub(1);
            h.left = Instant::now();
        }
    }
}

/// The output a far source is offered on here. Its name is held for as long as the output
/// lives, whoever has it (a stream still coming in, a direct feed): let go of earlier, the
/// output was found by this side's own browsers and offered back to its own site.
struct FarOutput {
    // (Dropped first: the name goes after it.)
    output: Output,
    _name: OfferedName,
}

impl std::ops::Deref for FarOutput {
    type Target = Output;
    fn deref(&self) -> &Output {
        &self.output
    }
}

fn log(m: &str) {
    idn_open_protocol::log::log(&format!("site link: {m}"));
}

/// The main site's end: takes the remote ends' links the Site Manager hands it (§N.14.2).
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
    stop: Arc<AtomicBool>,
    current: Arc<Mutex<Option<Arc<Session>>>>,
    status: Arc<Mutex<LinkStatus>>,
    /// What of the campus's Discovery Server doesn't run, and why.
    campus_note: Arc<Mutex<Option<String>>>,
    threads: Vec<std::thread::JoinHandle<()>>,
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
        let current: Arc<Mutex<Option<Arc<Session>>>> = Default::default();
        let mut campus = settings.campus_server.map(|port| Campus {
            via,
            token: token.clone(),
            port,
            secure: settings.secure.clone(),
            finds_here: settings.discovery_server.is_none(),
            server: None,
            announced: None,
            note: Default::default(),
        });
        // (Tried before the first link, so that it looks there from its start.)
        if let Some(c) = &mut campus
            && c.start()
        {
            c.look_there(&mut settings);
        }
        let campus_note = campus.as_ref().map(|c| c.note.clone()).unwrap_or_default();
        let status = Arc::new(Mutex::new(LinkStatus {
            peer: addr.to_owned(),
            note: "connecting".into(),
            limit_mbps: settings.limit_mbps,
            ..Default::default()
        }));
        // What the next session runs with: the campus's server may come later.
        let settings = Arc::new(Mutex::new(Arc::new(settings)));
        let mut threads = Vec::new();
        if let Some(c) = campus {
            let (stop, current, settings) = (stop.clone(), current.clone(), settings.clone());
            threads.push(
                std::thread::Builder::new()
                    .name("idn-site-campus".into())
                    .spawn(move || c.run(&stop, &current, &settings))
                    .expect("thread"),
            );
        }
        let thread = {
            let (stop, current, status, addr) = (
                stop.clone(),
                current.clone(),
                status.clone(),
                addr.to_owned(),
            );
            std::thread::Builder::new()
                .name("idn-site-link".into())
                .spawn(move || {
                    // (`fails` paces the log.)
                    let mut reconnect = Reconnect::new(Duration::from_secs(2));
                    let mut fails = 0u32;
                    while !stop.load(Ordering::Relaxed) {
                        let r = handoff(via, &token, SITE_MEDIA).and_then(|tcp| {
                            SiteConn::over_tcp(tcp, true, addr.clone(), String::new(), via)
                        });
                        let wait = match r {
                            Ok(conn) => {
                                log(&format!("connected to {} at {}", conn.peer_name, conn.peer));
                                let with = settings.lock_ok().clone();
                                let s = Arc::new(Session::new(conn, with, ff.clone()));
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
                                let held = started.elapsed();
                                if held > Duration::from_secs(60) {
                                    fails = 0;
                                }
                                fails += 1;
                                reconnect.after(held)
                            }
                            Err(e) => {
                                fails += 1;
                                status.lock_ok().note = e.to_string();
                                if fails <= 3 || fails.is_multiple_of(10) {
                                    log(&format!("{addr}: {e}"));
                                }
                                reconnect.after(Duration::ZERO)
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
        threads.push(thread);
        RemoteLink {
            stop,
            current,
            status,
            campus_note,
            threads,
        }
    }

    /// The link's state.
    pub fn status(&self) -> LinkStatus {
        let mut st = match &*self.current.lock_ok() {
            Some(s) => s.status(),
            None => self.status.lock_ok().clone(),
        };
        if let Some(why) = &*self.campus_note.lock_ok() {
            st.note = format!("{}; {why}", st.note);
        }
        st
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
        for t in self.threads.drain(..) {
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

/// The campus Discovery Server (§N.14.2): discovery answered here, trust connections
/// relayed to the main site's authority through the IDN Node's relay at `via` (the
/// machine link), and the site announced on the campus's LAN (so its machines find it
/// and join by themselves). What can't start is tried again until it does. (Tried once, a
/// port still held at the start left the campus without it until the link was set up
/// again.)
struct Campus {
    via: SocketAddr,
    token: String,
    port: u16,
    secure: SecureConfig,
    /// The link looks for sources on this server: no other was given.
    finds_here: bool,
    server: Option<DiscoveryServer>,
    announced: Option<SiteAnnouncer>,
    /// What doesn't run, and why.
    note: Arc<Mutex<Option<String>>>,
}

impl Campus {
    /// The campus's sources are found, and the main site's offered, on its server; and
    /// on mDNS too, where this machine's own programs are (its Node gave no server).
    fn look_there(&self, settings: &mut LinkSettings) {
        if let Some(d) = &self.server
            && self.finds_here
        {
            settings.discovery_server = Some(format!("127.0.0.1:{}", d.port()));
            settings.mdns_too = true;
        }
    }

    /// Whether there is nothing left to start. (Without a site there is nothing to
    /// announce.)
    fn complete(&self) -> bool {
        self.server.is_some() && (self.announced.is_some() || self.secure.site.is_none())
    }

    /// Starts what doesn't run yet; whether the Discovery Server started now.
    fn start(&mut self) -> bool {
        let mut why = None;
        let mut started = false;
        if self.server.is_none() {
            match self.serve() {
                Ok(d) => {
                    log(&format!(
                        "campus Discovery Server on TCP {}; joining and membership go to the main site through the link",
                        d.port()
                    ));
                    if self.secure.site.is_none() {
                        log(
                            "the site isn't announced on the campus's network: no site membership here",
                        );
                    }
                    self.server = Some(d);
                    started = true;
                }
                Err(e) => {
                    why = Some(format!(
                        "campus Discovery Server on TCP {}: {e} (another one runs there? then it is the campus's)",
                        self.port
                    ));
                }
            }
        }
        if let Some(d) = &self.server
            && self.announced.is_none()
            && let Some(site) = &self.secure.site
        {
            // The site CA (fingerprint): this machine's own membership's.
            let announced = match site.creds() {
                Some(c) => SiteAnnouncer::start(d.port(), &c.anchor.ca_fp),
                None => Err(io::Error::other("no site membership here")),
            };
            match announced {
                Ok(a) => {
                    log("the site announced on the campus's network");
                    self.announced = Some(a);
                }
                Err(e) => why = Some(format!("announcing the site: {e}")),
            }
        }
        let mut note = self.note.lock_ok();
        if let Some(w) = why.as_ref().filter(|w| note.as_ref() != Some(*w)) {
            log(&format!("{w}; tried again"));
        }
        *note = why;
        started
    }

    fn serve(&self) -> io::Result<DiscoveryServer> {
        let (via, token, secure) = (self.via, self.token.clone(), self.secure.clone());
        let relay = TrustRelay::new(via, token, secure);
        let relay: Arc<dyn Fn(std::net::TcpStream, Vec<u8>) + Send + Sync> =
            Arc::new(move |tcp, hello| {
                if let Err(e) = relay.carry(tcp, &hello) {
                    log(&format!("trust relay: {e}"));
                }
            });
        DiscoveryServer::start_with_relay(self.port, relay)
    }

    /// Until the link stops: what doesn't run tried again, and the sessions from then on
    /// given a server that came late. One under way takes it up by connecting again, once
    /// nothing crosses it.
    fn run(
        mut self,
        stop: &AtomicBool,
        current: &Mutex<Option<Arc<Session>>>,
        settings: &Mutex<Arc<LinkSettings>>,
    ) {
        let mut wait = Backoff::new(START_AGAIN.0, START_AGAIN.1);
        let mut next = Instant::now() + wait.next();
        let mut renew = false;
        while !stop.load(Ordering::Relaxed) {
            if !self.complete() && Instant::now() >= next {
                if self.start() && self.finds_here {
                    let mut with = settings.lock_ok();
                    let mut new = LinkSettings::clone(&with);
                    self.look_there(&mut new);
                    *with = Arc::new(new);
                    renew = true;
                }
                next = Instant::now() + wait.next();
            }
            // (None connected: one being dialled may still have the settings from before.)
            let session = current.lock_ok().clone();
            if renew && let Some(s) = session {
                let old = !Arc::ptr_eq(&s.settings, &settings.lock_ok());
                if !old {
                    renew = false;
                } else if s.idle() {
                    renew = false;
                    s.conn
                        .close("the campus's Discovery Server runs now: connecting again");
                }
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// Carries the campus's trust connections to the main site's authority through the IDN
/// Node's relay at `via`.
struct TrustRelay {
    via: SocketAddr,
    token: String,
    secure: SecureConfig,
    /// The connections whose machine the authority may not know yet, and when one too many
    /// was last said.
    unknown: ConnSlots,
    said: Mutex<Option<Instant>>,
    /// [`TRUST_FIRST`] and [`TRUST_KNOWN`].
    first: Duration,
    known: Duration,
}

impl TrustRelay {
    fn new(via: SocketAddr, token: String, secure: SecureConfig) -> TrustRelay {
        TrustRelay {
            via,
            token,
            secure,
            unknown: ConnSlots::new(TRUST_UNKNOWN, TRUST_UNKNOWN),
            said: Mutex::default(),
            first: TRUST_FIRST,
            known: TRUST_KNOWN,
        }
    }

    /// A place for a connection from `ip` whose machine isn't known yet; `None`: full (said
    /// once a minute).
    fn place(&self, ip: IpAddr) -> Option<ConnSlot> {
        let each = match ip.to_canonical().is_loopback() {
            true => TRUST_UNKNOWN,
            false => TRUST_UNKNOWN_EACH,
        };
        let place = self.unknown.take_with(ip, TRUST_UNKNOWN, each).ok();
        if place.is_none() {
            let mut said = self.said.lock_ok();
            if said.is_none_or(|at| at.elapsed() >= Duration::from_secs(60)) {
                *said = Some(Instant::now());
                drop(said);
                log(&format!(
                    "trust relay: {ip}: too many connections waiting to join or sign in; closed"
                ));
            }
        }
        place
    }

    /// One trust connection (its `hello` read, without its NUL), until either side closes.
    /// The hello goes on vouched for with this machine's site credentials: the campus
    /// machine's address, and the one of this server it reached, signed, stand in for the
    /// relay's at the authority (§E.10.10).
    /// (Once the site had closed, a peer that kept its end open and said nothing held its
    /// place on the Discovery Server for good.)
    fn carry(&self, tcp: std::net::TcpStream, hello: &[u8]) -> io::Result<()> {
        use idn_open_protocol::trust::proto::{unvouched, vouched};
        use std::io::Write as _;
        use std::net::Shutdown;
        let said = std::str::from_utf8(hello)
            .ok()
            .and_then(idn_open_protocol::xml::parse)
            .filter(|e| e.name == "idn_trust")
            .ok_or_else(|| io::Error::other("not a trust connection"))?;
        let (from, to) = (tcp.peer_addr()?.ip(), tcp.local_addr()?);
        let Some(place) = self.place(from) else {
            return Ok(());
        };
        let relayed = match self.secure.site.as_ref().and_then(|e| e.creds()) {
            Some(c) => vouched(&said, &c.key, &c.cert_der, from, to).unwrap_or_else(|e| {
                log(&format!(
                    "couldn't vouch for a trust connection's address ({e})"
                ));
                unvouched(&said)
            }),
            None => unvouched(&said),
        };
        let mut up = handoff(self.via, &self.token, SITE_TRUST)?;
        up.write_all(relayed.to_xml().as_bytes())?;
        up.write_all(&[0])?;
        // A peer that stops reading holds nothing up for good either.
        tcp.set_write_timeout(Some(idn_open_protocol::transport::WRITE_TIMEOUT))?;
        let (mut up_r, mut down_w) = (up.try_clone()?, tcp.try_clone()?);
        let (mut down_r, mut up_w) = (tcp, up);
        let (first, known) = (self.first, self.known);
        let t = std::thread::spawn(move || {
            let how = match first_to_site(&mut down_r, &mut up_w, place, first, known) {
                Ok(()) => {
                    let _ = io::copy(&mut down_r, &mut up_w);
                    Shutdown::Write
                }
                // Nothing came of it: the site's side ends at once too.
                Err(_) => Shutdown::Both,
            };
            let _ = up_w.shutdown(how);
        });
        let _ = io::copy(&mut up_r, &mut down_w);
        // Both ways: the peer is read no more, whether it closes or not.
        let _ = down_w.shutdown(Shutdown::Both);
        let _ = t.join();
        Ok(())
    }
}

/// The beginning of what a relayed peer sends the site: its first message, whole within
/// `first`, and, when that asks for TLS, what comes in the time `known` after it. The
/// connection has its `place` until then: one still open is a machine's of the site. A join
/// has it for as long as it takes. An error: the message didn't come, or a side is gone.
fn first_to_site(
    from: &mut std::net::TcpStream,
    to: &mut std::net::TcpStream,
    place: ConnSlot,
    first: Duration,
    known: Duration,
) -> io::Result<()> {
    use idn_open_protocol::trust::proto;
    use std::io::{Read as _, Write as _};
    let m = proto::recv_by(from, proto::MAX_PLAIN, Instant::now() + first)?
        .ok_or(io::ErrorKind::UnexpectedEof)?;
    proto::send(to, &m.to_xml())?;
    if m.name != "idn_starttls" {
        from.set_read_timeout(None)?;
        let _ = io::copy(from, to);
        drop(place);
        return Ok(());
    }
    let until = Instant::now() + known;
    let mut b = vec![0u8; 16 << 10];
    loop {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        from.set_read_timeout(Some(left))?;
        match from.read(&mut b) {
            Ok(0) => return Ok(()),
            Ok(n) => to.write_all(&b[..n])?,
            Err(e) if idn_open_protocol::transport::is_poll_timeout(&e) => {}
            Err(e) => return Err(e),
        }
    }
    drop(place);
    from.set_read_timeout(None)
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
    /// What the far side's receivers send the source: tally, metadata (PTZ…), §N.14.2.
    back: Arc<Mutex<Waiting>>,
    /// What the far end wants it as (`want`).
    want: Arc<Mutex<choice::Wanted>>,
}

/// From a far receiver to the real source.
#[derive(Debug, PartialEq)]
enum Back {
    Tally(bool, bool),
    Meta(String),
}

impl Back {
    fn bytes(&self) -> usize {
        match self {
            Back::Tally(..) => 0,
            Back::Meta(xml) => xml.len(),
        }
    }
}

/// What far receivers sent a source, until its sending thread takes it. (That thread can
/// stand in a send on a link that is full: with no limit the list grew for as long.)
#[derive(Default)]
struct Waiting {
    list: VecDeque<Back>,
    bytes: usize,
}

impl Waiting {
    /// `b` added, in place of an earlier tally if it is one (only the newest counts); then
    /// the oldest dropped down to [`BACK_MOST`] and [`BACK_BYTES`]. How many were dropped.
    fn push(&mut self, b: Back) -> u64 {
        if matches!(b, Back::Tally(..)) {
            self.list.retain(|x| !matches!(x, Back::Tally(..)));
        }
        self.bytes += b.bytes();
        self.list.push_back(b);
        let mut dropped = 0;
        while self.list.len() > BACK_MOST || (self.bytes > BACK_BYTES && self.list.len() > 1) {
            // (Not the tally: a light would stay as it was, with nothing to set it right.)
            let oldest = self.list.iter().position(|x| matches!(x, Back::Meta(_)));
            let Some(old) = oldest.and_then(|i| self.list.remove(i)) else {
                break;
            };
            self.bytes -= old.bytes();
            dropped += 1;
        }
        dropped
    }

    /// All of it, in order.
    fn take(&mut self) -> VecDeque<Back> {
        self.bytes = 0;
        std::mem::take(&mut self.list)
    }
}

/// A far source offered here.
struct Offer {
    output: Arc<FarOutput>,
    groups: Vec<String>,
    /// The source's address at the far end (for a direct path), as its catalogue said.
    to: Option<SocketAddr>,
    /// Fed straight from the source's machine now (stopped by setting it).
    direct: Option<direct::Direct>,
    /// How the last direct feed failed (the link's copy used meanwhile).
    direct_failed: Arc<Mutex<direct::Failed>>,
    /// Its receivers' tally as last told to the far end.
    tally: (bool, bool),
    subscribed: bool,
    unused_since: Option<Instant>,
    /// Refused by the far end: not asked again before then.
    retry_at: Option<Instant>,
    /// Its streams coming in now (its video and its sound are one each).
    receiving: Arc<AtomicUsize>,
    /// What is added to the source's times here, the same for its pictures and its sound.
    times: Arc<Mutex<times::Times>>,
    /// No longer offered: its streams still coming in end.
    gone: Arc<AtomicBool>,
}

impl Offer {
    fn new(output: FarOutput, groups: Vec<String>, to: Option<SocketAddr>) -> Offer {
        Offer {
            output: Arc::new(output),
            groups,
            to,
            direct: None,
            direct_failed: Default::default(),
            tally: (false, false),
            subscribed: false,
            unused_since: None,
            retry_at: None,
            receiving: Default::default(),
            times: Default::default(),
            gone: Default::default(),
        }
    }

    /// The source is at `to` now. A direct feed from its last address is left to end by
    /// itself: it may still get pictures, and one that doesn't fails within seconds.
    fn moved(&mut self, to: Option<SocketAddr>) {
        if self.to != to {
            self.to = to;
            // (Its own: a failure at the last address doesn't count for this one.)
            self.direct_failed = Default::default();
        }
    }
}

/// What the far side offers, and what of it isn't offered here yet.
#[derive(Default)]
struct Far {
    /// Its catalogue as it last came, as much of it as is taken.
    list: Vec<offers::FarSource>,
    /// How many of its catalogue aren't taken (said when the first is left out).
    left_out: usize,
    /// Sources that couldn't be offered here, and when that was tried.
    failed: HashMap<String, Instant>,
    /// Outputs of sources no longer offered that something still holds: a source back
    /// meanwhile is offered again once its old output is gone (two of one name otherwise).
    leaving: HashMap<String, std::sync::Weak<FarOutput>>,
}

/// One of a source's streams coming in, counted while it lives. (With a flag for them all,
/// the first to end showed the source as no longer received.)
struct Receiving(Arc<AtomicUsize>);

impl Receiving {
    fn new(of: &Arc<AtomicUsize>) -> Receiving {
        of.fetch_add(1, Ordering::Relaxed);
        Receiving(of.clone())
    }
}

impl Drop for Receiving {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Drop for Offer {
    /// A far source no longer offered here (gone from the catalogue, the link ended): its
    /// direct feed stops with it, and its streams coming in.
    fn drop(&mut self) {
        self.gone.store(true, Ordering::Relaxed);
        if let Some(d) = &self.direct {
            d.stop.store(true, Ordering::Relaxed);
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
    /// (Taken before `offers`.)
    far: Mutex<Far>,
    /// Where this side's sources are looked for: each with the Discovery Server it asks
    /// (`None`: mDNS).
    browsers: Mutex<Vec<(Option<String>, Arc<Browser>)>>,
    /// Why one of them doesn't run.
    no_browser: Mutex<Option<String>>,
    publishers: Mutex<HashMap<String, Publisher>>,
    /// Our catalogue as last sent.
    catalogue: Mutex<Catalogue>,
    received: AtomicU64,
    rates: Mutex<(Instant, u64, u64, f64, f64)>,
    /// Adaptation (§N.14.2): the video bit rate as a share of each stream's target, in %,
    /// and whether a picture's send blocked lately (the link's back-pressure).
    scale: std::sync::atomic::AtomicU32,
    blocked: AtomicBool,
    /// Bytes sent and lost at the last measurement, the loss then (%), clean since.
    adapt: Mutex<(u64, u64, f64, Option<Instant>)>,
    /// The far side decodes Opus sound (its hello said so; §N.14.2).
    far_opus: AtomicBool,
    /// The far side takes AAC as it came (its hello said so): an NDI|HX source's sound
    /// crosses as AAC, as its video crosses as it came, not decoded and coded again.
    far_aac: AtomicBool,
    /// The far side answers a `want` (its hello said so): it is told which video this side
    /// takes.
    far_wants: AtomicBool,
    /// The far side takes the source's own times with its pictures and sound (its hello said
    /// so). One that doesn't stamps both as they come.
    far_times: AtomicBool,
    refusals: Mutex<Refusals>,
    /// [`LinkStatus::video_errors`].
    video_errors: AtomicU64,
    /// [`LinkStatus::messages_dropped`].
    messages_dropped: AtomicU64,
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
            far: Default::default(),
            browsers: Default::default(),
            no_browser: Default::default(),
            publishers: Default::default(),
            catalogue: Default::default(),
            received: AtomicU64::new(0),
            rates: Mutex::new((Instant::now(), 0, 0, 0.0, 0.0)),
            scale: std::sync::atomic::AtomicU32::new(100),
            blocked: AtomicBool::new(false),
            adapt: Mutex::new((0, 0, 0.0, None)),
            far_opus: AtomicBool::new(false),
            far_aac: AtomicBool::new(false),
            far_wants: AtomicBool::new(false),
            far_times: AtomicBool::new(false),
            refusals: Default::default(),
            video_errors: AtomicU64::new(0),
            messages_dropped: AtomicU64::new(0),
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
        self.send_ctl(json!({"t": "hello", "version": 1, "limit_mbps": self.settings.limit_mbps, "opus": crate::opus::AVAILABLE, "aac": true, "want": true, "times": true}));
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
        // The browsers, and the far side's sources that can't be offered yet. (On a thread
        // of its own: a name looked up may take seconds.)
        {
            let me = self.clone();
            std::thread::spawn(move || me.tend());
        }
        let mut looked = 0;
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
            let browsers = self.browsers.lock_ok().clone();
            if !browsers.is_empty() && (tick.is_multiple_of(4) || browsers.len() != looked) {
                looked = browsers.len();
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
        self.browsers.lock_ok().clear();
        // Taken out first, so the lock isn't held while the outputs are dropped.
        let gone: Vec<_> = self.offers.lock_ok().drain().collect();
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
                self.far_wants
                    .store(v["want"].as_bool().unwrap_or(false), Ordering::Relaxed);
                self.far_times
                    .store(v["times"].as_bool().unwrap_or(false), Ordering::Relaxed);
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
            // The far end wants it smaller, or with fewer pictures, or says which video it
            // takes (a subscribed source; its sender takes it up and answers).
            "want" => {
                if let Some(s) = self.subs.lock_ok().get(&source) {
                    *s.want.lock_ok() = choice::Wanted {
                        ask: want_of(v),
                        takes: choice::Takes::of(v),
                        new: true,
                    };
                }
            }
            // The far receivers' tally and metadata, for the real source (§N.14.2).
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
                    let dropped = s.back.lock_ok().push(b);
                    self.messages_dropped.fetch_add(dropped, Ordering::Relaxed);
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
