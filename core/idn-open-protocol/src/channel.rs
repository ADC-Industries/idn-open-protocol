//! `channel/1` (spec/extensions/idn-extensions.md §E.12): commands, requests and files
//! between IDN devices enrolled with site trust, with no video connection needed.
//!
//! ```no_run
//! use idn_open_protocol::channel::{Channel, ChannelConfig, Handler, Peer, Reply};
//! # use std::sync::Arc;
//! struct App;
//! impl Handler for App {
//!     fn on_request(&self, from: &Peer, kind: &str, payload: Vec<u8>) -> Reply {
//!         match kind {
//!             "presenter.next-slide" => Reply::Ok(Vec::new()),
//!             _ => Reply::Unknown,
//!         }
//!     }
//! }
//! # fn run(enrollment: Arc<idn_open_protocol::trust::Enrollment>) -> std::io::Result<()> {
//! let channel = Channel::start(ChannelConfig::new(enrollment), Arc::new(App))?;
//! for d in channel.devices() {
//!     println!("{} ({})", d.name, d.kind);
//! }
//! # Ok(())
//! # }
//! # fn main() {}
//! ```
//!
//! Any approved device may send any message to any other; the receiving application
//! decides what it accepts ([`Peer`] says who sent it). Received files go wherever the
//! application decides ([`FileSink`]; [`PathSink`] keeps them as plain files).

// (The statuses are a request's too, §E.12.4.)
use crate::fetch::{self, ST_CHANGED, ST_ERROR, ST_OK, ST_REFUSED, ST_UNKNOWN};
use crate::trust::pki::{Checked, DeviceCreds};
use crate::trust::{DirEntry, Enrollment};
use crate::xml::Element;
use idn_common::sync::LockOk as _;
use quinn::congestion::{Controller, ControllerFactory};
use std::collections::BTreeMap;
use std::io::{self, Read, Seek, Write};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

mod protect;
mod streams;
pub(crate) use protect::*;
use streams::*;

mod calls;
mod conns;
mod files;
mod wire;
use conns::*;
use files::*;
use wire::*;

/// ALPN of the channel (§E.12.3).
pub const ALPN: &[u8] = b"idn-channel/1";
/// Longest message type, in bytes (§E.12.7).
pub const MAX_TYPE: usize = 128;
/// Largest message payload (§E.12.7); larger data goes as a file.
pub const MAX_PAYLOAD: usize = 16 << 20;
/// Longest file id, in bytes.
pub const MAX_FILE_ID: usize = 256;
/// File transfers this device serves at once (§E.12.7).
const MAX_TRANSFERS: usize = 16;
const OP_MESSAGE: u8 = 1;
const OP_REQUEST: u8 = 2;
const OP_FETCH: u8 = 3;
/// Connections with no stream for this long are closed (§E.12.3).
const IDLE_CLOSE: Duration = Duration::from_secs(300);
const KEEP_ALIVE: Duration = Duration::from_secs(5);
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a connection a request got no answer on has to show it's alive.
const ALIVE_WAIT: Duration = Duration::from_secs(2);
/// An announced endpoint that didn't answer isn't tried again for this long while the
/// device's other endpoints are connected (each call waited [`CONNECT_TIMEOUT`] for it
/// first).
const OPEN_RETRY: Duration = Duration::from_secs(30);
/// File data is read and sent in pieces of this size.
const CHUNK: usize = 64 << 10;
/// Bytes read from a served file per blocking read.
const READ_AHEAD: usize = 1 << 20;

/// Who a message came from, from its device certificate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Peer {
    /// The device's key fingerprint (§E.10.1): its identity.
    pub fingerprint: String,
    /// Its name, as enrolled.
    pub name: String,
    /// `output`, `input` or `app`.
    pub kind: String,
}

/// The answer to a request (§E.12.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    /// Done; the reply's payload.
    Ok(Vec<u8>),
    /// Failed, with an explanation.
    Error(String),
    /// No application on the device handles this type.
    Unknown,
    /// The application refused it.
    Refused,
}

/// A file's description (§E.12.5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileInfo {
    /// The id the holder knows it by.
    pub id: String,
    /// Its name, for display and as a suggestion when saving.
    pub name: String,
    /// Size in bytes.
    pub size: u64,
    /// SHA-256 of the contents, 64 lower-case hex digits.
    pub version: String,
}

/// Where a fetched file goes. Storage is the application's (§E.12.5);
/// [`PathSink`] is a ready-made one.
pub trait FileSink: Send {
    /// What is held from an earlier attempt, if anything: (bytes, the version they are
    /// of). The transfer resumes after them.
    fn held(&mut self) -> io::Result<Option<(u64, String)>>;
    /// Drops what is held: the file changed since.
    fn restart(&mut self) -> io::Result<()>;
    /// A transfer of `info` starts (or resumes): keep its version, to resume later.
    #[allow(unused_variables)]
    fn begin(&mut self, info: &FileInfo) -> io::Result<()> {
        Ok(())
    }
    /// The next bytes, following what is held.
    fn write(&mut self, data: &[u8]) -> io::Result<()>;
    /// All bytes are there (none were written for an empty file). Check `info.version`
    /// (SHA-256 of the whole file) and make the file available; an error means the transfer
    /// failed. The holder hears that the file was taken only after this returned `Ok`.
    fn finish(&mut self, info: &FileInfo) -> io::Result<()>;
}

/// A [`FileSink`] writing to a file: `path.part` (and `path.part.version`) until
/// complete and checked, then renamed to `path`. An interrupted transfer resumes from
/// the `.part` file.
pub struct PathSink {
    path: PathBuf,
    part: Option<std::fs::File>,
    /// Never over a file there ([`PathSink::new_file`]).
    new_file: bool,
}

/// Opens `path` without following a link at its end, refusing anything but a plain file
/// (and, on Unix, one of this account's when `ours`): in a folder others may write in (the
/// Node's shared media folder), a planted link made the service write or read through it.
/// A file's identity (device and inode) on Unix: the same file, whatever its path leads
/// to later. `None` elsewhere (and when it can't be read).
type FileIdentity = (u64, u64);

/// A file offered with [`Channel::push`]: where, since when, and which file it was.
type Offer = (PathBuf, Instant, Option<FileIdentity>);

/// What the application does with incoming messages, requests and files. Every method
/// has a default that ignores or refuses.
pub trait Handler: Send + Sync + 'static {
    /// A one-way message.
    #[allow(unused_variables)]
    fn on_message(&self, from: &Peer, kind: &str, payload: Vec<u8>) {}

    /// A request; the answer goes back to the sender.
    #[allow(unused_variables)]
    fn on_request(&self, from: &Peer, kind: &str, payload: Vec<u8>) -> Reply {
        Reply::Unknown
    }

    /// The file a peer fetches by `id`, if this device offers it (files offered with
    /// [`Channel::push`] are served without asking). `Ok(None)`: no such file (the peer
    /// hears "no such file"); `Err(why)`: one this device has but can't serve now (the
    /// peer's fetch fails with `why`, so it can say it or try again later). `token`: the
    /// site token of the user it is fetched for ([`Channel::fetch_for`]), as the peer sent
    /// it, not checked.
    #[allow(unused_variables)]
    fn file(&self, from: &Peer, id: &str, token: Option<&str>) -> Result<Option<PathBuf>, String> {
        Ok(None)
    }

    /// A peer offers a file (a push). Return where to keep it to accept: the library
    /// fetches it into that sink and reports the result to [`Handler::on_received`].
    #[allow(unused_variables)]
    fn on_push(&self, from: &Peer, offer: &FileInfo) -> Option<Box<dyn FileSink>> {
        None
    }

    /// A pushed file arrived (or the transfer failed).
    #[allow(unused_variables)]
    fn on_received(&self, from: &Peer, offer: &FileInfo, result: io::Result<()>) {}

    /// How a fetch of file `id` that this device serves (offered with [`Channel::push`],
    /// or [`Handler::file`]'s) goes for peer `to`: progress as the bytes go, then whether
    /// the peer took the whole file (§E.12.5). Called on a blocking thread; keep it short.
    #[allow(unused_variables)]
    fn on_served(&self, to: &Peer, id: &str, served: Served) {}
}

/// A served file's fetch, as [`Handler::on_served`] hears of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Served {
    /// `sent` of the file's `size` bytes are on their way (counted from the file's start:
    /// a resumed fetch starts where it resumed).
    Progress {
        /// Bytes on their way so far.
        sent: u64,
        /// The file's size.
        size: u64,
    },
    /// The peer took the whole file (`size` bytes): it checked the file and has it in its
    /// place. (One of an earlier version says less: over QUIC only that every byte and the
    /// end arrived there, over TCP that it read them.)
    Done {
        /// The file's size.
        size: u64,
    },
    /// Serving it failed or the peer stopped it: why.
    Failed(String),
}

/// How long a file offered with [`Channel::push`] stays fetchable (resuming an interrupted
/// transfer included).
pub const OFFER_LIFE: Duration = Duration::from_secs(6 * 3600);

/// Settings for [`Channel::start`].
#[derive(Clone)]
pub struct ChannelConfig {
    /// This device's site membership: the channel works only once it is enrolled.
    pub enrollment: Arc<Enrollment>,
    /// UDP port to listen on (and TCP, the same number, §E.12.8); 0 (the default) picks
    /// one (the directory tells peers).
    pub port: u16,
    /// Cap on the file data this device sends, in bytes per second, all transfers
    /// together: 50 MB/s is `Some(50_000_000)`. `None` (the default): as fast as the
    /// network allows, still backing off for live video (§E.12.5). Can be changed later
    /// with [`Channel::set_max_rate`].
    pub max_rate: Option<u64>,
    /// How transfers react when live video reports trouble. Default:
    /// [`TroubleResponse::PerDevice`]. Can be changed later with
    /// [`Channel::set_trouble_response`].
    pub on_video_trouble: TroubleResponse,
    /// Where the status (§E.12.6) is advertised as a `metadata` receiver entry with
    /// `x-idn-*` properties: `None` (the default) is the trust authority's Discovery
    /// Server; a site that discovers through another server (an NDI 6.3 one) names it
    /// here so that its monitors see the status too.
    pub status_server: Option<String>,
    /// Only reaches out: this endpoint isn't announced in the directory, so peers can't
    /// open a connection to it (a program on a machine whose IDN Node holds the machine's
    /// endpoint, idn-node.md §N.25; the site's media library, §E.12.11). Requests,
    /// messages and fetches it starts work as usual.
    pub client_only: bool,
    /// Also listens on TCP, with the same port number, and connects over it to peers QUIC
    /// can't reach (where UDP is blocked, §E.12.8). Default: on; off turns off both the
    /// listener and the fallback.
    pub tcp: bool,
    /// How often a peer reached over TCP is tried over QUIC again: new connections go
    /// over TCP for this long, and a TCP connection in use is checked over QUIC this
    /// often and moves to QUIC once it answers (§E.12.8). Default: 60 s, or
    /// `IDN_CHANNEL_TCP_RETRY_S`; 1 s to 1 day (a value outside is taken as the nearer
    /// end).
    pub tcp_retry: Duration,
    /// How long a message being sent, a fetch or a file being served may go with nothing
    /// moving (a stream not opened, no byte written or read) before it fails (§E.12.8):
    /// a stalled peer doesn't hold a caller or a transfer's turn for ever. Default 60 s
    /// ([`STALL_DEFAULT`]); at least 1 s.
    pub stall: Duration,
    /// Testing: connects out over TCP only, as where UDP is blocked.
    #[doc(hidden)]
    pub tcp_only: bool,
}

/// [`ChannelConfig::stall`] by default.
pub const STALL_DEFAULT: Duration = Duration::from_secs(60);
/// How long a fetcher waits for the holder's answer, and a holder for the word that the
/// file was taken: longer than a stall, as the other side may first hash a large file
/// (one it hasn't served before; the one it just got) (§E.12.8).
const FETCH_ANSWER_WAIT: Duration = Duration::from_secs(600);

/// The shortest and longest [`ChannelConfig::tcp_retry`].
const TCP_RETRY_MIN: Duration = Duration::from_secs(1);
const TCP_RETRY_MAX: Duration = Duration::from_secs(24 * 3600);

/// `IDN_CHANNEL_TCP_RETRY_S`, or [`TCP_RETRY`].
fn tcp_retry_setting() -> Duration {
    tcp_retry_from(idn_common::switches::value("IDN_CHANNEL_TCP_RETRY_S").as_deref())
}

/// [`ChannelConfig::tcp_retry`] from the setting's text (seconds), if any.
fn tcp_retry_from(v: Option<&str>) -> Duration {
    v.and_then(|v| v.trim().parse::<u64>().ok())
        .map_or(TCP_RETRY, |s| clamp_tcp_retry(Duration::from_secs(s)))
}

/// `d` within 1 s … 1 day (a zero would try QUIC on every call; a huge one overflow).
fn clamp_tcp_retry(d: Duration) -> Duration {
    d.clamp(TCP_RETRY_MIN, TCP_RETRY_MAX)
}

/// Now plus `d`, or now when that can't be told (no panic on overflow).
fn later_by(d: Duration) -> Instant {
    let now = Instant::now();
    now.checked_add(d).unwrap_or(now)
}

/// `channel.max_rate_mbps`: `off` → no cap; a number → bytes per second.
fn site_max_rate(site: &crate::trust::Resolved) -> Option<Option<u64>> {
    match site.get("channel.max_rate_mbps")? {
        "off" => Some(None),
        v => v
            .parse::<f64>()
            .ok()
            .filter(|m| m.is_finite() && *m >= 0.0)
            .map(|m| Some((m * 1e6 / 8.0) as u64)),
    }
}

fn site_trouble(site: &crate::trust::Resolved) -> Option<TroubleResponse> {
    Some(match site.get("channel.trouble")? {
        "all" => TroubleResponse::AllTransfers,
        "off" => TroubleResponse::Off,
        "per-device" => TroubleResponse::PerDevice,
        _ => return None,
    })
}

/// How file transfers react when a live video session reports trouble: lost packets, or
/// frames skipped because the receiver is behind (§E.12.5). A slowed transfer runs at
/// half the speed it had, until 5 s after the last trouble report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TroubleResponse {
    /// Slow only the transfers with the device whose video is in trouble.
    #[default]
    PerDevice,
    /// Slow all of this device's transfers, whichever device the trouble is with (they
    /// often share the same network links).
    AllTransfers,
    /// Never slow transfers for video trouble. The background congestion control still
    /// backs off when the network gets busy.
    Off,
}

impl TroubleResponse {
    fn to_u8(self) -> u8 {
        match self {
            TroubleResponse::PerDevice => 0,
            TroubleResponse::AllTransfers => 1,
            TroubleResponse::Off => 2,
        }
    }

    fn from_u8(v: u8) -> Self {
        match v {
            1 => TroubleResponse::AllTransfers,
            2 => TroubleResponse::Off,
            _ => TroubleResponse::PerDevice,
        }
    }
}

impl ChannelConfig {
    /// Fills in what the site sets for this device (`options/1`, §E.20):
    /// `channel.max_rate_mbps` and `channel.trouble`. Call it first, then set the
    /// user's own values: local wins.
    pub fn apply_site(&mut self, site: &crate::trust::Resolved) {
        if let Some(r) = site_max_rate(site) {
            self.max_rate = r;
        }
        if let Some(t) = site_trouble(site) {
            self.on_video_trouble = t;
        }
    }

    /// Defaults for `enrollment`.
    pub fn new(enrollment: Arc<Enrollment>) -> Self {
        ChannelConfig {
            enrollment,
            port: 0,
            max_rate: None,
            on_video_trouble: TroubleResponse::PerDevice,
            status_server: None,
            client_only: false,
            tcp: true,
            tcp_retry: tcp_retry_setting(),
            stall: STALL_DEFAULT,
            tcp_only: false,
        }
    }
}

struct Conn {
    conn: Wire,
    /// The peer's certificate, checked: looked at again as new CRLs arrive.
    cert: Checked,
    /// Opened by this device (for the duplicate rule, §E.12.3).
    outgoing: bool,
    /// The peer endpoint's UDP port (over TCP: the same number). A device may run more than one endpoint (its IDN
    /// Node's, announced, and a program's that only reaches out): connections to
    /// different ones are kept side by side, and the duplicate rule applies only between
    /// connections to the same one (§E.12.3).
    port: u16,
    last_used: Arc<Mutex<Instant>>,
    /// File transfers under way on it, either way ([`Transfer`]): it isn't idle meanwhile.
    transfers: Arc<std::sync::atomic::AtomicUsize>,
}

/// At most this many endpoints of one device are kept connected; more: the least
/// recently used connection goes.
const MAX_ENDPOINTS: usize = 8;

/// The status this device reports (§E.12.6).
#[derive(Default)]
struct Status {
    app: String,
    activity: String,
    fields: Vec<(String, String)>,
    advertiser: Option<crate::discovery::ds::Advertiser>,
    /// The field names the advertiser declared.
    declared: Vec<String>,
}

/// A served file as last hashed: (path, size, modification time).
type FileKey = (PathBuf, u64, Option<std::time::SystemTime>);

/// This device's channel endpoint (§E.12). Runs until dropped.
pub struct Channel {
    /// This channel, for the tasks it starts.
    me: Weak<Channel>,
    endpoint: quinn::Endpoint,
    enrollment: Arc<Enrollment>,
    /// The port it announced to the site's directory (not a client-only one).
    announced: Option<u16>,
    my_fp: String,
    handler: Arc<dyn Handler>,
    /// Live connections by device fingerprint: one per endpoint of that device.
    conns: Mutex<BTreeMap<String, Vec<Conn>>>,
    /// Files offered with `push`, by id.
    /// Files offered with [`Channel::push`], and since when: withdrawn after
    /// [`OFFER_LIFE`] (they stayed for the channel's life).
    offers: Mutex<BTreeMap<String, Offer>>,
    /// Announced endpoints that didn't answer, by device fingerprint, and when.
    open_failed: Mutex<BTreeMap<String, Instant>>,
    /// The shared cap (bytes per second, 0: none) and its bucket.
    max_rate: AtomicU64,
    cap: Arc<TokenBucket>,
    /// [`TroubleResponse`], as stored by `to_u8`.
    trouble: std::sync::atomic::AtomicU8,
    serving: Arc<tokio::sync::Semaphore>,
    status: Mutex<Status>,
    status_server: Option<String>,
    /// Hashes of files served, by (path, size, modification time).
    hashes: Mutex<BTreeMap<FileKey, String>>,
    /// TLS with the certificate held ([`Channel::tls`]).
    tls: Mutex<Tls>,
    /// Connections out over TCP too (§E.12.8).
    tcp: bool,
    /// The TCP port listened on, if any (the UDP port's number).
    tcp_port: Option<u16>,
    tcp_retry: Duration,
    /// [`ChannelConfig::stall`].
    stall: Duration,
    /// Peers reached over TCP, by fingerprint, and until when that way first.
    tcp_until: Mutex<BTreeMap<String, Instant>>,
    tcp_only: AtomicBool,
    /// Ends the TCP listener.
    tcp_stop: Arc<tokio::sync::Notify>,
}

/// The TLS of a channel's connections, made from one certificate of this device.
#[derive(Clone)]
struct Tls {
    creds: Arc<DeviceCreds>,
    quic_client: quinn::ClientConfig,
    tcp_client: Arc<rustls::ClientConfig>,
    tcp_server: Arc<rustls::ServerConfig>,
}

impl Tls {
    /// With `creds`, and what the QUIC endpoint answers with.
    fn of(creds: Arc<DeviceCreds>) -> io::Result<(Tls, quinn::ServerConfig)> {
        let mut server = creds.server_config(ALPN)?;
        server.max_early_data_size = 0;
        // The same TLS over TCP, where UDP is blocked (§E.12.8).
        let tcp_server = Arc::new(server.clone());
        let server =
            quinn::crypto::rustls::QuicServerConfig::try_from(server).map_err(io::Error::other)?;
        let mut quic_server = quinn::ServerConfig::with_crypto(Arc::new(server));
        quic_server.transport_config(transport());
        let client = creds.client_config(ALPN)?;
        let tcp_client = Arc::new(client.clone());
        let client =
            quinn::crypto::rustls::QuicClientConfig::try_from(client).map_err(io::Error::other)?;
        let mut quic_client = quinn::ClientConfig::new(Arc::new(client));
        quic_client.transport_config(transport());
        let tls = Tls {
            creds,
            quic_client,
            tcp_client,
            tcp_server,
        };
        Ok((tls, quic_server))
    }
}

#[cfg(test)]
mod tests;
