//! The device side of site trust (§E.10.2–§E.10.7): identity, joining, the pinned CA,
//! the cached CRL, and closing sessions with revoked peers.

use super::pki::{Anchor, DeviceCreds, KeyFile};
use super::proto::{self, b64, unb64};
use crate::secure::SiteKey;
use crate::xml::Element;
use idn_common::err::other as err;
use idn_common::sync::LockOk as _;
use idn_common::sync::RwLockOk as _;
use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

mod connect;
mod directory;
mod join;
mod keys;
mod lan;
mod node;
mod pairs;
mod state;
pub use connect::site_answers_at;
pub use pairs::PairLease;

/// What this device is, as shown in the authority's UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DeviceRole {
    /// An application with outputs and/or inputs (the usual case).
    #[default]
    App,
    /// Only sends.
    Output,
    /// Only receives.
    Input,
}

impl DeviceRole {
    fn as_str(self) -> &'static str {
        match self {
            DeviceRole::App => "app",
            DeviceRole::Output => "output",
            DeviceRole::Input => "input",
        }
    }
}

/// Settings for [`Enrollment::start`].
#[derive(Clone)]
pub struct EnrollmentConfig {
    /// The IDN Discovery Server that hosts the site authority (`host` or `host:port`).
    pub discovery_server: String,
    /// Where this device keeps its key, certificate, the site CA and revocation list.
    pub state_dir: PathBuf,
    /// The name the authority shows, e.g. `BOOTH-PC (Presentation)`.
    pub name: String,
    /// App, output or input.
    pub role: DeviceRole,
    /// The site passphrase: if set, the device joins without anyone approving it, where the
    /// site has the same one, until a device is revoked there (then by approval, until the
    /// passphrase is changed). At least [`MIN_PASSPHRASE`](crate::secure::MIN_PASSPHRASE)
    /// characters. Also enables `secure/1` with devices outside the site.
    pub passphrase: Option<String>,
}

impl std::fmt::Debug for EnrollmentConfig {
    /// Secrets never shown.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // (Every field named: a new one is weighed here.)
        let Self {
            discovery_server,
            state_dir,
            name,
            role,
            passphrase: _,
        } = self;
        f.debug_struct("EnrollmentConfig")
            .field("discovery_server", discovery_server)
            .field("state_dir", state_dir)
            .field("name", name)
            .field("role", role)
            .field("passphrase", &idn_common::secret::hidden(&self.passphrase))
            .finish()
    }
}

/// A site audio transmitter as its authority lists it (§E.12.12).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SiteTx {
    pub name: String,
    pub channels: u16,
    /// The machine sending it.
    pub machine: String,
    /// Where its sound comes from, as the sending program said (§A.16); `None`: not said.
    pub origin: Option<crate::node::routing::AudioOrigin>,
}

/// A device's channel endpoint, from the authority's directory (§E.12.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    /// The device's key fingerprint (§E.10.1).
    pub fingerprint: String,
    /// Its name, as enrolled.
    pub name: String,
    /// `output`, `input` or `app`.
    pub kind: String,
    /// Where its channel endpoint listens.
    pub address: SocketAddr,
    /// It also listens on TCP, with the same port number (§E.12.8).
    pub tcp: bool,
}

impl DirEntry {
    fn parse(e: &Element) -> Option<Self> {
        let ip: std::net::IpAddr = e.attr("address")?.parse().ok()?;
        let port: u16 = e.attr("port")?.parse().ok()?;
        Some(DirEntry {
            fingerprint: e.attr("fp")?.to_owned(),
            name: e.attr("name").unwrap_or("").to_owned(),
            kind: e.attr("kind").unwrap_or("app").to_owned(),
            address: SocketAddr::new(ip, port),
            tcp: matches!(e.attr("tcp"), Some("1" | "true")),
        })
    }
}

/// The machine settings held by the IDN Node (see [`Enrollment::node_machine`]).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NodeMachine {
    /// The device name, the `HOST` in `HOST (name)`.
    pub name: Option<String>,
    /// The Discovery Server, as it is now (see [`Enrollment::list_address`]).
    pub discovery_server: Option<String>,
    /// The network interface (an IPv4 address of the machine).
    pub interface: Option<std::net::Ipv4Addr>,
}

/// The [`TrustState::Error`] of a join with a typed code at a site that takes none. Nothing
/// is asked of that site until the person asks again, without a code
/// ([`Enrollment::retry_now`]), or types another.
pub const CODE_NOT_TAKEN: &str = "this site takes no join codes, so it was not asked to let \
    this device in: check that it is the right site; to join by approval instead, ask again \
    without a code";

/// Where a device stands with the site authority.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrustState {
    /// Contacting the authority.
    Starting,
    /// The Discovery Server isn't an IDN site authority (an NDI server, or trust not
    /// enabled). The device keeps using the passphrase (`secure/1`) if one is set.
    NoAuthority,
    /// The authority's pairing window is closed: open it there ("Add device"). The device
    /// keeps asking every few seconds.
    WaitingForPairing,
    /// Waiting for approval. Show `code` ([`show_code`](super::show_code)): it must match
    /// the code the authority shows.
    Pending {
        /// The confirmation code: six digits, e.g. `482913` (shown `482 913`).
        code: String,
    },
    /// Approved by the authority, waiting for this device's person to confirm that the
    /// authority shows `code` too ([`Enrollment::confirm_code`]; only when
    /// [`Enrollment::confirm_codes`] is on): only then is the site trusted (else a rogue
    /// authority could approve on its own).
    ConfirmCode {
        /// The confirmation code: six digits, e.g. `482913` (shown `482 913`).
        code: String,
    },
    /// Enrolled: sessions with other enrolled devices use `secure/2`. `connected` tells
    /// whether the authority is reachable right now (not needed for sessions).
    Enrolled {
        /// The authority is reachable.
        connected: bool,
    },
    /// The site's join mode needs a code typed on this device (`code_and_approval`,
    /// §E.10.10): one from its Site Manager ([`Enrollment::join_with_code`]).
    CodeNeeded,
    /// The typed code was right; waiting for an operator to approve (`code_and_approval`).
    CodeAccepted,
    /// The typed code wasn't one the site issued. `left`: the most tries the site's codes
    /// have left (0: used up, ask for a new one). Type it again, or Try again to ask for
    /// approval where the site allows that.
    WrongCode {
        /// Tries left.
        left: u32,
    },
    /// The site has no code waiting: the typed code expired, was used, or burned. Ask
    /// the Site Manager for a new one. (A state of this machine's join, `code_expired` as its
    /// name; not the refusal code of the same word, which is an answer's `code`.)
    CodeExpired,
    /// The authority denied this device.
    Denied,
    /// The authority revoked this device; it no longer has a certificate.
    Revoked,
    /// Something went wrong (shown to the operator); retried, but for a join that only the
    /// person may ask for again, as the text then says ([`CODE_NOT_TAKEN`]).
    Error(String),
}

impl TrustState {
    /// The name of every state, as [`name`](Self::name) gives them.
    pub const NAMES: [&'static str; 13] = [
        "starting",
        "no_authority",
        "waiting",
        "pending",
        "confirm",
        "code_needed",
        "code_accepted",
        "wrong_code",
        "code_expired",
        "enrolled",
        "denied",
        "revoked",
        "error",
    ];

    /// The state's wire name: the IDN Node's `<identity state>` and status (idn-node.md
    /// §N.11), and the Android display's trust events. The one mapping: read back with
    /// [`from_name`](Self::from_name).
    pub fn name(&self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::NoAuthority => "no_authority",
            Self::WaitingForPairing => "waiting",
            Self::Pending { .. } => "pending",
            Self::ConfirmCode { .. } => "confirm",
            Self::CodeNeeded => "code_needed",
            Self::CodeAccepted => "code_accepted",
            Self::WrongCode { .. } => "wrong_code",
            Self::CodeExpired => "code_expired",
            Self::Enrolled { .. } => "enrolled",
            Self::Denied => "denied",
            Self::Revoked => "revoked",
            Self::Error(_) => "error",
        }
    }

    /// The state named `name` (see [`name`](Self::name)), with its values read through
    /// `value` by key: `code` (pending, confirm), `connected` (enrolled, `"true"`), `left`
    /// (wrong_code) and `error` (error). A value that is missing reads as empty, false or
    /// 0 (`error` as "error"). `None` for a name no state has.
    pub fn from_name<'a>(name: &str, value: impl Fn(&str) -> Option<&'a str>) -> Option<Self> {
        let code = || value("code").unwrap_or("").to_owned();
        Some(match name {
            "starting" => Self::Starting,
            "no_authority" => Self::NoAuthority,
            "waiting" => Self::WaitingForPairing,
            "pending" => Self::Pending { code: code() },
            "confirm" => Self::ConfirmCode { code: code() },
            "code_needed" => Self::CodeNeeded,
            "code_accepted" => Self::CodeAccepted,
            "wrong_code" => Self::WrongCode {
                left: value("left").and_then(|l| l.parse().ok()).unwrap_or(0),
            },
            "code_expired" => Self::CodeExpired,
            "enrolled" => Self::Enrolled {
                connected: value("connected") == Some("true"),
            },
            "denied" => Self::Denied,
            "revoked" => Self::Revoked,
            "error" => Self::Error(value("error").unwrap_or("error").to_owned()),
            _ => return None,
        })
    }
}

/// Live sessions with enrolled peers, by what their certificates say, closed when revoked.
type Sessions = Mutex<Vec<(super::pki::CertInfo, TcpStream)>>;

/// A relay's pairing codes from the site, by request number: (code, until, seconds left).
/// Pairing codes answered, by request: the code, until when and the seconds left; or why
/// none (this machine isn't a pairing relay).
type PairingAnswers = std::collections::BTreeMap<u64, Result<(String, u64, u64), String>>;

/// This device's membership of a site (§E.10). Start one per application and pass it to
/// [`SecureConfig::with_site`](crate::secure::SecureConfig::with_site); sessions with
/// other enrolled devices are then encrypted with per-device certificates.
///
/// ```no_run
/// use idn_open_protocol::trust::{Enrollment, EnrollmentConfig, DeviceRole, TrustState, show_code};
/// use std::time::Duration;
///
/// # fn main() -> std::io::Result<()> {
/// let me = Enrollment::start(EnrollmentConfig {
///     discovery_server: "192.168.1.10".into(),
///     state_dir: "/var/lib/myapp/idn-device".into(),
///     name: "BOOTH-PC (Presentation)".into(),
///     role: DeviceRole::App,
///     passphrase: Some("St Mark's AV team".into()), // joins by itself
/// })?;
/// while let Some(state) = me.recv(Duration::from_secs(1)) {
///     if let TrustState::Pending { code } = &state {
///         println!("Approve this device on the server. Code: {}", show_code(code));
///     }
/// }
/// # Ok(())
/// # }
/// ```
pub struct Enrollment {
    /// Talking to the authority itself, or through the machine's IDN Node.
    node: Option<Arc<crate::node::Conn>>,
    /// The machine's network interface as the Node has it set, if any.
    node_interface: Option<std::net::Ipv4Addr>,
    /// The Discovery Server's address as the Node says it, now. (Without a Node: none, the
    /// membership's own is in `cfg`.)
    list: Arc<crate::discovery::ListAddress>,
    /// The identity for `link/1` mode `open` built from this device's key (§E.11.4).
    open_identity: std::sync::OnceLock<Arc<crate::link::Identity>>,
    /// The channel endpoint port to announce to the authority (§E.12.2), once set.
    /// With whether it listens on TCP too (§E.12.8).
    endpoint: Mutex<Option<(u16, bool)>>,
    /// The directory of channel endpoints, by fingerprint; `None` until asked for.
    directory: Mutex<Option<BTreeMap<String, DirEntry>>>,
    /// The site's device count, as its authority said with the directory (§E.12.2).
    site_devices: Mutex<Option<usize>>,
    /// The site's audio transmitters `(name, channels, machine)` as its authority last
    /// said (§E.12.12), and when they were asked for.
    site_txs: Mutex<(Vec<SiteTx>, Option<Instant>)>,
    /// The trust connection's writer, while connected.
    trust_writer: Mutex<Option<TcpStream>>,
    /// The revocation lists the site has or was sent on this trust connection, as this
    /// device holds them ([`Enrollment::offer_crl`]).
    crl_offered: Mutex<Vec<u8>>,
    cfg: EnrollmentConfig,
    key: KeyFile,
    site: RwLock<Option<Arc<SiteKey>>>,
    creds: RwLock<Option<Arc<DeviceCreds>>>,
    state: Mutex<TrustState>,
    /// Why the server's name can't be looked up now ([`Enrollment::lookup_error`]).
    lookup_error: Mutex<Option<String>>,
    /// Why the site certificate in its folder can't be read, while it can't.
    creds_unread: Mutex<Option<String>>,
    events: (Mutex<VecDeque<TrustState>>, Condvar),
    sessions: Sessions,
    stop: AtomicBool,
    /// This enrollment, weakly: when the background thread holds the only strong
    /// reference, the application has let it go.
    me: std::sync::OnceLock<std::sync::Weak<Enrollment>>,
    /// The site's options (§E.20), the latest document received (or kept from the last
    /// run), and a wake-up for waiters.
    options: Mutex<Arc<super::options::SiteOptions>>,
    /// The CA fingerprint of the site the options came from (`options.ca`): another
    /// site's options give way to the new site's whatever their version (
    /// a previous site's higher version kept its options in force).
    options_ca: Mutex<String>,
    options_cv: Condvar,
    /// Pairings relayed for clients (idn-node.md §N.42.3): the next ticket, and each
    /// ticket's answer once it came.
    key_answers: Mutex<(
        u64,
        std::collections::BTreeMap<u64, Option<super::KeyGrant>>,
    )>,
    /// Relayed pairings whose typed code the site refused (still waiting), by ticket.
    key_code_wrong: Mutex<std::collections::BTreeSet<u64>>,
    /// The site's answers to this relay's pairing-code requests, by request number.
    pairing_codes: (Mutex<PairingAnswers>, Condvar),
    /// Ends the current wait early ([`Enrollment::retry_now`]).
    kick: AtomicBool,
    /// The IDN Node's "require encryption" for the machine, as it last said (its
    /// `identity`, sent again on every change): read at each connection.
    node_require: AtomicBool,
    /// Settings the authority sent for the IDN Node holding this membership
    /// (idn-node.md §N.11.2), in order.
    node_sets: (Mutex<VecDeque<Element>>, Condvar),
    /// The machine's linked computers, as the IDN Node last gave them (§E.28): empty
    /// while the machine is in a site, or without a Node.
    pairs: RwLock<Arc<Vec<super::pair::Linked>>>,
    /// Sessions using each linked computer now (by fingerprint), told to the IDN Node: a
    /// link for this time only ends with the last (§E.28).
    pair_uses: Mutex<std::collections::HashMap<String, usize>>,
    /// Live `pair/1` sessions (the link's fingerprint, the socket): closed when that link
    /// is removed — an unlinked computer in control went on until it chose to leave (a bug
    /// round).
    pair_sessions: Mutex<Vec<(String, TcpStream)>>,
    /// Joins by code wait for this device's person to confirm the code (the IDN Node turns
    /// it on), and their answer.
    confirm_codes: AtomicBool,
    confirmation: (Mutex<Option<bool>>, Condvar),
    /// A join code typed on this device (§E.10.10), for the next join: used up by the
    /// site's answer (a connection lost before one keeps it for the next try).
    typed_code: Mutex<Option<String>>,
    /// The code the join on the wire carries (`None`: a join without one). Another typed
    /// while it waits: that join gives way to one with it.
    code_in_use: Mutex<Option<String>>,
    /// Started with a typed code ([`Enrollment::start_with_code`]), and the person hasn't asked
    /// for a join without one since ([`Enrollment::retry_now`]): none is made by itself.
    only_with_code: AtomicBool,
    /// The join under way answered a code challenge: the typed code was tried.
    code_tried: AtomicBool,
    /// The site's join mode as its authority said at the last hello (`None`: not known
    /// yet, or an authority from before join modes).
    site_mode: Mutex<Option<super::JoinMode>>,
    /// The machine's certificate for its HTTPS ports (§E.10.11), and when to look at it
    /// again.
    lan: lan::Held,
}

impl std::fmt::Debug for Enrollment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Enrollment({}, {:?})",
            &self.key.fingerprint()[..16],
            self.state()
        )
    }
}

enum JoinOutcome {
    Enrolled,
    Closed,
    Denied,
    NoAuthority,
    /// Approved by code, but this device's person didn't confirm the code (§E.10.4): the
    /// join withdrawn, and not asked for again until the person does.
    Unconfirmed,
    /// The typed code was wrong: tries left (§E.10.10).
    WrongCode(u32),
    /// No code waits at the site.
    CodeExpired,
    /// The site needs a typed code.
    CodeNeeded,
    /// A code was typed, and the site takes none.
    CodeNotTaken,
    /// Too many wrong codes from this address: seconds to wait.
    CodeLimited(u64),
}

/// Whether a tracked session's socket is still open, without disturbing the session
/// using it. The socket is a dup of the live one, and O_NONBLOCK is shared by every dup:
/// setting it to peek made the session's own blocking reads fail now and then, cutting
/// live sessions. A per-call non-blocking peek (MSG_DONTWAIT) touches no shared state.
#[cfg(unix)]
fn session_alive(t: &TcpStream) -> bool {
    let mut b = [std::mem::MaybeUninit::<u8>::uninit(); 1];
    match socket2::SockRef::from(t).recv_with_flags(&mut b, libc::MSG_PEEK | libc::MSG_DONTWAIT) {
        Ok(n) => n > 0, // 0: the peer closed
        Err(e) => e.kind() == io::ErrorKind::WouldBlock,
    }
}

#[cfg(not(unix))]
fn session_alive(t: &TcpStream) -> bool {
    t.peer_addr().is_ok()
}

/// A connection to the authority. A trust connection can stay quiet for days (a pending
/// join waits for the operator, an enrolled session for the next CRL), so TCP keepalive
/// notices an authority host that vanished without closing (power loss, cable pull) and
/// the device reconnects instead of waiting forever; a write timeout bounds a stalled one.
/// The system sends no keepalive probes while something sent is unacknowledged, and a
/// machine reports every few seconds: that has a limit of its own
/// ([`UNACKNOWLEDGED`](crate::transport::UNACKNOWLEDGED)), where the system has one; an
/// enrolled device's session also asks the authority itself ([`proto::PING`]), on every system.
/// (The connection to an address the authority had left counted as up for a quarter of an
/// hour, and the site was looked for nowhere else meanwhile.)
fn trust_socket(server: SocketAddr) -> io::Result<TcpStream> {
    let s = crate::discovery::ds::connect_server(server, Duration::from_secs(2))?;
    crate::transport::keepalive(&s, Duration::from_secs(5));
    crate::transport::user_timeout(&s, crate::transport::UNACKNOWLEDGED);
    s.set_write_timeout(Some(crate::transport::WRITE_TIMEOUT))?;
    Ok(s)
}

impl Enrollment {
    /// A membership with these settings and this device key, and nothing known yet: no site,
    /// no credentials, no Node. What starts one ([`Enrollment::start`], or from the IDN
    /// Node) sets what it knows before it is shared.
    fn empty(cfg: EnrollmentConfig, key: KeyFile) -> Enrollment {
        Enrollment {
            node: None,
            node_interface: None,
            list: Default::default(),
            open_identity: std::sync::OnceLock::new(),
            endpoint: Mutex::new(None),
            directory: Mutex::new(None),
            site_devices: Mutex::new(None),
            site_txs: Mutex::new((Vec::new(), None)),
            trust_writer: Mutex::new(None),
            crl_offered: Default::default(),
            cfg,
            key,
            site: RwLock::new(None),
            creds: RwLock::new(None),
            state: Mutex::new(TrustState::Starting),
            lookup_error: Mutex::new(None),
            creds_unread: Mutex::new(None),
            events: Default::default(),
            sessions: Mutex::new(Vec::new()),
            stop: AtomicBool::new(false),
            me: Default::default(),
            options: Default::default(),
            options_ca: Mutex::new(String::new()),
            options_cv: Condvar::new(),
            key_answers: Mutex::new((1, Default::default())),
            pairing_codes: Default::default(),
            key_code_wrong: Default::default(),
            kick: AtomicBool::new(false),
            node_require: AtomicBool::new(false),
            node_sets: Default::default(),
            pairs: Default::default(),
            pair_uses: Default::default(),
            pair_sessions: Default::default(),
            confirm_codes: AtomicBool::new(false),
            confirmation: Default::default(),
            typed_code: Mutex::new(None),
            code_in_use: Mutex::new(None),
            only_with_code: AtomicBool::new(false),
            code_tried: AtomicBool::new(false),
            site_mode: Mutex::new(None),
            lan: Default::default(),
        }
    }

    /// Ends this membership now: its connection to the site closed at once and nothing
    /// more acted on (no certificate written or forgotten), its background work ending. For
    /// a holder that replaces it with another (the IDN Node switching sites, idn-node.md
    /// §N.43); otherwise dropping the last holder ends it within a second.
    pub fn close(&self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(s) = self.trust_writer.lock_ok().as_ref() {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
    }
}

impl Drop for Enrollment {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Sleeps `d` unless the enrollment goes away meanwhile.
/// Sleeps `d` unless the enrollment goes away (false) or is kicked (returns early).
fn pause(weak: &std::sync::Weak<Enrollment>, d: Duration) -> bool {
    // (A wait no clock can add is a year's.)
    let now = Instant::now();
    let end = now
        .checked_add(d)
        .unwrap_or(now + Duration::from_secs(365 * 24 * 3600));
    while Instant::now() < end {
        match weak.upgrade() {
            Some(e) if !e.stop.load(Ordering::Relaxed) => {
                // (With what was set before it: `typed_code`, `only_with_code`.)
                if e.kick.swap(false, Ordering::Acquire) {
                    return true;
                }
            }
            _ => return false,
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    true
}

/// A code typed while a join waited (`recv_while_wanted`'s error): that join gives way.
#[derive(Debug)]
pub(super) struct CodeTyped;

impl std::fmt::Display for CodeTyped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a code was typed")
    }
}

impl std::error::Error for CodeTyped {}

/// Site credentials issued without the network (spec/extensions/idn-node.md §N.11.7: an IDN
/// Appliance making its own site, its Node issuing its own certificate from the new
/// site's authority before the Site Manager runs): `ca_der` the site's CA and `cert_der`
/// the certificate for the key in `state_dir`, checked (signed by that CA, for that key)
/// and kept where an [`Enrollment`] on `state_dir` finds them at its start.
pub fn install_issued(
    state_dir: &std::path::Path,
    ca_der: &[u8],
    cert_der: &[u8],
) -> io::Result<()> {
    let anchor = Anchor::new(ca_der.to_vec())?;
    let info = anchor.verify(cert_der)?;
    let key = KeyFile::load_or_create(&state_dir.join("device.key"))?;
    if info.fingerprint != key.fingerprint() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the certificate is not for this device",
        ));
    }
    idn_common::fsutil::write_private(&state_dir.join("ca.crt"), ca_der)?;
    idn_common::fsutil::write_private(&state_dir.join("device.crt"), cert_der)?;
    Ok(())
}

#[cfg(test)]
mod tests;
