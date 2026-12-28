//! The site authority (§E.10.1, §E.10.4–§E.10.8): runs inside an IDN Discovery Server,
//! issues device certificates, keeps the revocation list, and is driven by the
//! application's UI (in-process).

use idn_common::err::other as err;
use idn_common::sync::LockOk as _;
use idn_open_protocol::secure::SiteKey;
use idn_open_protocol::trust::pki::{Anchor, Ca, CertInfo, DeviceCreds, KeyFile};
use idn_open_protocol::trust::proto::{self, b64, unb64};
use idn_open_protocol::xml::Element;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{self, Read};
use std::net::{IpAddr, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

mod join_codes;
mod key_requests;
pub use idn_open_protocol::trust::{KeyGrant, KeyStatus};
pub use key_requests::KeyRequest;
mod alerts;
mod devices;
pub use devices::TakenBack;
mod lan_certs;
mod node_traffic;
mod nodes;
pub use node_traffic::NodeTraffic;
pub use nodes::NodeLink;
mod join;
mod session;
mod site_options;
mod store;
pub use store::{
    CODES_PART, CRL_NUMBER_PART, DENIED_PART, DEVICES_PART, ListFiles, ListStore, PARTS,
    PASSPHRASES_SPENT_PART, RELAYS_PART, REVOKED_PART,
};
mod tokens;
pub use alerts::{LogSnapshot, MachineAlert};
use alerts::{keep_report, safe_name};
use idn_common::code::Code;

/// Settings for [`Authority::open`].
#[derive(Clone)]
pub struct AuthorityConfig {
    /// Where the site CA key, the device list and the revocation list are kept. Back it
    /// up: losing the CA key means every device must join again.
    pub state_dir: PathBuf,
    /// The site passphrase, if devices may join automatically by knowing it ("hybrid"): no
    /// window, code or person is asked then. `None`: every device needs approval with the
    /// pairing window and code. It encrypts nothing here: the site's keys are files only
    /// this account can read, with or without it. At least
    /// [`MIN_PASSPHRASE`](idn_open_protocol::secure::MIN_PASSPHRASE) characters. After a
    /// revocation it isn't enough to join until it is changed
    /// ([`Authority::passphrase_joins`]).
    pub passphrase: Option<String>,
}

impl std::fmt::Debug for AuthorityConfig {
    /// Secrets never shown.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // (Every field named: a new one is weighed here.)
        let Self {
            state_dir,
            passphrase: _,
        } = self;
        f.debug_struct("AuthorityConfig")
            .field("state_dir", state_dir)
            .field("passphrase", &idn_common::secret::hidden(&self.passphrase))
            .finish()
    }
}

/// A device waiting for approval, as shown in the UI's approve/deny dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JoinRequest {
    /// Identifies the request for [`Authority::approve`] / [`Authority::deny`]. Never given
    /// to another request, a later start's included.
    pub id: u64,
    /// The name the device gives, e.g. `BOOTH-PC (Camera)`. Not proof of anything: compare
    /// the code.
    pub name: String,
    /// `output`, `input` or `app`.
    pub kind: String,
    /// The device's key fingerprint (64 hex digits).
    pub fingerprint: String,
    /// The confirmation code: six digits, e.g. `482913`, shown `482 913`
    /// ([`show_code`](idn_open_protocol::trust::show_code)). The same code must be shown on the device; if it
    /// differs, deny, since someone may be in between.
    pub code: String,
    /// Where the request came from.
    pub address: Option<IpAddr>,
    /// The device typed a valid join code (§E.10.10, join mode `code_and_approval`):
    /// `code` is empty, the typed code having proved the site to the device; approve by
    /// name and address.
    pub by_code: bool,
    /// When it asked (Unix seconds).
    pub asked_at: u64,
}

/// A device with a certificate from this site.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnrolledDevice {
    /// Key fingerprint.
    pub fingerprint: String,
    /// Its name in the site, as its certificate carries it: the one it asked with, or the
    /// one given as it was approved ([`Authority::approve`]).
    pub name: String,
    /// `output`, `input` or `app`.
    pub kind: String,
    /// Revoked: refused by every device, and its joins are refused until cleared.
    pub revoked: bool,
    /// Currently connected to the authority.
    pub online: bool,
    /// A pairing relay ([`Authority::set_relay`]): it may show the site's pairing codes
    /// for clients pairing through it.
    pub relay: bool,
}

/// Something that happened, for the UI (e.g. pop up the approve dialog).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthorityEvent {
    /// A device asks to join; show [`JoinRequest::code`] and offer approve/deny.
    JoinRequested(JoinRequest),
    /// A pending request was withdrawn (the device went away or the window closed).
    JoinCancelled(u64),
    /// A pending request was approved, but the device couldn't be put on the site (its
    /// record couldn't be kept): it isn't on it, and may ask again.
    JoinFailed {
        /// The request's id ([`JoinRequest::id`]).
        id: u64,
        /// The device's name.
        name: String,
        /// Its fingerprint.
        fingerprint: String,
        /// Why, for people.
        reason: String,
    },
    /// A device was approved (by the UI or the passphrase).
    Approved(EnrolledDevice),
    /// A device proved that it knows the site's passphrase, and joins by that alone: nobody
    /// was asked. Its [`Approved`](Self::Approved) follows.
    PassphraseUsed {
        /// The device's name.
        name: String,
        /// Its fingerprint.
        fingerprint: String,
    },
    /// Wrong passphrase proofs reached their limit: those from this address, or all
    /// together, aren't looked at for up to 10 minutes (such a device goes on to a code or
    /// approval).
    PassphraseWrong {
        /// The name the last one gave.
        name: String,
        /// Where it came from.
        address: Option<IpAddr>,
    },
    /// The passphrase alone lets no device join any more: this machine, which may know it,
    /// was revoked. Until the passphrase is changed, devices need a code or approval
    /// ([`Authority::passphrase_joins`]).
    PassphraseStopped {
        /// The revoked machine's name.
        name: String,
        /// Its fingerprint.
        fingerprint: String,
    },
    /// A machine held revocations the site had lost (restored from a backup made before
    /// them), offered on its trust connection: in force again ([`Authority::take_back`]).
    /// [`Revoked`](Self::Revoked) follows for each machine with an active certificate.
    TakenBack {
        /// The name of the machine that held them.
        name: String,
        /// Its fingerprint.
        fingerprint: String,
        /// What was taken.
        taken: TakenBack,
    },
    /// A request was denied.
    Denied {
        /// The device's name.
        name: String,
        /// Its fingerprint.
        fingerprint: String,
    },
    /// A device was revoked.
    Revoked(EnrolledDevice),
    /// A device approved by code withdrew: its person didn't confirm the code on it
    /// (§E.10.4). Its certificate is revoked; it isn't in the site.
    Withdrawn {
        /// The device's name.
        name: String,
        /// Its fingerprint.
        fingerprint: String,
    },
    /// A denied or revoked device asked again and was refused automatically.
    Refused {
        /// The name it gave.
        name: String,
        /// Its fingerprint (clear it to let it ask again).
        fingerprint: String,
    },
    /// A machine asks for the site's newest release for it (idn-node.md §N.42): the
    /// Site Manager answers through the machine's settings (`update_available`).
    UpdateCheck {
        /// The machine's fingerprint.
        fingerprint: String,
        /// Its product (`idn-media`, …).
        product: String,
        /// The build it runs.
        version: String,
    },
    /// A named API key was used on a machine of the site (idn-node.md §N.42): its
    /// `last_used`. Told at most once a minute a key by each program checking it.
    KeyUsed {
        /// The key's id (its tokens' subject `key:<id>`).
        key: String,
        /// The machine it was used on, as enrolled.
        machine: String,
    },
    /// A device typed the join code `id` (§E.10.10): the code is used up. It joins, or
    /// waits for approval (`code_and_approval`).
    CodeUsed {
        /// The code's id ([`JoinCodeInfo::id`](idn_open_protocol::trust::JoinCodeInfo::id)).
        id: u64,
        /// The device's name.
        name: String,
        /// Its fingerprint.
        fingerprint: String,
    },
    /// A device typed a code that isn't one the site issued (or stopped half-way): one
    /// try of each waiting code taken.
    CodeWrong {
        /// The name it gave.
        name: String,
        /// Where it came from.
        address: Option<IpAddr>,
        /// The most tries any waiting code has left.
        left: u32,
    },
    /// A machine of the site relays a client's pairing (idn-node.md §N.42.3): the client
    /// asks a key through it. The host decides
    /// ([`Authority::key_requests`], [`Authority::answer_key_request`]); the machine only
    /// passes it on.
    KeyRequested {
        /// The request's id (for the answer).
        id: u64,
        /// The client typed the pairing code this site gave its relay
        /// ([`Authority::pairing_code_for`]), checked here: a host that pairs on
        /// the PIN alone pairs it at once. False with no code or a wrong one.
        code_ok: bool,
        /// The client's name for people.
        client: String,
        /// The machine it came through: its name.
        via: String,
        /// And its fingerprint.
        via_fingerprint: String,
        /// The client typed a PIN (in [`Authority::key_requests`], not here).
        pin: bool,
    },
    /// A relayed key request gone unanswered: its machine disconnected, or 10 minutes
    /// passed.
    KeyRequestCancelled(u64),
    /// A machine left the site by itself (idn-node.md §N.42): its certificate revoked, it
    /// isn't listed, and it may ask to join again.
    Left {
        /// The device's name.
        name: String,
        /// Its fingerprint.
        fingerprint: String,
    },
    /// The join code `id` can't be used any more: its tries ran out, or (`replaced`) a
    /// newer code took its place.
    CodeBurned {
        /// The code's id.
        id: u64,
        /// A newer code took its place (the site holds at most 4).
        replaced: bool,
    },
}

impl AuthorityEvent {
    /// Whether the event only asks or tells (a request, a refusal, a notice): the first to
    /// go from a full queue. The others changed the site (a machine approved, revoked,
    /// withdrawn or gone, a code used or burned), and the host's lists follow them.
    fn passing(&self) -> bool {
        matches!(
            self,
            AuthorityEvent::JoinRequested(_)
                | AuthorityEvent::JoinCancelled(_)
                | AuthorityEvent::JoinFailed { .. }
                | AuthorityEvent::Denied { .. }
                | AuthorityEvent::Refused { .. }
                | AuthorityEvent::UpdateCheck { .. }
                | AuthorityEvent::KeyUsed { .. }
                | AuthorityEvent::CodeWrong { .. }
                | AuthorityEvent::PassphraseWrong { .. }
                | AuthorityEvent::KeyRequested { .. }
                | AuthorityEvent::KeyRequestCancelled(_)
        )
    }
}

/// The site's devices: enrolled, not revoked, each once (its newest record).
fn device_count(st: &Lists) -> usize {
    let mut seen = std::collections::BTreeMap::new();
    for r in &st.devices {
        seen.insert(r.info.fingerprint.as_str(), r.revoked);
    }
    seen.values().filter(|revoked| !**revoked).count()
}

#[derive(Debug, Clone)]
struct Record {
    info: CertInfo,
    revoked: bool,
    /// Revoked because the device withdrew its join (its person didn't confirm the code,
    /// §E.10.4): its certificate is in the CRL, the device isn't listed, and it may ask
    /// to join again.
    withdrawn: bool,
}

#[derive(Debug)]
struct PendingJoin {
    req: JoinRequest,
    decision: Option<bool>,
    /// The name given as it was approved ([`Authority::approve`]): its certificate's.
    name: Option<String>,
}

/// How far a passphrase proof's time may be from the authority's, seconds (§E.10.4).
const PROOF_WINDOW: u64 = 600;

/// Join requests waiting for the operator at once, from one address (an IPv6 one's /64) and
/// in all: one host repeating them would bury the real one. (Those that typed a code of the
/// site's are not counted: the codes are few.)
const MAX_WAITING_EACH: usize = 3;
const MAX_WAITING: usize = 32;

/// Trust connections not yet known as an enrolled machine's served at once, in all and from
/// one address. (This machine's own address has no share of its own: connections relayed
/// over a machine link come from it.)
const MAX_JOINING: usize = 256;
const MAX_JOINING_EACH: usize = 32;

/// Whether a device may join by proving that it knows the site's passphrase
/// ([`Authority::passphrase_joins`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassphraseJoins {
    /// The site has no passphrase.
    None,
    /// It may, with nobody asked (but not in the join mode `code_and_approval`).
    On,
    /// Not until the passphrase is changed: a machine that may know it was revoked, and
    /// could come back with a new key.
    Stopped,
}

impl PassphraseJoins {
    /// `none`, `on` or `stopped`.
    pub fn as_str(self) -> &'static str {
        match self {
            PassphraseJoins::None => "none",
            PassphraseJoins::On => "on",
            PassphraseJoins::Stopped => "stopped",
        }
    }
}

/// Gateways' relayed addresses remembered at once, at most (§E.10.10).
const MAX_RELAYS_SEEN: usize = 4096;

// The authority's state, in parts with a lock each (until 2026-12-09 one `State` under
// one lock, which every message of every device took). Where two
// are held at once they are taken in this order, never the other way: lists, joins,
// options, sessions, keys.

/// The site's devices as the [`ListStore`] keeps them (`devices.tsv`, `denied.txt`,
/// `relays.txt`, `passphrases-spent.txt`, `revoked.tsv`, `crl.number`) and the CRL made
/// from them.
struct Lists {
    devices: Vec<Record>,
    denied: BTreeSet<String>,
    /// The machines that may relay pairings with a code (`relays.txt`).
    relays: BTreeSet<String>,
    /// The passphrases a revoked machine may know, by key id
    /// ([`Authority::passphrase_joins`]).
    spent: BTreeSet<String>,
    /// The machines the CRL names by fingerprint, with when each was revoked (Unix
    /// seconds; `revoked.tsv`). None is ever taken off: one let in again gets a
    /// certificate issued later than that.
    machines: BTreeMap<String, i64>,
    /// Revoked certificates of no machine in `devices` (`revoked.tsv`): from a list a machine
    /// held ([`Authority::take_back`]).
    serials: BTreeSet<Vec<u8>>,
    crl_number: u64,
    crl_der: Vec<u8>,
    /// The last [`Authority::save`] failed: what is in memory is ahead of the files, so
    /// the next change that would find nothing new to write saves anyway, and a thread
    /// tries again until it is written ([`Authority::save_again`]).
    unsaved: bool,
    /// That thread runs.
    saving_again: bool,
}

/// Joins under way: the pairing window, the requests waiting for the operator, the join
/// codes and the proofs already taken.
struct Joins {
    pairing_until: Option<Instant>,
    pending: BTreeMap<u64, PendingJoin>,
    /// The next join request's id, one up each time from a random start
    /// ([`store::first_request_id`]).
    next_id: u64,
    /// Passphrase proofs taken in the last [`PROOF_WINDOW`]: each is good once.
    proofs_seen: BTreeMap<[u8; 32], u64>,
    /// Gateways' signed relayed addresses taken in the last 2 × [`PROOF_WINDOW`] (by the
    /// signature's hash): each is good once (§E.10.10).
    relays_seen: BTreeMap<[u8; 32], u64>,
    /// The join codes waiting to be typed, and failed tries by address (§E.10.10), kept
    /// in `join_codes.tsv`.
    codes: idn_open_protocol::trust::join_code::Codes,
    /// Denied keys whose refused join was told in the last [`REFUSED_EVERY`], and when.
    refused_told: BTreeMap<String, Instant>,
    /// Wrong passphrase proofs lately.
    proofs: join::ProofFails,
}

/// The site's options and where they are kept.
struct Opts {
    /// The site's options document (§E.20), as `options_store` keeps it.
    options: idn_open_protocol::trust::options::SiteOptions,
    /// Where the site's options are kept: `options.xml` in the authority's folder, or the
    /// application's store ([`Authority::open_with_options`],
    /// [`Authority::keep_options_in`]).
    options_store: Arc<dyn idn_open_protocol::trust::options::OptionsStore>,
}

/// An enrolled device on a trust connection: (fingerprint, connection id, writer).
type Online = (String, u64, Arc<Mutex<TcpStream>>);

/// The most messages of one [`send_to_all`] on their way at once.
const SEND_AT_ONCE: usize = 16;

/// Sends `msg` to every device of `to`, up to [`SEND_AT_ONCE`] side by side, and gives the
/// connections it couldn't be sent on. (One after another, a machine that doesn't read
/// held a revocation back from every machine after it.)
fn send_to_all(to: &[Online], msg: &str) -> Vec<u64> {
    let next = std::sync::atomic::AtomicUsize::new(0);
    let failed = Mutex::new(Vec::new());
    let work = || {
        while let Some((_, id, w)) = to.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
        {
            if proto::send_or_shut(&mut w.lock_ok(), msg).is_err() {
                failed.lock_ok().push(*id);
            }
        }
    };
    std::thread::scope(|s| {
        for _ in 1..to.len().min(SEND_AT_ONCE) {
            // (No thread to be had: this one sends them all.)
            let _ = std::thread::Builder::new()
                .name("idn-authority-send".into())
                .spawn_scoped(s, work);
        }
        work();
    });
    std::mem::take(&mut *failed.lock_ok())
}

/// The trust connections that are up, and what came over them: who is online, the
/// directory's endpoints and subscribers, the Nodes' reports and answers.
struct Sessions {
    next_conn: u64,
    /// Enrolled devices on a trust connection.
    online: Vec<Online>,
    /// Each connection's address, by its number, until it ends or the site ends it
    /// ([`Authority::end_sessions`]).
    peers: BTreeMap<u64, Option<IpAddr>>,
    /// Dedicated streams Nodes opened (a remote-support screen, idn-site-manager.md
    /// §SM.10.7): (fingerprint, connection id, the socket), closed when it is revoked.
    streams: Vec<(String, u64, TcpStream)>,
    /// Channel endpoints announced over trust connections (§E.12.2), by connection id.
    endpoints: BTreeMap<u64, Endpoint>,
    /// Connections that asked for the directory: its changes are pushed to them.
    directory_subs: BTreeSet<u64>,
    /// The newest report of each IDN Node (spec/extensions/idn-node.md §N.11.2), by
    /// connection id: (fingerprint, report, when).
    node_reports: BTreeMap<u64, (String, Arc<Element>, Instant, Option<IpAddr>)>,
    /// Answers to settings sent to Nodes, by request id.
    node_results: BTreeMap<u64, Element>,
    /// Node settings sent and waited for: their id and the machine they went to (only its
    /// answer is taken).
    node_pending: BTreeMap<u64, String>,
    next_set: u64,
    /// Each device's rates, shared by all its trust connections
    /// ([`node_traffic::DeviceRates`]), by fingerprint.
    rates: BTreeMap<String, Arc<Mutex<node_traffic::DeviceRates>>>,
}

/// Relayed key requests and the relays' pairing codes (idn-node.md §N.42.3).
struct Keys {
    /// Relayed key requests waiting for the host's answer (idn-node.md §N.42.3), by id.
    key_requests: BTreeMap<u64, key_requests::Pending>,
    /// The next one's id, begun as [`Joins::next_id`] is.
    next_key_request: u64,
    /// How long a relayed request waits ([`key_requests::KEY_REQUEST_LIFE`]; tests shorten it).
    key_request_life: Duration,
    /// The pairing code each relay shows (made here, sent to the relay when
    /// it asks), by the relay's fingerprint.
    pairing_codes: BTreeMap<String, key_requests::PairingCode>,
    /// How long a pairing code lasts ([`key_requests::PAIRING_CODE_LIFE`]; tests shorten it).
    pairing_code_life: Duration,
    /// Keys sent to relays lately (their connection, request and key id, when), and those
    /// a relay's client took back after they were sent ([`Authority::take_unclaimed_keys`]).
    key_answered: Vec<(u64, String, String, std::time::Instant)>,
    key_unclaimed: Vec<String>,
}

/// An IDN Node's latest report (spec/extensions/idn-node.md §N.11.2).
#[derive(Debug, Clone)]
pub struct NodeReport {
    /// The machine's key fingerprint.
    pub fingerprint: String,
    /// The `idn_node_report` element as received: shared, so a list of reports copies none
    /// of them.
    pub report: Arc<Element>,
    /// How long ago it came.
    pub age: Duration,
    /// Where its trust connection comes from.
    pub address: Option<IpAddr>,
}

/// A device's channel endpoint (§E.12.2).
#[derive(Debug, Clone)]
struct Endpoint {
    info: CertInfo,
    address: IpAddr,
    port: u16,
    /// It listens on TCP too, with the same port number (§E.12.8).
    tcp: bool,
}

impl Endpoint {
    fn element(&self) -> Element {
        let e = Element::new("device")
            .with_attr("fp", &self.info.fingerprint)
            .with_attr("name", &display_name(&self.info.name))
            .with_attr("kind", &self.info.kind)
            .with_attr("address", &self.address.to_string())
            .with_attr("port", &self.port.to_string());
        if self.tcp { e.with_attr("tcp", "1") } else { e }
    }
}

struct Inner {
    dir: PathBuf,
    /// Where the lists are kept ([`ListStore`]): files in `dir`, or an application's
    /// store.
    lists_store: Arc<dyn ListStore>,
    ca: Ca,
    anchor: Arc<Anchor>,
    server: Arc<DeviceCreds>,
    site: Option<Arc<SiteKey>>,
    lists: Mutex<Lists>,
    joins: Mutex<Joins>,
    options: Mutex<Opts>,
    sessions: Mutex<Sessions>,
    keys: Mutex<Keys>,
    events: (Mutex<VecDeque<AuthorityEvent>>, Condvar),
    /// The application's side of the Nodes' messages and streams
    /// ([`Authority::set_node_traffic`]).
    traffic: Mutex<Option<Arc<dyn NodeTraffic>>>,
    /// Where else than at its own address it is reached
    /// ([`Authority::set_public_addresses`]).
    public_addresses: Mutex<Vec<std::net::SocketAddr>>,
    /// Where the machines' alerts go ([`Authority::set_alerts`]).
    alerts: alerts::Alerts,
    /// Trust connections not yet known as an enrolled machine's ([`MAX_JOINING`]), and when
    /// one was last said to be refused.
    joining: idn_open_protocol::access::limits::ConnSlots,
    joining_said: Mutex<Option<Instant>>,
    /// The application's way to the Nodes over the link ([`Authority::set_node_link`]).
    node_link: Mutex<Option<Arc<dyn NodeLink>>>,
    /// One CRL made at a time, from number to stored; pushing is outside it.
    crl: Mutex<()>,
    /// Held while the lists or the join codes are written ([`Authority::save`]), outside
    /// the state lock.
    saving: Mutex<()>,
    /// Held through each change of the site's options, their save too; `options` itself
    /// only to copy them and to put the changed ones in force. Taken before every other
    /// lock here.
    saving_options: Mutex<()>,
    /// The program is stopping it ([`Authority::close`]).
    closing: std::sync::atomic::AtomicBool,
    /// When it was opened.
    opened: std::time::Instant,
}

/// The site authority. Embed it in a Discovery Server
/// ([`Authority::discovery_server`]) and drive it from the
/// application's UI: open the pairing window, show join requests with their codes,
/// approve, deny, revoke.
///
/// ```no_run
/// use idn_authority::{Authority, AuthorityConfig, AuthorityEvent};
/// use std::time::Duration;
///
/// # fn main() -> std::io::Result<()> {
/// let authority = Authority::open(AuthorityConfig {
///     state_dir: "/var/lib/myapp/idn-authority".into(),
///     passphrase: Some("St Mark's AV team".into()), // devices that know it join by themselves
/// })?;
/// let _server = authority.discovery_server(5959)?;
///
/// authority.open_pairing(Duration::from_secs(120)); // "Add device" button
/// while let Some(ev) = authority.recv(Duration::from_secs(1)) {
///     if let AuthorityEvent::JoinRequested(r) = ev {
///         // Show: "<r.name> wants to join. Code: <show_code(&r.code)>" (`482 913`)
///         // with Approve / Deny.
///         authority.approve(r.id, None)?;
///     }
/// }
/// # Ok(())
/// # }
/// ```
#[derive(Clone)]
pub struct Authority(Arc<Inner>);

/// An [`Authority`] that doesn't keep it open ([`Authority::downgrade`]): for a thread
/// that works on by itself for a while, and must not hold the site's keys and store past
/// the program's stop.
#[derive(Clone)]
pub struct WeakAuthority(std::sync::Weak<Inner>);

impl WeakAuthority {
    /// The authority, while something else still holds it.
    pub fn upgrade(&self) -> Option<Authority> {
        self.0.upgrade().map(Authority)
    }
}

impl Authority {
    /// A handle that doesn't keep this authority open.
    pub fn downgrade(&self) -> WeakAuthority {
        WeakAuthority(Arc::downgrade(&self.0))
    }

    /// The program is stopping this authority: whatever waits for a machine's Node to
    /// answer stops waiting now (`NotConnected`), and nothing new is asked of one. A
    /// thread that still holds a handle should look at [`closing`](Self::closing) and
    /// end.
    pub fn close(&self) {
        self.0
            .closing
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.0.events.1.notify_all();
    }

    /// How long this authority has been open (since the program started its site).
    pub fn open_for(&self) -> std::time::Duration {
        self.0.opened.elapsed()
    }

    /// [`close`](Self::close) was called.
    pub fn closing(&self) -> bool {
        self.0.closing.load(std::sync::atomic::Ordering::Relaxed)
    }
}

impl std::fmt::Debug for Authority {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Authority({})", &self.0.ca.fingerprint()[..16])
    }
}

impl Authority {
    /// A Discovery Server on TCP `port` (5959 is the standard one; 0 picks a free port)
    /// with this authority: its trust connections (joining, renewal, the CRL, options)
    /// are served here. Keep it: dropping it stops the server.
    pub fn discovery_server(
        &self,
        port: u16,
    ) -> io::Result<idn_open_protocol::discovery::DiscoveryServer> {
        let a = self.clone();
        idn_open_protocol::discovery::DiscoveryServer::start_with_relay(
            port,
            Arc::new(move |s, hello| a.serve_hello(s, &String::from_utf8_lossy(&hello))),
        )
    }

    /// The site CA fingerprint (64 hex digits).
    pub fn ca_fingerprint(&self) -> String {
        self.0.ca.fingerprint()
    }

    /// The next event, waiting up to `timeout`.
    pub fn recv(&self, timeout: Duration) -> Option<AuthorityEvent> {
        let (q, cv) = &self.0.events;
        let mut q = q.lock_ok();
        if q.is_empty() {
            q = cv
                .wait_timeout(q, timeout)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
        q.pop_front()
    }

    /// The CA private key (PKCS#8), for a backup. Keep it secret: whoever has it can
    /// enrol devices for this site. An error when the key is held by the IDN Node, not in
    /// this process (it was an empty key then, and a backup of nothing looked done).
    pub fn export_ca_key(&self) -> io::Result<Vec<u8>> {
        let key = self.0.ca.key();
        if !key.is_local() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "the site CA's key is held by the IDN Node: back up the Node's folder",
            ));
        }
        Ok(key.pkcs8().to_vec())
    }

    /// The authority's own TLS identity (issued by the site CA, kind `authority`), for a
    /// server of the site's own (idn-link.md §L.4).
    pub fn server_creds(&self) -> Arc<DeviceCreds> {
        self.0.server.clone()
    }

    /// A TLS client for site machine `machine`'s HTTPS ports (its device fingerprint:
    /// `DeviceHealth.fingerprint`, its Node's): [`Anchor::lan_client_config`] with this
    /// site's CA. Reached at any address, only that machine's certificate passes.
    pub fn lan_client_config(&self, machine: &str) -> io::Result<rustls::ClientConfig> {
        self.0.server.anchor.lan_client_config(machine)
    }

    /// The site CA certificate (DER).
    pub fn ca_der(&self) -> Vec<u8> {
        self.0.ca.cert_der()
    }

    /// The site CA certificate as PEM: what a client pins to trust the site's machines'
    /// HTTPS ports (§E.10.11).
    pub fn ca_pem(&self) -> String {
        idn_open_protocol::trust::pki::pem("CERTIFICATE", &self.ca_der())
    }

    /// The current revocation list (DER), as pushed to devices (§E.10.6).
    pub fn crl_der(&self) -> Vec<u8> {
        self.0.lists.lock_ok().crl_der.clone()
    }

    fn event(&self, e: AuthorityEvent) {
        let (q, cv) = &self.0.events;
        let mut q = q.lock_ok();
        // An application that never reads events, and a peer repeating refused joins, must
        // not grow memory without end: the oldest unread go. Those that only ask
        // or tell first: a peer repeating them pushed the approvals, revocations and
        // leavings out before the host read them, and its machine list went stale (bug
        // run 2026-12). What changed the site is kept up to MAX_KEPT_EVENTS.
        if q.len() >= MAX_EVENTS {
            if let Some(i) = q.iter().position(|e| e.passing()) {
                q.remove(i);
            } else if q.len() >= MAX_KEPT_EVENTS {
                q.pop_front();
            }
        }
        q.push_back(e);
        cv.notify_all();
    }

    /// A join or enrolment refused for a denied key, told as
    /// [`AuthorityEvent::Refused`]: once in [`REFUSED_EVERY`] for one key (anyone holding
    /// a denied public key can repeat the join without end).
    fn refused(&self, name: String, fingerprint: String) {
        {
            let mut st = self.0.joins.lock_ok();
            let now = Instant::now();
            st.refused_told
                .retain(|_, at| now.saturating_duration_since(*at) < REFUSED_EVERY);
            if st.refused_told.contains_key(&fingerprint) {
                return;
            }
            st.refused_told.insert(fingerprint.clone(), now);
        }
        self.event(AuthorityEvent::Refused { name, fingerprint });
    }
}

/// Longest device name kept, in characters.
const MAX_NAME: usize = 128;
/// The least time between two [`AuthorityEvent::Refused`] for one key.
const REFUSED_EVERY: Duration = Duration::from_secs(10);
/// Unread events that changed the site (a machine approved, revoked, withdrawn or gone, a
/// code used or burned) kept, at most, when nothing else is left to drop.
const MAX_KEPT_EVENTS: usize = 4 * MAX_EVENTS;
/// Unread events kept, at most.
const MAX_EVENTS: usize = 256;
/// The longest pairing window.
const MAX_PAIRING: Duration = Duration::from_secs(24 * 3600);

/// A device's name as the authority keeps and shows it. The name comes from whoever asks
/// to join, and is shown to the operator (a console, an app's UI): control characters
/// (terminal escapes, line breaks) and bidirectional overrides, which could fake or hide
/// what the operator reads, become spaces; the length is capped.
fn display_name(raw: &str) -> String {
    let bidi = |c: char| matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    raw.chars()
        .take(MAX_NAME)
        .map(|c| if c.is_control() || bidi(c) { ' ' } else { c })
        .collect::<String>()
        .trim()
        .to_owned()
}

#[cfg(test)]
mod tests;
