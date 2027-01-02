//! `link/1` (spec/extensions/idn-extensions.md §E.11): between two IDN peers, one QUIC
//! connection with real TLS 1.3 carries the control session and the media, always
//! encrypted. The receiver is the QUIC client and connects to the sender's TCP port
//! number on UDP.
//!
//! The security mode is chosen inside the TLS handshake by ALPN (§E.11.4): `s2` (device
//! certificates, `secure/2`), `s1` (the site certificate, `secure/1`) or `open`
//! (encrypted, unauthenticated, each device's own key). The control stream is bridged to
//! a loopback TCP pair, as `secure` does for TLS, so the session code works on a
//! `TcpStream` whatever carries it.

use crate::carrier::{
    Backlog, Kind as Media, MediaQueue, PlaceRules, Places, admit, message_len, read_len,
    read_length, read_message, write_framed, write_message,
};
use crate::frame::{Frame, Limits};
use crate::quic::server::MediaKind;
use crate::secure::{Creds, SecureConfig, SiteKey};
use crate::transport::receiver::Sink;
use crate::trust::pki::{DeviceCreds, KeyFile};
use idn_common::sync::LockOk as _;
use rustls::client::danger::{ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, WebPkiSupportedAlgorithms};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::sign::CertifiedKey;
use rustls::{DistinguishedName, SignatureScheme};
use std::collections::BTreeMap;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;

mod conn;
mod tls;
pub use conn::*;
use tls::*;

mod handoff;
mod identity;
mod media;
mod site_bytes;
pub mod site_media;
pub use handoff::*;
use site_bytes::{Bytes, LastHandle, RecvWay, SendWay};
mod verify;
#[cfg(all(test, target_os = "linux"))]
use media::HANDSHAKES_PER_ADDRESS;
pub use media::{announce, offered};
use verify::*;

/// The extension token (§E.11.2).
pub const TOKEN: &str = "link/1";
const ALPN: &str = "idn-link/1";
const SERVER_NAME: &str = "idn-link";
/// How long a receiver gives QUIC before also trying TCP (§E.11.3).
pub const QUIC_HEAD_START: Duration = Duration::from_millis(250);
/// Liveness (§E.11.6): a vanished peer is noticed in about the time of the TCP path.
const KEEP_ALIVE: Duration = Duration::from_secs(1);
const IDLE_TIMEOUT: Duration = Duration::from_secs(6);
/// How long the sender waits for a handshake, then for the control stream.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const CONTROL_TIMEOUT: Duration = Duration::from_secs(5);
/// Handshakes in progress on one sender at once; more are refused.
const MAX_HANDSHAKES: usize = 64;
/// Bytes quinn may hold unacknowledged, pictures and sound together: a receiver behind skips
/// frames. Other than on the other QUIC carriers (a stream's window half of the connection's),
/// the windows alone keep no room for the sound: with a stream for each picture a stream's
/// window wouldn't bound the pictures together. Here it is the skipping by queueing delay
/// ([`LinkMedia::send`]) that does, what may wait over the congestion window ([`OnTheWay`]),
/// and the sound being written first.
const SEND_WINDOW: u64 = 2 << 20;
/// Sound is skipped only with this much of it waiting.
const SOUND_LIMIT: u64 = 2 << 20;
/// Media stream types (§E.11.5).
const STREAM_VIDEO: u8 = 1;
const STREAM_AUDIO: u8 = 2;
/// One video message on a stream of its own (`frames/1`, §E.13.2).
const STREAM_FRAME: u8 = 3;
/// Re-sent encrypted multicast messages (`mcast/1`, §E.17.6): each a u32 length, the
/// multicast stream byte, then the message with its trailer.
const STREAM_REPAIR: u8 = 4;
/// The `frames/1` extension token (§E.13).
pub const FRAMES_TOKEN: &str = "frames/1";

/// Application error codes in CONNECTION_CLOSE (§E.11.6).
pub mod code {
    /// Session over.
    pub const DONE: u32 = 0;
    /// Refused; the reason phrase says why.
    pub const REFUSED: u32 = 1;
    /// Protocol error.
    pub const PROTOCOL: u32 = 2;
    /// Going away (`x_idn_bye` was sent first).
    pub const GOING_AWAY: u32 = 3;
    /// A frame's stream reset because its deadline passed (`frames/1`, §E.13.2).
    pub const LATE: u32 = 4;
}

// ---------------------------------------------------------------------------------------
// Identity and key memory.

/// This device's key for links in mode `open` (§E.11.4), with its self-signed
/// certificate. Enrolled devices use their site-trust key instead (§E.10.1).
pub struct Identity {
    key: KeyFile,
    cert: CertificateDer<'static>,
}

/// Keys of peers seen in mode `open`, per peer name (trust on first use, §E.11.4). A
/// changed key is reported, never refused.
#[derive(Debug)]
pub struct KeyMemory {
    path: Option<PathBuf>,
    keys: Arc<Mutex<Remembered>>,
    /// The change count the file holds; held while the file is written (one at a time,
    /// each writing the keys as they are then).
    saved: Arc<Mutex<u64>>,
}

/// The keys as their file has them, oldest first: (fingerprint, peer name).
type KeptKeys = Vec<(String, String)>;

/// What a [`KeyMemory`] holds.
#[derive(Debug, Default)]
struct Remembered {
    /// The key and when it was last seen (a [`Remembered::seen`] count), by peer name.
    by_name: BTreeMap<String, (String, u64)>,
    /// How often the keys changed (what a save has caught up with).
    changes: u64,
    /// Counts checks: the most recent check has the highest.
    seen: u64,
    /// A writer thread is on its way or writing: no other one is started.
    writing: bool,
    /// The file couldn't be read: not written until it has been, its keys then joined with
    /// those seen meanwhile.
    unread: idn_common::fsutil::Unread,
    /// Writes of the file (for tests).
    #[cfg(test)]
    writes: u64,
}

/// Peer names a [`KeyMemory`] keeps; the one seen longest ago is dropped for a new one.
/// A receiver names itself as it likes, as often as it likes (`ndi_identify`), so without
/// a bound one connection could grow the memory and its file for ever. A site's peers
/// are a few dozen; 512 leaves room for many, with a file of at most about 0.5 MB (a
/// receiver's name is capped at 256 characters).
const MAX_PEERS: usize = 512;

/// The IDN link of a device (§E.11): its key for mode `open` and the keys of the peers
/// it has seen. Encryption with a passphrase or site trust comes from the device's
/// [`SecureConfig`].
#[derive(Debug, Clone)]
pub struct LinkConfig {
    /// This device's key for mode `open`.
    pub identity: Arc<Identity>,
    /// The keys of peers seen in mode `open`.
    pub keys: Arc<KeyMemory>,
}

// ---------------------------------------------------------------------------------------
// Modes and TLS.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Site,
    /// Linked computers (§E.28).
    Pair,
    Passphrase,
    Open,
}

/// The mode of one link (§E.11.4).
#[derive(Debug, Clone)]
pub enum Mode {
    /// Encrypted, not authenticated: each side's own key.
    Open,
    /// Authenticated: `secure/1` (passphrase), `secure/2` (device certificates) or
    /// `pair/1` (linked computers, §E.28).
    Secure(Creds),
}

/// What one side can use right now, and what it offers, in preference order.
#[derive(Debug)]
struct Local {
    site: Option<(Arc<DeviceCreds>, Arc<crate::trust::Enrollment>)>,
    pass: Option<Arc<SiteKey>>,
    identity: Arc<Identity>,
    /// The linked computers' fingerprints (§E.28): none in a site.
    pairs: Arc<Vec<String>>,
    /// The membership the links are of (a session's hold on a link is counted there).
    enrollment: Option<Arc<crate::trust::Enrollment>>,
    offers: Vec<(Kind, Vec<u8>)>,
}

/// Checks the peer's certificate: it must belong to a mode this side offers (the exact
/// mode is checked after the handshake, `negotiated`).
#[derive(Debug)]
struct Verifier {
    local: Arc<Local>,
    algs: WebPkiSupportedAlgorithms,
}

const KINDS: [Kind; 4] = [Kind::Site, Kind::Pair, Kind::Passphrase, Kind::Open];

/// The server's check of the client certificate, and the mode hint in its request.
#[derive(Debug)]
struct ClientVerifier {
    inner: Verifier,
    /// The mode the server's certificate resolver chose for this connection.
    chosen: Arc<Mutex<Option<Kind>>>,
    hints: [Vec<DistinguishedName>; 4],
}

/// The client's certificate: the one of the mode the server names in its request.
#[derive(Debug)]
struct ClientCert {
    local: Arc<Local>,
    provider: Arc<CryptoProvider>,
}

/// The server's certificate: the one of the first mode in its own order that the client
/// offered, as rustls selects the ALPN.
#[derive(Debug)]
struct ServerCert {
    local: Arc<Local>,
    provider: Arc<CryptoProvider>,
    chosen: Arc<Mutex<Option<Kind>>>,
}

// ---------------------------------------------------------------------------------------
// The control stream bridge.

// ---------------------------------------------------------------------------------------
// Sender side.

/// A link session accepted by a [`LinkServer`].
pub struct Accepted {
    /// The control stream (plaintext end of the bridge).
    pub control: TcpStream,
    /// The receiver's address.
    pub peer: SocketAddr,
    /// The negotiated mode.
    pub mode: Mode,
    /// Fingerprint of the receiver's key (for the key memory in mode `open`).
    pub peer_fingerprint: String,
    /// The receiver's certificate (DER).
    pub peer_cert: Vec<u8>,
    /// The connection, for the media streams.
    pub conn: LinkConn,
}

/// The sender's handle on one link: opens the media streams, closes with a code.
#[derive(Clone)]
pub struct LinkConn(quinn::Connection);

/// The repair stream of one link (§E.17.6).
pub struct LinkRepairs {
    tx: tokio::sync::mpsc::Sender<bytes::Bytes>,
}

/// The media streams of one link: queue messages with [`LinkMedia::send`].
pub struct LinkMedia {
    queue: MediaQueue,
    conn: quinn::Connection,
    /// Which pictures the connection's queueing delay leaves out.
    skipping: Mutex<Skipping>,
    /// The time a picture has to arrive (µs).
    deadline_us: Arc<AtomicU64>,
    /// Per-frame streams: the pictures on their way.
    on_the_way: Option<Arc<OnTheWay>>,
}

/// The sender's link endpoint: QUIC on UDP at the sender's TCP port number (§E.11.1).
pub struct LinkServer {
    endpoint: quinn::Endpoint,
    port: u16,
}

// ---------------------------------------------------------------------------------------
// Receiver side.

/// A link session the receiver opened.
pub struct LinkClient {
    /// The control stream (plaintext end of the bridge).
    pub control: TcpStream,
    /// The negotiated mode.
    pub mode: Mode,
    /// Fingerprint of the sender's key (for the key memory in mode `open`).
    pub peer_fingerprint: String,
    /// The sender's certificate (DER).
    pub peer_cert: Vec<u8>,
    conn: quinn::Connection,
    /// Per-frame streams: frames that completed after a newer one was delivered.
    late: Arc<AtomicU64>,
    /// Why the connection ended, as first seen.
    first_close: Arc<std::sync::OnceLock<quinn::ConnectionError>>,
    /// Set by the receiver when the session this link carried has ended or been replaced:
    /// what its reader still hands over belongs to no session (an input's own flag, see
    /// `Input::link_sink`).
    pub ended: Arc<std::sync::atomic::AtomicBool>,
    /// Set by the receiver once this link is one of two roads to the sender: its media is
    /// compared with the other's from then on (an input's own, see `Input::link_sink`).
    pub(crate) tap: crate::input::RoadTap,
}

/// Makes every link server ignore incoming connections, as if UDP were blocked. For
/// testing the fallback.
#[doc(hidden)]
pub static SIMULATE_BLOCKED: AtomicBool = AtomicBool::new(false);

/// Makes every link server wait this long before answering a handshake (0: no wait), as
/// on a slow or lossy network. For testing the move from TCP to the link.
#[doc(hidden)]
pub static SIMULATE_SLOW_MS: AtomicU64 = AtomicU64::new(0);

// ---------------------------------------------------------------------------------------
// The site link (roadmap R.18): a connection between two
// sites of one site trust, carried on the remote machine's link to the Site Manager
// (idn-node.md §N.14.2). What it carries is the caller's: messages on streams, blocking calls for code
// outside the runtime.

/// A site link to a machine of the same site, on a byte stream whose carrier (the
/// machine link) vouches for the peer ([`SiteConn::over`]).
#[derive(Clone)]
pub struct SiteConn {
    way: Arc<Bytes>,
    /// Shared by the handles: the link ends as the last goes.
    _last: Arc<LastHandle>,
    /// The peer's name, as its carrier knows it.
    pub peer_name: String,
    /// The peer's key fingerprint.
    pub peer_fingerprint: String,
    /// The peer's address as seen here.
    pub peer: SocketAddr,
}

/// The sending end of a stream, carrying messages (a 4-byte length, then the bytes).
pub struct SiteSend(SendWay);
/// The receiving end of a stream of messages.
pub struct SiteRecv(RecvWay);

/// The largest message on a site link (a 4K keyframe fits).
const SITE_MAX_MESSAGE: usize = 64 << 20;

#[cfg(test)]
mod tests;
