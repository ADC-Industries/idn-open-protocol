//! The IDN Node's core (spec/extensions/idn-node.md): the machine's settings, keys and site
//! membership, and the requests of the programs connected to it. The `idn-node` service
//! adds the operating-system parts (the listener with its access control, the service
//! registration) and the panel.

use crate::cloud::CloudCopy;
use crate::refused::{Code, Refusal};
use crate::storage::NodeStorage;
use crate::supervisor::BridgeState;
use idn_common::fsutil::write_private;
use idn_common::sync::LockOk as _;
use idn_common::sync::RwLockOk as _;
use idn_node_support::bridges::{
    Aes67Bridges, AppsSetting, AudioBridges, CaptionsSetting, CaptureBridges, DataSetting,
    ListenSetting, NetAudioSetting, OmtBridges, RoutersSetting, Runs, ServicesNow, ServicesOff,
    SiteLinkSetting, SiteManagerSetting,
};
use idn_open_protocol::link::{Identity, LinkConfig};
use idn_open_protocol::node::routing::{
    RouteChange, RouteTable, labels_attr, parse_labels, routes_element,
};
use idn_open_protocol::node::video::VideoSettings;
use idn_open_protocol::node::{MAJOR, is_certificate_verify_input, wire};
use idn_open_protocol::secure::SiteKey;
use idn_open_protocol::trust::pki::KeyFile;
use idn_open_protocol::trust::proto::{b64, unb64};
use idn_open_protocol::trust::{DeviceRole, Enrollment, EnrollmentConfig, TrustState};
use idn_open_protocol::xml::Element;
use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime};
use tokio::io::{AsyncRead, AsyncWrite};

mod alerts;
mod background;
mod settings_file;
pub use alerts::Alert;
use alerts::queue_alert;
use background::*;
pub use settings_file::{
    DOCUMENT, NODE_FIXED_KEYS, NODE_KEYS, NODE_SECRET_KEYS, OWN_SETTINGS_FILE, SETTINGS_FILE,
    is_node_key, read_document,
};
use settings_file::{table_edits, text_of};

mod faults;
mod log_files;
mod netaudio_do;
mod netaudio_pool;
mod netaudio_settings;
mod serve;
mod session_lists;
mod trial;

mod links;

mod approval;
mod crash_reports;
mod pairing;
pub mod problems;
mod requests;
mod routes_of;
mod setting;
mod site_clock;
mod site_here;
mod sites;
mod status_of;
mod status_parts;
mod sync_groups;
pub(crate) use status_parts::{AudioAppsNow, ServiceNow, SitesNow, StatusParts};

mod config;
mod elements;
mod node_core;
pub mod offline_desk;
pub(crate) mod operations;
use config::installed_with_node;
pub(crate) use config::same_path;
pub use config::{
    Approval, Change, ClockSettings, LAN_PANEL_PORT, ProgramRule, Settings, SitesSetting,
};
use elements::*;
pub(crate) use setting::table::change_from_panel;
/// The settings' table: `idn-node set`'s names and the panel's
/// body as a change.
pub use setting::table::cli_setting;
use setting::{Commit, Prepared, apply_to};
pub use sites::{LinkConn, RememberedSite, SiteVia};

/// The default panel port (§N.6).
pub const PANEL_PORT: u16 = idn_common::ports::NODE_LOOPBACK_API;

/// The machine's rate as last worked out ([`NodeCore::audio_rate`]: every identity, every
/// status): the services' commands carry it (§N.40).
pub(crate) static MACHINE_RATE: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(idn_open_protocol::node::rate::DEFAULT);

/// The status's numbers that move at every read with nothing having happened: the site
/// clock's `offset_ns`, `delay_ns`, `jitter_ns` and `rate_ppm` (the panel's, from its
/// `<map>`), the Node's `uptime_s`, the machine's `cpu_percent`, `gpu_percent` and
/// `mem_free`, each service's `for_s`, and how a route is played (`playout`: its delay moves
/// all the time). Left out when telling whether the site report or the panel's status
/// changed (they still go in both).
pub(crate) const RUNNING_NUMBERS: &[&str] = &[
    "offset_ns",
    "delay_ns",
    "jitter_ns",
    "rate_ppm",
    "uptime_s",
    "cpu_percent",
    "gpu_percent",
    "mem_free",
    "for_s",
    "playout",
];

/// A program's outgoing messages, waiting for its connection's writer, by size: past
/// [`OUTBOX_MAX`] unsent, nothing more is queued and the connection is ended (a program
/// that never read its replies grew the Node by hundreds of MB a second).
#[derive(Debug, Clone)]
pub struct Outbox {
    tx: tokio::sync::mpsc::UnboundedSender<String>,
    waiting: Arc<std::sync::atomic::AtomicUsize>,
    over: Arc<AtomicBool>,
}

/// Bytes a program's outbox may hold unsent.
pub const OUTBOX_MAX: usize = 32 << 20;

impl Outbox {
    pub(crate) fn new(tx: tokio::sync::mpsc::UnboundedSender<String>) -> Outbox {
        Outbox {
            tx,
            waiting: Arc::default(),
            over: Arc::default(),
        }
    }

    /// Queues `m`; false (and the connection to end) when too much waits already.
    pub fn send(&self, m: String) -> bool {
        let n = m.len();
        if self.over.load(Ordering::Relaxed)
            || self.waiting.fetch_add(n, Ordering::Relaxed) + n > OUTBOX_MAX
        {
            self.over.store(true, Ordering::Relaxed);
            return false;
        }
        self.tx.send(m).is_ok()
    }

    /// The writer took `n` bytes off.
    pub(crate) fn sent(&self, n: usize) {
        self.waiting.fetch_sub(n, Ordering::Relaxed);
    }

    /// Whether it overflowed (the connection is to end).
    pub(crate) fn over(&self) -> bool {
        self.over.load(Ordering::Relaxed)
    }
}

/// A connected program (§N.4.2), as the panel shows it.
#[derive(Debug, Clone)]
pub struct Client {
    /// The name it gave in `node_hello`.
    pub app: String,
    /// Its process id, as it said and as the operating system reported it.
    pub pid: u32,
    /// The operating system's account of who it runs as.
    pub user: String,
    /// Run as root or elevated ([`Peer::admin`]).
    pub admin: bool,
    /// Its account's number, where the system says (Linux, macOS).
    pub uid: Option<u32>,
    /// Its account (Unix: its uid; Windows: its SIDs, from the connection).
    pub owner: Option<idn_open_protocol::diag::Owner>,
    /// Its executable's full path ("" when the system didn't say).
    pub exe: String,
    /// When it connected.
    pub since: SystemTime,
    /// Its outputs, inputs and routable receivers, by handle.
    pub regs: BTreeMap<String, Reg>,
    /// Messages for this program alone (its receivers' routes).
    #[doc(hidden)]
    pub out: Option<Outbox>,
    /// The services it runs for the session, as it last reported them (`idn session`,
    /// §N.14.4), by id.
    pub services: Option<BTreeMap<String, BridgeState>>,
    /// What is wrong now in each of its programs, as it last said (§N.41.3).
    pub faults: BTreeMap<String, Vec<crate::panel_state::Fault>>,
}

/// One registration of a program (§N.4.2, idn-routing.md §A.3).
#[derive(Debug, Clone, Default)]
pub struct Reg {
    /// `output`, `input` or `audio_rx` (a routable receiver).
    pub kind: String,
    pub name: String,
    pub port: Option<u16>,
    /// An output's sound channels, once known; a receiver's channels.
    pub channels: Option<u16>,
    pub labels: Vec<String>,
    /// A receiver's routed channels as the program reports them: channel → state.
    pub states: BTreeMap<u16, String>,
    /// What a receiver needs, ms, as the program reports it (R.30,
    /// idn-routing.md §A.14): for the site's sync groups.
    pub need_ms: Option<u32>,
    /// A receiver's routed channels with a signal arriving (idn-routing.md §A.15).
    pub signal: std::collections::BTreeSet<u16>,
    /// An output's latest levels for the matrix's meters (dBFS, `-12,-90,…`), and when
    /// they came (§A.15).
    pub levels: Option<(Instant, String)>,
    /// A status the program keeps up to date (a site link's, JSON: idn-node.md
    /// §N.14.2), carried in the report to the Site Manager.
    pub status: Option<String>,
    /// What a receiver is, as its program said (idn-routing.md §A.16; "" not said).
    pub rx_kind: String,
    /// Where an output's sound comes from, as its program said (§A.16).
    pub origin: Option<idn_open_protocol::node::routing::AudioOrigin>,
    /// A receiver's routed channels: the transport their sound comes by (§A.16).
    pub via: BTreeMap<u16, String>,
    /// A receiver's playing channels: their delay and what was missing, as the program
    /// reports them.
    pub playout: BTreeMap<u16, idn_open_protocol::node::routing::RoutePlayout>,
}

/// Who is on the other end of a connection, from the operating system (§N.3).
#[derive(Debug, Clone, Default)]
pub struct Peer {
    pub pid: Option<u32>,
    pub user: String,
    /// Its executable's full path, when the system says (§N.8.1).
    pub exe: Option<String>,
    /// Run as root (Linux) or elevated (an administrator's, or SYSTEM): may change who may
    /// use the Node (§N.8.1). On Windows `false` here: asked of `pipe` once the program has
    /// written.
    pub admin: bool,
    /// Its account's number (Linux, macOS).
    pub uid: Option<u32>,
    /// Windows: the pipe's handle (its value), to ask who is on the other end once the
    /// program has written (impersonation: bound to the connection, not to a process id
    /// that may be reused).
    pub pipe: Option<usize>,
}

/// The site membership: the enrollment when a server is set, and the passphrase key.
#[derive(Default)]
struct Member {
    enrollment: Option<Arc<Enrollment>>,
    /// The site's file channel with this membership (media files, §N.25).
    channel: Option<Arc<idn_open_protocol::channel::Channel>>,
    site: Option<Arc<SiteKey>>,
    /// Why there is no enrollment despite a server being set.
    error: Option<String>,
    /// Its slot (§N.43).
    slot: Option<String>,
}

/// The site clock while it runs, its ports, and why it doesn't when it can't.
type ClockSlot = (
    Option<idn_open_protocol::ptp::Clock>,
    (u16, u16),
    Option<String>,
);

/// Makes the Node's status as its panel gives it (`NodeStatus` as JSON).
pub type StatusJson = Arc<dyn Fn() -> serde_json::Value + Send + Sync>;

/// The Node.
pub struct NodeCore {
    dir: PathBuf,
    settings: Mutex<Settings>,
    /// Why the settings document (`node.toml`) can't be read, since the start: the Node runs
    /// on [`Settings::while_unread`] and changes nothing until it can
    /// ([`NodeCore::take_up_settings`]).
    settings_unread: Mutex<Option<String>>,
    /// What became of the settings document, when it was damaged or gone at the start
    /// ([`NodeCore::settings_lost`]).
    settings_lost: Mutex<Option<String>>,
    /// Held through each change of the settings: a change starts from a copy and writes
    /// it back, so two at once (the panel's Switch and the Site Manager) would lose one.
    changing: Mutex<()>,
    /// Held while the settings are saved and put in force ([`NodeCore::put_settings`]),
    /// `settings` itself only for the moment after: who reads them never waits for the disk.
    /// Taken after `changing`.
    saving_settings: Mutex<()>,
    /// Held while a slot is made (its folder until its record) and while slots without a
    /// record are swept: a sweep between them deleted the new slot. Taken after
    /// `changing` when both are.
    making_slot: Mutex<()>,
    /// The remembered sites' records as last read (§N.43.1), read again once their files
    /// change.
    records: sites::RecordCache,
    device_key: KeyFile,
    device_open: Arc<Identity>,
    link: LinkConfig,
    member: RwLock<Member>,
    clients: Mutex<BTreeMap<u64, Client>>,
    next: AtomicU64,
    events: tokio::sync::broadcast::Sender<String>,
    log: Mutex<VecDeque<String>>,
    /// Panel tokens: (token, issued, full: may change who uses the Node).
    tokens: Mutex<Vec<(String, Instant, bool)>>,
    /// Opens IDN Data's panel from this one: its key goes to IDN Data in its environment.
    data_panel: idn_web::HandOff,
    stop: AtomicBool,
    started: Instant,
    /// Site Managers found on the LAN while no server is set (§N.11.4).
    sites: Mutex<Vec<idn_open_protocol::discovery::site::SiteInfo>>,
    /// Audio routes of this machine's receivers (`routes.xml`, idn-routing.md §A.2).
    routes: Mutex<RouteTable>,
    /// Held through each change of the routes, their save too, `routes` itself only to copy
    /// the table and to put the changed one in force. Taken before `routes`.
    saving_routes: Mutex<()>,
    /// Held while a receiver's routes are read and queued to its program: what is queued last
    /// is what was in force last. Taken before `routes`, `floors` and `clients`.
    telling_routes: Mutex<()>,
    /// Receivers' sync-group floors the Site Manager set (§A.14), ms: kept while the Node
    /// runs and its site is the active one (not saved: the site sends them again), told with
    /// the routes.
    floors: Mutex<BTreeMap<String, u32>>,
    /// Displays' sync groups: the programs' needs and the site's floors.
    sync_groups: Mutex<sync_groups::SyncGroups>,
    /// When programs were last told a matrix watches the levels (§A.15).
    levels_told: Mutex<Option<Instant>>,
    /// Relayed pairings asked by programs here (§N.42.3): ticket → the program that asked
    /// (its file, its account, and its connection: only it is answered). The newest 64
    /// kept.
    key_tickets: Mutex<BTreeMap<u64, KeyTicket>>,
    /// Goes up with every change made to whether a service runs, by service (a restart's
    /// "on again" is skipped when that service was switched meanwhile).
    service_changes: Mutex<BTreeMap<String, u64>>,
    /// The site clock while it runs, its ports, and why it doesn't when it can't.
    clock: Mutex<ClockSlot>,
    /// With the clock's protocol automatic (idn-clock.md §C.8): whether it runs as a
    /// bridge (v1 and v2) now, and since when it has run as it does.
    clock_auto: Mutex<(bool, std::time::Instant)>,
    /// Where the clock running joined its multicast group.
    clock_joined: Mutex<site_clock::JoinedAt>,
    /// What the log said last of the clock.
    clock_said: Mutex<site_clock::ClockSaid>,
    /// The clock's offset sampled once a second while it is locked, the last minute's:
    /// its jitter (N5, idn-site-manager.md §SM.7.2).
    offsets: Mutex<std::collections::VecDeque<(std::time::Instant, f64)>>,
    /// The services the Node service runs itself (the site link, AES67), by id.
    node_services: Mutex<BTreeMap<String, BridgeState>>,
    /// Wrong simple-mode PINs in a row, and since when they are refused (§N.20).
    pin_lock: idn_web::PinLock,
    /// Look for a Site Manager now, not at the next half minute (§N.22).
    search_now: AtomicBool,
    /// A crash report kept since the site loop last looked: it looks at the folder now,
    /// not at its next minute.
    crash_kept: AtomicBool,
    /// The site's newest release for this machine as last asked (`check_updates`,
    /// idn-node.md §N.42): its version (empty: none) and when the answer came.
    update_available: Mutex<Option<(String, u64)>>,
    /// Runs as the system's service (an update's helper stops and starts it so).
    service: bool,
    /// Its HTTP API is being served (`host::Config::panel`): without it no session token
    /// is handed out and none is reported (port 0, no LAN API).
    panel_running: AtomicBool,
    /// Programs' alerts not yet passed to the Site Manager (idn-site-manager.md §SM.7.1): when (Unix seconds),
    /// the program, the level, the text, and a typed event's name and fields (§N.41; ""
    /// for a plain alert). The newest 200.
    alerts: Arc<alerts::Queue>,
    /// Typed failure events (§N.41): this Node's own and its programs', for its push
    /// channel; its own and the programs' go on to the Site Manager rate-limited.
    pub(crate) problem_events: Arc<idn_web::problems::Events>,
    /// What the Node's own watch found wrong last (§N.41), by problem name.
    problems_now: Mutex<BTreeMap<String, serde_json::Value>>,
    /// The Node's own part of the machine's faults, by what each is about.
    own_faults: Mutex<BTreeMap<String, crate::panel_state::Fault>>,
    /// The media folder and the files to and from other machines (§N.25).
    media: Arc<crate::media::Media>,
    /// The offline desk started on a recording here (§N.49).
    offline: offline_desk::OfflineDesk,
    /// Linked computers (§N.32, idn-extensions.md §E.28).
    pairs: Arc<crate::pairs::Pairs>,
    /// This machine's part of the site's backup to the cloud (idn-site-manager.md §SM.8.2).
    cloud: Arc<CloudCopy>,
    /// This machine's storage locations: the site's, and its own.
    storage: Arc<NodeStorage>,
    /// This Node, weakly: what runs later (a link made) tells programs through it.
    me: std::sync::OnceLock<std::sync::Weak<NodeCore>>,
    /// The programs with sound open in the session (for "Programs' sound"): asked for by
    /// the panel (until when), and the session runner's last list (when, what).
    audio_apps: Mutex<AudioApps>,
    /// A site found on the network and asked to join, not kept yet (the
    /// address is saved only once the site approves this machine and it
    /// joins): its address, and since when it hasn't answered (to give up on it).
    trial_site: Mutex<Option<TrialSite>>,
    /// The Node's own routers as their thread last said (§N.29), in name order.
    routers_now: Mutex<Vec<RouterNow>>,
    /// The sites' ids found on the network at the last look (§N.43), and what was found.
    sites_seen: Mutex<std::collections::BTreeSet<String>>,
    sites_seen_list: Mutex<Vec<idn_open_protocol::discovery::site::SiteInfo>>,
    /// The host's choice of the auto-switch (`host::Config::auto_switch`): 0 the
    /// setting's, 1 off, 2 on.
    auto_switch_override: std::sync::atomic::AtomicU8,
    /// A switch made by hand holds the auto-switch back until the active site is lost.
    auto_paused: AtomicBool,
    /// The active site is out of reach (the hold above ends once, as it goes).
    auto_lost: AtomicBool,
    /// Programs holding the auto-switch back while connected (§N.43.5), by connection:
    /// the program's name and why.
    site_holds: Mutex<BTreeMap<u64, (String, String)>>,
    /// The link's call before the active site is left (it tells a Site Manager reached by
    /// the link, §N.43.3).
    on_leave: Mutex<Option<crate::link::sites::OnLeave>>,
    /// The Site Manager the hosting program runs beside this Node (its folder, and the
    /// address its machines reach it on): this machine is that site's own
    /// ([`NodeCore::set_own_site_manager`]).
    own_site_manager: Mutex<Option<(PathBuf, String)>>,
    /// The host's choice of the site search ([`NodeCore::set_auto_site_override`]): 0 none,
    /// 1 off, 2 on.
    auto_site_override: std::sync::atomic::AtomicU8,
    /// Whether the site clock runs beside the standard ports for want of them: another
    /// program holds them.
    clock_ports_held: AtomicBool,
    /// The active site's address as last looked up: its server, when, and what was found.
    address_looked: Mutex<Option<(String, Instant, Option<String>)>>,
    /// The slots whose site was said to have revoked this machine, until it lets it in
    /// again (their records may not be saved).
    revoked_said: Mutex<std::collections::BTreeSet<String>>,
    /// The addresses announced on the network as the active site's where the site didn't
    /// answer ([`NodeCore::adopt_lan`]): each said once in the log.
    unproven_said: Mutex<std::collections::BTreeSet<std::net::SocketAddr>>,
    /// The slots whose record was said to be damaged.
    damaged_said: Mutex<std::collections::BTreeSet<String>>,
    /// The slot joined by a token last, and when: the certificate its site took back before
    /// isn't taken for a new revocation.
    joined_again: Mutex<Option<(String, Instant)>>,
    /// Reads the link's state (its slot, connected or not; §N.43.1), once the link started.
    link_state: Mutex<Option<crate::link::sites::LinkState>>,
    /// Reads the link client's whole status (the status's `link`), once the link started.
    link_status: Mutex<Option<crate::link::sites::LinkStatus>>,
    /// Asks the active site's Site Manager over the link, once the link's start began.
    site_ask: Mutex<Option<crate::link::sites::SiteAsk>>,
    /// Reads the SQL module's queries and their states (the status's `<sql>`), once the
    /// link's modules started.
    sql_states: Mutex<Option<crate::link::service::SqlStates>>,
    /// Reads what of the link isn't as it should be, once its start began.
    link_troubles: Mutex<Option<crate::link::service::TroublesReader>>,
    /// Told once the settings are read at last ([`NodeCore::take_up_settings`]): the link's
    /// modules and local MQTT endpoint, once its start began.
    on_settings_read: Mutex<Option<crate::link::sites::SettingsRead>>,
    /// Joins a site by token through the link, once the link started.
    token_join: Mutex<Option<crate::link::sites::TokenJoin>>,
    /// Ends a token join still waiting to be admitted, once the link started.
    cancel_join: Mutex<Option<crate::link::sites::CancelJoin>>,
    /// Takes the settings the Site Manager pushes over the trust connection
    /// (`site_settings`, §N.45) to the link's modules, once the link started.
    pushed_settings: Mutex<Option<crate::link::sites::PushedSettings>>,
    /// Makes the status as the panel gives it (`NodeStatus` as JSON), once the panel runs:
    /// the local API's `GET /status` answers it (§N.46).
    status_json: Mutex<Option<StatusJson>>,
    /// Remote support (§N.48), once the link's modules run: remote-support requests over
    /// the trust connection go to it (idn-site-manager.md §SM.10.7).
    remote_support: Mutex<Option<std::sync::Weak<crate::link::remote::Remote>>>,
}

/// One of the Node's own routers (§N.29), as its thread last said
/// ([`NodeCore::set_routers_now`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouterNow {
    /// Its name as set.
    pub name: String,
    pub state: RouterNowState,
}

/// See [`RouterNow`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouterNowState {
    /// Running: its full name on the network and its TCP port.
    Running { full_name: String, port: u16 },
    /// It couldn't start (or the routers' publisher couldn't): why, and when it is tried
    /// again (Unix seconds).
    Failed { error: String, retry_at: u64 },
}

/// The connection number the Node's own routers are registered under, as a program's
/// (listed with the programs, as `idn router` was when the Node ran it).
const OWN_ROUTERS: u64 = u64::MAX;

/// See [`NodeCore::trial_site`].
#[derive(Clone)]
pub struct TrialSite {
    pub server: String,
    pub name: String,
    /// Its slot (§N.43): the membership's folder while it is asked.
    pub slot: Option<String>,
    /// Since when it hasn't been reachable (or approving), if so.
    pub failing_since: Option<Instant>,
}

/// See [`NodeCore::want_audio_apps`].
#[derive(Default)]
pub struct AudioApps {
    wanted_until: Option<Instant>,
    at: Option<u64>,
    /// (executable, name, playing).
    list: Vec<(String, String, bool)>,
    /// This session's displays (`<display …/>` as the session runner sent them), and when.
    displays: Vec<Element>,
    displays_at: Option<u64>,
    /// The encoders that work in the session (`<encoder processor codec by/>`), and when.
    encoders: Vec<Element>,
    encoders_at: Option<u64>,
}

impl NodeCore {}

impl std::fmt::Debug for NodeCore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "NodeCore({})", self.dir.display())
    }
}

/// A trust state's wire name: [`TrustState::name`], the one mapping (§N.11).
fn state_name(s: &TrustState) -> &'static str {
    s.name()
}

/// A relayed pairing's asker: its file, its account and its connection.
type KeyTicket = (String, Option<idn_open_protocol::diag::Owner>, u64);

#[cfg(test)]
mod tests;
