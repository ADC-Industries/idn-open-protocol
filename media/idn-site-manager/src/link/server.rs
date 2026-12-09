//! The Site Manager's link component (idn-site-manager.md, idn-link.md): the links from
//! the site's machines (QUIC and WebSocket), enrolment by token, and what the machines
//! send, stored before it is acknowledged and handed to the application server's side
//! (the MQTT broker, or a sidecar's event stream).

use idn_mqtt::{Broker, Hook, Msg};
use idn_link::store;
use idn_link::token::{self, Token};
use idn_link::transport::{self, Link};
use idn_link::wire::{self, Item};
use idn_common::sync::LockOk as _;
use idn_open_protocol::trust::{Authority, AuthorityConfig};
use idn_store::{Backend, Store, Table};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::broadcast;

use idn_common::err::other as err;

use idn_common::text::base64 as b64;

fn unb64(s: &str) -> Option<Vec<u8>> {
    idn_common::text::unbase64(s.as_bytes())
}

/// Tokens by id (hex).
pub(crate) const TOKENS: Table<str, [u8]> = Table::new("tokens");
/// Machines by fingerprint.
pub(crate) const MACHINES: Table<str, [u8]> = Table::new("machines");
/// Item ids seen (machine fingerprint + id), with when: repeats are answered as such.
pub(crate) const SEEN: Table<[u8], i64> = Table::new("seen");
/// What machines sent, by arrival: machine fingerprint (64 bytes), arrival time (8),
/// then the item (store::encode), until the application's side has it.
pub(crate) const INBOX: Table<u64, [u8]> = Table::new("inbox");
/// Items waiting for a machine (down the link), in order: fingerprint (64 bytes), then
/// the sequence (u64 BE); the item (store::encode).
pub(crate) const OUTBOUND: Table<[u8], [u8]> = Table::new("outbound");
/// The site's one settings store's table (options, module files, templates by scope;
/// idn-site-manager.md §SM.5.4).
pub(crate) use crate::site_settings::SETTINGS;

/// Commands from applications held until answered or expired (idn-site-manager.md §SM.6.3), by the command
/// item's id (hex) → JSON ([`broker_side::Held`]); taken up again after a restart.
pub(crate) const COMMANDS: Table<str, [u8]> = Table::new("commands");
/// Items applications refused (idn-site-manager.md §SM.6.5), by a sequence → JSON; never dropped.
pub(crate) const DEAD: Table<u64, [u8]> = Table::new("dead_letters");
/// Messages the application's side has taken, kept a while so a later refusal still has
/// the item (idn-site-manager.md §SM.6.5): a sequence → the inbox record; `RECENT_IDS`: item id → sequence.
pub(crate) const RECENT: Table<u64, [u8]> = Table::new("recent");
pub(crate) const RECENT_IDS: Table<[u8], u64> = Table::new("recent_ids");
/// The machine's tags when an inbox item arrived (`plant=PD,role=batch`), by its sequence:
/// stamped on its MQTT messages (idn-site-manager.md §SM.6.2), so a re-tag doesn't change items already queued.
pub(crate) const INBOX_TAGS: Table<u64, str> = Table::new("inbox_tags");

/// A machine's tags as one property: `key=value` pairs, comma separated, in key order.
pub fn tags_text(tags: &BTreeMap<String, String>) -> String {
    tags.iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(",")
}

/// The append-only audit (idn-site-manager.md §SM.10.6): a sequence → one JSON record.
pub(crate) const AUDIT: Table<u64, [u8]> = Table::new("audit");
/// Counters: `inbox`, `outbound` (the last sequence numbers given).
pub(crate) const COUNTS: Table<str, u64> = Table::new("counts");

/// How long item ids are remembered for repeats (idn-link.md §L.6.3).
const SEEN_FOR_MS: i64 = 24 * 3600 * 1000;

/// How long a message sent down that nothing on the machine took is kept before it goes
/// again ([`Config::downlink_retry`]).
const DOWNLINK_RETRY: Duration = Duration::from_secs(30);

/// The most addresses machines are given; a machine ignores a longer list.
pub const MAX_PUBLIC_URLS: usize = 16;

/// Settings for [`SiteManager::start`].
#[derive(Debug, Clone)]
pub struct Config {
    /// The volume: CA, devices, tokens, machines, the inbox.
    pub data_dir: PathBuf,
    /// The site authority to use (the Site Manager's own, §SM.4.1: one site CA per
    /// site); `None`: the one in `data_dir/authority`, opened (made at the first start)
    /// here.
    pub authority: Option<Authority>,
    /// UDP for QUIC links (`None`: WebSocket only).
    pub quic: Option<SocketAddr>,
    /// The addresses machines are given in tokens: `idn://host:29206`,
    /// `wss://host/idn/link`.
    pub public_urls: Vec<String>,
    /// TCP for MQTT clients (`None`: MQTT over the WebSocket at `/mqtt` only).
    pub mqtt: Option<SocketAddr>,
    /// Act on commands published to the broker (`idn/<machine>/cmd/…`, `res/…`, `nack/…`,
    /// `to/…`, idn-site-manager.md §SM.6); off unless set. Off, the broker still carries everything published:
    /// what an application wants done it asks for over the HTTP API.
    pub mqtt_commands: bool,
    /// Where machines on the WebSocket may reach the QUIC port, `host:port` as the
    /// administrator forwarded it on the router; offered to them as is over the link
    /// (idn-link.md §L.4.4). The site's saved setting, once set, takes its place.
    pub quic_public: Option<String>,
    /// STUN servers (`host:port`) asked for the QUIC socket's public address, for hole
    /// punching (idn-link.md §L.4.4); empty: no hole punching. The site's saved setting, once set,
    /// takes their place.
    pub stun: Vec<String>,
    /// The link's timings, sent to each machine with the offer (idn-link.md §L.4.4).
    pub link: LinkTimings,
    /// Its own DDNS updater (idn-site-manager.md §SM.17); `None`: off.
    pub ddns: Option<crate::link::ddns::Settings>,
    /// A Cloudflare Tunnel it runs (idn-site-manager.md §SM.17); `None`: off.
    pub tunnel: Option<crate::link::tunnel::Settings>,
    /// How long a message sent down that nothing on the machine took (its local MQTT
    /// endpoint off, starting or failed: `ST_UNKNOWN`) is kept before it goes again; it
    /// goes again at the machine's next link too (`IDN_DOWNLINK_RETRY_S`, default 30 s).
    pub downlink_retry: Duration,
    /// Ask the router to forward the QUIC port (PCP, NAT-PMP, UPnP IGD) and offer what it
    /// maps as a forwarded address (idn-link.md §L.4.4); off unless set. The site's saved setting,
    /// once set, takes its place.
    pub portmap: bool,
    /// The router to ask by PCP and NAT-PMP; `None`: the default route's gateway (found on
    /// Linux only; elsewhere only UPnP IGD, which needs no address, is asked).
    pub portmap_gateway: Option<std::net::Ipv4Addr>,
    /// The HTTP API's address as it finally is (a quick tunnel set through the API reaches
    /// it); `None`: `127.0.0.1:8080`.
    pub http: Option<SocketAddr>,
    /// The site's Discovery Server (loopback): a direct link is offered only towards a
    /// source registered there (idn-link.md §L.4.6); `None`: none offered.
    pub discovery: Option<SocketAddr>,
    /// Run as an application's own endpoint (idn-site-manager-sidecar.md): the inbox to the
    /// API's event stream instead of the MQTT broker; `None`: the usual Site Manager.
    pub sidecar: Option<SidecarOptions>,
    /// The folders snapshots may be written into (`POST /api/snapshot`,
    /// idn-site-manager-sidecar.md §SC.4.1), in every mode; empty: snapshots refused.
    pub snapshot_dirs: Vec<PathBuf>,
    /// On Postgres, this Site Manager's schema instead of `IDN_STORE_SCHEMA`'s: each of
    /// several tenants in one process its own (idn-site-manager-tenants.md). Nothing on redb.
    pub store_schema: Option<String>,
    /// The site's one store, already opened by the Site Manager it is part of
    /// ([`crate::host`]: opened before the site authority, its files put back, synced
    /// every 30 s), and where it is kept (for its parts' stores beside it); `None`: opened
    /// here from the environment (`IDN_STORE`, else `<data_dir>/site.redb`).
    pub store: Option<(Store, Backend)>,
    /// The site's users (§SM.3.1: `users.json` and the site password in `data_dir`),
    /// shared with the Site Manager it is part of; `None`: its own on `data_dir`.
    pub users: Option<Arc<crate::users::Users>>,
    /// The site's one event log, on [`store`](Self::store), shared with the Site Manager
    /// it is part of; `None`: opened here on the store.
    pub journal: Option<crate::journal::Journal>,
    /// The site's one update manager (§SM.9), shared with the Site Manager it is part of
    /// (its API's LAN way beside this link's); `None`: made here.
    pub updates: Option<Arc<crate::updates::Updates>>,
    /// The site's services machines may open over the link (idn-link.md §L.9.3,
    /// `IDN_LINK_SERVICES`); none by default.
    pub services: Vec<Service>,
    /// Open streams per machine's link at most, both ways (`IDN_LINK_STREAMS`, 64).
    pub stream_max: usize,
    /// A stream with no bytes either way this long is ended (`IDN_STREAM_IDLE_S`, 1800 s).
    pub stream_idle: Duration,
    /// The largest file over the link, GiB (`IDN_FILE_MAX_GB`, 16; idn-link.md §L.9.2).
    pub file_max_gb: u64,
    /// The file store (`<data_dir>/files/`) in all, GiB (`IDN_FILES_MAX_GB`, 100): a new
    /// upload or fetch that doesn't fit is refused, nothing deleted for it.
    pub files_max_gb: u64,
    /// Bytes per second at most for files each way (`IDN_FILE_RATE`); none: no cap.
    pub file_rate: Option<u64>,
    /// Fetches at once per machine's link each way (`IDN_FILE_FETCHES`, 4).
    pub file_fetches: usize,
}

impl Default for Config {
    /// No folder, no listeners; Cloudflare's STUN server; the default timings.
    fn default() -> Config {
        Config {
            data_dir: PathBuf::new(),
            authority: None,
            quic: None,
            public_urls: Vec::new(),
            mqtt: None,
            mqtt_commands: false,
            quic_public: None,
            stun: vec![idn_nat::stun::DEFAULT_SERVER.to_owned()],
            link: LinkTimings::default(),
            ddns: None,
            tunnel: None,
            http: None,
            discovery: None,
            downlink_retry: DOWNLINK_RETRY,
            portmap: false,
            portmap_gateway: None,
            sidecar: None,
            snapshot_dirs: Vec::new(),
            store_schema: None,
            store: None,
            users: None,
            journal: None,
            updates: None,
            services: Vec::new(),
            stream_max: idn_link::stream::MAX_DEFAULT,
            stream_idle: idn_link::stream::IDLE_DEFAULT,
            file_max_gb: idn_link::files::MAX_DEFAULT >> 30,
            files_max_gb: 100,
            file_rate: None,
            file_fetches: idn_link::files::FETCHES_DEFAULT,
        }
    }
}

impl Config {
    /// The link's settings from the environment: `IDN_QUIC_PUBLIC` (the forwarded
    /// `host:port`), `IDN_STUN` (STUN servers, comma separated; `off`: none),
    /// `IDN_DOWNLINK_RETRY_S` (seconds before a message nothing took goes down again),
    /// `IDN_PORTMAP` (`on`: ask the router to forward the QUIC port),
    /// `IDN_PORTMAP_GATEWAY` (the router's IPv4 address, when the default route's isn't it
    /// or can't be found) and `IDN_SNAPSHOT_DIR` (the folders snapshots may be written
    /// into, comma separated); live streams' (idn-link.md §L.9.3): `IDN_LINK_SERVICES` (the
    /// site's services, [`parse_services`]), `IDN_LINK_STREAMS` (streams per link) and
    /// `IDN_STREAM_IDLE_S` (seconds before an idle stream ends); large files'
    /// (idn-link.md §L.9.2): `IDN_FILE_MAX_GB`, `IDN_FILES_MAX_GB`, `IDN_FILE_RATE` (bytes
    /// per second; `off`: none) and `IDN_FILE_FETCHES`; the DDNS updater's `IDN_DDNS…`
    /// ([`crate::link::ddns::Settings::from_env`]) and the tunnel's `IDN_TUNNEL…`
    /// ([`crate::link::tunnel::Settings::from_env`]).
    pub fn link_from_env(mut self) -> io::Result<Config> {
        self.files_from_env()?;
        self.ddns = crate::link::ddns::Settings::from_env()?;
        self.tunnel = crate::link::tunnel::Settings::from_env()?;
        // A quick tunnel reaches the HTTP port as it finally is (§SM.17: `--http-port` over
        // `IDN_HTTP`), not `IDN_HTTP` read again (drift audit A8).
        if let (Some(t), Some(http)) = (self.tunnel.as_mut(), self.http) {
            t.set_http(http);
        }
        if let Some(v) = idn_common::switches::value("IDN_DOWNLINK_RETRY_S") {
            self.downlink_retry = match v.trim().parse::<u64>() {
                Ok(n) if n >= 1 => Duration::from_secs(n),
                _ => {
                    return Err(idn_common::err::invalid_input(format!(
                        "IDN_DOWNLINK_RETRY_S: {v}: a number of seconds, at least 1"
                    )));
                }
            };
        }
        if let Some(v) = idn_common::switches::value("IDN_SNAPSHOT_DIR") {
            self.snapshot_dirs = v
                .split(',')
                .map(str::trim)
                .filter(|d| !d.is_empty())
                .map(PathBuf::from)
                .collect();
        }
        if let Some(p) = idn_common::switches::value("IDN_QUIC_PUBLIC") {
            if !idn_nat::punch::valid_public(&p) {
                return Err(idn_common::err::invalid_input(format!(
                    "IDN_QUIC_PUBLIC: {p}: a host:port"
                )));
            }
            self.quic_public = Some(p.trim().to_owned());
        }
        if let Some(v) = idn_common::switches::value("IDN_STUN") {
            self.stun = if idn_common::switches::says_off(&v) {
                Vec::new()
            } else {
                stun_list(&v)
            };
        }
        if idn_common::switches::value("IDN_PORTMAP").is_some() {
            self.portmap = idn_common::switches::on("IDN_PORTMAP");
        }
        if let Some(g) = idn_common::switches::value("IDN_PORTMAP_GATEWAY") {
            self.portmap_gateway = Some(g.trim().parse::<std::net::Ipv4Addr>().map_err(|_| {
                idn_common::err::invalid_input(format!(
                    "IDN_PORTMAP_GATEWAY: {g}: the router's IPv4 address"
                ))
            })?);
        }
        if let Some(v) = idn_common::switches::value("IDN_LINK_SERVICES") {
            self.services = parse_services(&v)?;
        }
        if let Some(v) = idn_common::switches::value("IDN_LINK_STREAMS") {
            self.stream_max = match v.trim().parse::<usize>() {
                Ok(n) if n >= 1 => n,
                _ => {
                    return Err(idn_common::err::invalid_input(format!(
                        "IDN_LINK_STREAMS: {v}: a number of streams, at least 1"
                    )));
                }
            };
        }
        if let Some(v) = idn_common::switches::value("IDN_STREAM_IDLE_S") {
            self.stream_idle = match v.trim().parse::<u64>() {
                Ok(n) if n >= 10 => Duration::from_secs(n),
                _ => {
                    return Err(idn_common::err::invalid_input(format!(
                        "IDN_STREAM_IDLE_S: {v}: a number of seconds, at least 10"
                    )));
                }
            };
        }
        Ok(self)
    }
}

/// STUN servers from a comma-separated text.
fn stun_list(v: &str) -> Vec<String> {
    v.split(',')
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect()
}

pub use idn_link::punch::LinkTimings;
pub use sidecar::SidecarOptions;
pub use remote_access::{
    DdnsAccess, Reached, RemoteAccess, Services, SiteMediaReach, TunnelAccess,
};
pub use site_media::SiteMedia;
pub(crate) use users_audit::TableAudit;
pub use files::FileRefused;
pub use streams::{
    Handler as StreamHandler, Incoming as StreamIncoming, Service, Target, parse_services,
    tags_allow,
};

/// How machines on the WebSocket can reach the QUIC port (idn-link.md §L.4.4), as `GET /api/reach` gives it.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct Reach {
    /// QUIC is on here at all.
    pub quic: bool,
    /// The administrator's forwarded `host:port`.
    pub public: Option<String>,
    /// The STUN servers asked (none: no hole punching).
    pub stun: Vec<String>,
    /// The QUIC socket's public address as STUN saw it last, and when.
    pub learned: Option<SocketAddr>,
    pub learned_ms: i64,
    /// A socket on `[::]` that takes IPv4 too: its public IPv4 address, and when, so
    /// machines with IPv4 only can punch as well (`learned` is the IPv6 one).
    pub learned_v4: Option<SocketAddr>,
    pub learned_v4_ms: i64,
    /// Why the last STUN query failed.
    pub stun_error: Option<String>,
    /// Port mapping on the router is on.
    pub portmap: bool,
    /// The address the router forwards to the QUIC port (`ip:port`), how it was mapped,
    /// and until when (ms since 1970; 0: a mapping without an end). Offered as a forwarded
    /// address is; kept through a failed renewal until the lease runs out.
    pub mapped: Option<String>,
    pub mapped_via: Option<idn_nat::portmap::Via>,
    pub mapped_until_ms: i64,
    /// Why the last mapping or renewal failed (the router refused, none answered, its
    /// outside address isn't public).
    pub portmap_error: Option<String>,
    /// Each service's reach from off site (§SM.17.2).
    pub services: Services,
    /// Site media's state (§SM.17.1).
    pub site_media: SiteMediaReach,
}

/// A token as stored.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenRecord {
    pub id: String,
    secret: String,
    /// The name the machine gets (else its own).
    pub name: Option<String>,
    pub tags: BTreeMap<String, String>,
    pub created_ms: i64,
    pub expires_ms: i64,
    /// The machine that used it.
    pub used_by: Option<String>,
}

/// A machine as stored and listed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Machine {
    pub fingerprint: String,
    pub name: String,
    /// Its name in MQTT topics (`idn/<topic>/…`): the name, made safe and unique.
    #[serde(default)]
    pub topic: String,
    pub tags: BTreeMap<String, String>,
    pub enrolled_ms: i64,
    pub last_seen_ms: i64,
    #[serde(default)]
    pub version: String,
    /// The application carrying its IDN Node (its releases' product, idn-site-manager.md
    /// §SM.9), as its hello and `node/carrier` last said; empty: none (no releases offered).
    #[serde(default)]
    pub carrier: String,
    #[serde(default)]
    pub revoked: bool,
    /// It left the site (its Node's `leave`): its link refused until it joins again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub left: bool,
    /// Now connected, by which transport, from where (not stored).
    #[serde(skip_deserializing)]
    pub online: Option<Online>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Online {
    pub transport: String,
    pub address: String,
    pub since_ms: i64,
    /// The machine's clock against the Site Manager's when it connected (ms; positive:
    /// the machine is behind), within the hello's travel time (idn-link.md §L.6.3).
    pub clock_offset_ms: i64,
    /// On QUIC after starting on the WebSocket: `direct` (an address offered) or
    /// `punched` (hole punching).
    pub quic_via: Option<String>,
    /// Why the machine's last attempt to move to QUIC failed (idn-link.md §L.4.4).
    pub quic_error: Option<String>,
    /// The link's round trip (ms): the Site Manager's own ping, every 10 s, either
    /// transport; none until the first answer.
    pub rtt_ms: Option<f64>,
}

/// Something that happened, for the application's side.
#[derive(Debug, Clone)]
pub enum Event {
    /// An item stored in the inbox (its sequence number).
    Stored(u64),
    /// A machine linked (its fingerprint).
    Online(String),
    /// A machine's link ended.
    Offline(String),
    /// A machine joined the site and has its record: how (`code`, `approval` or
    /// `token`, §SM.4.1).
    Enrolled(Box<Machine>, &'static str),
    /// A machine revoked.
    Revoked(String),
}

struct Shared {
    cfg: Config,
    authority: Authority,
    tls: Arc<rustls::ServerConfig>,
    /// The Site Manager's tables (idn-store.md): `site.redb` in the state folder, or the
    /// application's Postgres (idn-store.md §ST.10).
    store: Store,
    /// Where the store is kept, for its parts' stores beside it (Voice, the broker).
    backend: Backend,
    /// The site's one settings store on [`Shared::store`] (§SM.5.4): the authority's
    /// options, the module files, the templates.
    settings: crate::site_settings::SiteSettings,
    /// The site's users and roles (§SM.3.1), shared with the rest of the Site Manager.
    users: Arc<crate::users::Users>,
    /// Told when a named API key is used on the API (the Site Manager's list keeps its
    /// `last_used`); at most once a minute a key.
    #[allow(clippy::type_complexity)]
    key_used: Mutex<Option<Arc<dyn Fn(&str) + Send + Sync>>>,
    /// Told when a user is changed (password, role) or removed: the LAN API's sessions of
    /// theirs end (§SM.3.1).
    #[allow(clippy::type_complexity)]
    user_changed: Mutex<Option<Arc<dyn Fn(&str) + Send + Sync>>>,
    /// The DDNS updater's state, while it runs (idn-site-manager.md §SM.17).
    ddns: Arc<Mutex<Option<crate::link::ddns::Status>>>,
    /// The tunnel's state, while it runs, and the link's address through it (one more
    /// address machines are given).
    tunnel: Arc<Mutex<Option<crate::link::tunnel::Status>>>,
    tunnel_url: Mutex<Option<String>>,
    /// The runtime it started on: what it spawns from a caller's own thread (the panel's
    /// rollout, lab F10) goes there.
    rt: tokio::runtime::Handle,
    /// When each named key was last told used.
    keys_noted: crate::tokens::KeyUse,
    /// Held while a machine's record is first made (or taken back): its topic is picked
    /// against the records there, so two joins at once never get the same one.
    new_records: Mutex<()>,
    /// Machines enrolling by token now (their record made by the enrolment itself, not
    /// by the authority's event of their join).
    enrolling: Mutex<std::collections::HashSet<String>>,
    /// Connected machines: their link, its details and a number telling links apart.
    online: Mutex<HashMap<String, (Link, Online, u64)>>,
    /// [`SiteManager::link_sides`] as last built, and when: the machine list asks for it
    /// several times a second while a panel waits for changes.
    sides: Mutex<Option<(std::time::Instant, crate::machines::LinkSides)>>,
    events: broadcast::Sender<Event>,
    broker: Broker,
    /// The site's one event log (`crate::journal`).
    journal: crate::journal::Journal,
    /// The site's one update manager (`crate::updates`); this link is its link way.
    updates: Arc<crate::updates::Updates>,
    /// Machines' requests waiting for the application's answer, by item id (hex): one
    /// machine's at a time per id.
    answers: Mutex<HashMap<String, Waiting>>,
    /// Kept inbox items were delivered up to here; a new subscriber has them sent again
    /// to persistent sessions only.
    rescan: tokio::sync::Notify,
    /// Machines' batches waiting to be stored, each with where its answer goes: those that
    /// arrive while a commit runs are stored together in the next (one disk sync for
    /// many machines' batches).
    #[allow(clippy::type_complexity)]
    store_waiting: Mutex<
        Vec<(
            String,
            Vec<Item>,
            std::sync::mpsc::SyncSender<io::Result<Vec<Option<u64>>>>,
        )>,
    >,
    /// Held by whoever stores.
    store_committing: Mutex<()>,
    /// Wakes a machine's down-link delivery, by fingerprint.
    downlink: Mutex<HashMap<String, Arc<tokio::sync::Notify>>>,
    /// Running remote-support screen sessions (idn-site-manager.md §SM.10.3), by session id.
    screens: Mutex<HashMap<String, Arc<ScreenSession>>>,
    /// Days a message no application has taken is held (idn-site-manager.md §SM.6.3); 0: until one takes it.
    hold_days: std::sync::atomic::AtomicU32,
    /// The sidecar's state (idn-site-manager-sidecar.md); idle when it isn't one.
    sidecar: sidecar::State,
    /// IDN Voice (§SM.12), when this Site Manager runs it (a sidecar's): held while it
    /// runs.
    voice: Mutex<Option<crate::voice::Running>>,
    /// Where the Site Manager's Voice is (its own, or the host's), for `GET /api/voice`.
    voice_found: Mutex<Option<crate::voice::Found>>,
    /// The tasks that run for its life (the QUIC accept loop, the hourly prune, the
    /// broker's hooks…), ended by `shutdown`.
    tasks: Mutex<Vec<tokio::task::AbortHandle>>,
    /// The site's door (idn-nat.md §NAT.6): one UDP port for every internet-facing service.
    door: Mutex<Option<Arc<idn_nat::door::Door>>>,
    /// The machine link's service on it, for STUN and hole punching (idn-link.md §L.4.4).
    quic: Mutex<Option<Arc<transport::QuicServer>>>,
    /// How machines can reach QUIC, and a count bumped when that changes (each WebSocket
    /// link's offer is sent again).
    reach: Mutex<Reach>,
    offers: tokio::sync::watch::Sender<u64>,
    /// Asks STUN again now (the servers changed, or a machine wants to punch).
    stun_now: tokio::sync::Notify,
    /// When each machine last had the Site Manager punch towards it.
    punched: Mutex<HashMap<String, std::time::Instant>>,
    /// Each machine's direct-link asks in the last minute (idn-link.md §L.4.6).
    direct_asks: Mutex<HashMap<String, Vec<std::time::Instant>>>,
    /// Port mapping on the router: maps or renews now (turned on or off); the mapping
    /// held, deleted on a clean stop.
    portmap_now: tokio::sync::Notify,
    /// The site media setting changed: the gateway started again or stopped.
    site_media_now: tokio::sync::Notify,
    /// The DDNS updater's and the tunnel's tasks, ended when they change.
    ddns_task: Mutex<Option<tokio::task::AbortHandle>>,
    tunnel_task: Mutex<Option<tokio::task::AbortHandle>>,
    /// The site media gateway as it runs now.
    gateway: Mutex<site_media::GatewayNow>,
    mapping: Mutex<Option<idn_nat::portmap::Mapping>>,
    /// Held while the router is asked (a mapping made or renewed, or deleted), so a
    /// delete on a stop comes after a mapping in flight and deletes what it made.
    portmap_busy: tokio::sync::Mutex<()>,
    /// Large files over the link (idn-link.md §L.9.2): the store, the fetches under way.
    files: files::State,
    /// Live streams (idn-link.md §L.9.3): handlers, open streams per machine, the audit's notes.
    streams: streams::State,
}

/// The hold when nothing is set: 7 days.
pub const HOLD_DAYS: u32 = 7;

/// The site's own settings on the volume (`settings.json`), set through the API.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct SiteSettings {
    #[serde(default = "default_hold")]
    hold_days: u32,
    /// The forwarded QUIC `host:port` (idn-link.md §L.4.4); `Some("")`: none, whatever the start
    /// settings say; `None`: as they say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    quic_public: Option<String>,
    /// STUN servers (empty: no hole punching); `None`: as the start settings say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stun: Option<Vec<String>>,
    /// Port mapping on the router; `None`: as the start settings say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    portmap: Option<bool>,
    /// Site media through the door (idn-node.md §N.14.2); `None`: off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    site_media: Option<SiteMedia>,
    /// DDNS and tunnel as set through the API (§SM.17.2); `None`: as the start settings say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    remote: Option<remote_access::SavedRemote>,
}

fn default_hold() -> u32 {
    HOLD_DAYS
}

/// The saved settings; the defaults when there are none. A damaged file is set aside
/// (`settings.json.bad-SECS-PID-N`) and logged, not read as none and then saved over.
fn load_settings(dir: &std::path::Path) -> SiteSettings {
    let defaults = || SiteSettings {
        hold_days: HOLD_DAYS,
        quic_public: None,
        stun: None,
        portmap: None,
        site_media: None,
        remote: None,
    };
    match idn_common::fsutil::load_json(&dir.join("settings.json")) {
        Ok(s) => s.unwrap_or_else(defaults),
        Err(e) => {
            idn_open_protocol::log::log(&format!("site manager: {e}"));
            defaults()
        }
    }
}

/// Who may do what (idn-site-manager.md §SM.10.1): the API key is an administrator; Voice's sign-ins have
/// their users' roles. Shared with the media Site Manager.
pub use idn_open_protocol::web::Role;

mod broker_side;
pub(crate) mod compat;
pub(crate) use compat::compat_json;
pub(crate) use updates::release_part_path;
mod dead_letters;
mod downlink;
mod enrol;
mod files;
mod machine_links;
mod machine_modules;
mod screens;
mod streams;
pub mod sidecar;
mod remote_access;
mod site_media;
mod updates;
mod users_audit;

/// What a browser needs to watch a session (idn-site-manager.md §SM.10.3): a receiver for the frames, the
/// latest keyframe to start on, whether control is allowed, and the machine.
pub type ScreenWatch = (
    broadcast::Receiver<Arc<Vec<u8>>>,
    Option<Arc<Vec<u8>>>,
    bool,
    String,
);

/// A running screen session: the pictures fan out to the browsers watching it, and the
/// latest keyframe is kept so a browser that joins can start decoding at once.
struct ScreenSession {
    fp: String,
    /// The way the machine is reached for it (§SM.10.7): `link`, or `lan` (its trust
    /// connection, for a machine with no link).
    via: &'static str,
    /// Browser-ready frame records (`[u8 keyframe][i64 pts_ms LE][H.264]`).
    frames: broadcast::Sender<Arc<Vec<u8>>>,
    last_keyframe: Mutex<Option<Arc<Vec<u8>>>>,
    control: bool,
    user: String,
    started_ms: i64,
    /// Browsers watching now: the session ends (and the machine stops capturing) when the
    /// last one leaves, so a screen is captured only while someone watches (idn-site-manager.md §SM.10.3).
    viewers: std::sync::atomic::AtomicUsize,
}

/// Where a machine's request waits for the application's (status, payload).
type Answer = tokio::sync::oneshot::Sender<(u8, Vec<u8>)>;

/// A machine's request waiting for its answer.
struct Waiting {
    /// The machine that asked, and its topic (an MQTT answer comes on its `res/`).
    fp: String,
    topic: String,
    /// Tells this wait apart from a later one under the same id (the machine asking
    /// again), so the one that ends removes only its own.
    serial: u64,
    tx: Answer,
}

/// The Site Manager. Cheap to clone.
#[derive(Clone)]
pub struct SiteManager(Arc<Shared>);

/// A Site Manager not held up by its holder (Voice's view of it: Voice is held by the
/// Site Manager, so a strong one would keep both, and the database, for ever).
#[derive(Clone)]
pub(crate) struct WeakSiteManager(std::sync::Weak<Shared>);

impl WeakSiteManager {
    /// The Site Manager, while it runs.
    pub(crate) fn upgrade(&self) -> Option<SiteManager> {
        self.0.upgrade().map(SiteManager)
    }
}

impl SiteManager {
    /// Opens the volume (creating the site CA on first start) and starts listening on
    /// QUIC; the WebSocket side is [`SiteManager::router`], served by the caller's HTTP
    /// server.
    pub async fn start(cfg: Config) -> io::Result<SiteManager> {
        std::fs::create_dir_all(&cfg.data_dir)?;
        updates::sweep_release_parts(&cfg.data_dir);
        // The store first: on Postgres it puts the state folder's files back (the site CA's
        // folder, the settings) before anything there is opened (idn-store.md §ST.6). The
        // Site Manager this is part of opened it already, before its site authority.
        let (store, backend, opened_here) = match &cfg.store {
            Some((s, b)) => (s.clone(), b.clone(), false),
            None => {
                let mut backend = Backend::from_env(&cfg.data_dir.join("site.redb"))?
                    .program("idn-site-manager");
                if let Some(schema) = &cfg.store_schema {
                    backend = backend.with_schema(schema)?;
                }
                let store = Store::open(&backend)?;
                store.files_start(&cfg.data_dir)?;
                (store, backend, true)
            }
        };
        sidecar::move_redb_into(&store, &cfg.data_dir)?;
        store.write(|w| {
            w.create_table(TOKENS)?;
            w.create_table(MACHINES)?;
            w.create_table(SEEN)?;
            w.create_table(INBOX)?;
            w.create_table(COUNTS)?;
            w.create_table(OUTBOUND)?;
            w.create_table(AUDIT)?;
            w.create_table(COMMANDS)?;
            w.create_table(DEAD)?;
            w.create_table(RECENT)?;
            w.create_table(RECENT_IDS)?;
            w.create_table(INBOX_TAGS)
        })?;
        // The application put a backup of the database back and marked it restored: what
        // a restore of a snapshot renews is renewed here too (a new stream id, unused
        // tokens voided; idn-store.md §ST.10.3). The mark is cleared only once
        // that is done: a renewal that fails is done again at the next start.
        if store.restored()? {
            sidecar::renew_after_restore_store(&store)?;
            store.clear_restored()?;
        }
        // What the site CA and other libraries write in the folder on their own reaches
        // the store within this long; the Site Manager's own writes are sent at once
        // (`files_changed`). (The Site Manager that opened it set this up already.)
        if opened_here {
            store.files_sync_every(cfg.data_dir.clone(), Duration::from_secs(30));
        }
        // The site's one settings store (E6, §SM.5.4), and the authority's options in it:
        // one opened here from its first moment; one given (the Site Manager's, already
        // there) kept there from now on.
        let settings = crate::site_settings::SiteSettings::open(&store)?;
        let authority = match &cfg.authority {
            Some(a) => {
                a.keep_options_in(Arc::new(settings.clone()))?;
                a.clone()
            }
            None => Authority::open_with_options(
                AuthorityConfig {
                    state_dir: cfg.data_dir.join("authority"),
                    passphrase: None,
                },
                Arc::new(settings.clone()),
            )?,
        };
        // A site CA made at this start, sent at once.
        if let Err(e) = store.files_sync(&cfg.data_dir) {
            idn_open_protocol::log::log(&format!("site manager: store: files: {e}"));
        }
        let tls = Arc::new(idn_link::tls::server_config(
            &authority.server_creds(),
            &authority.ca_der(),
        )?);
        let (events, _) = broadcast::channel(1024);
        // The broker's store beside the Site Manager's (on Postgres its own schema). A
        // sidecar's broker serves no application (its inbox goes to the API), so it stays
        // the file it always was and takes no schema or connections of the database.
        let mqtt_at = cfg.data_dir.join("mqtt.redb");
        let mqtt_at_file = mqtt_at.clone();
        let mqtt_backend = if cfg.sidecar.is_some() {
            Backend::Redb(mqtt_at)
        } else {
            backend.sibling(&mqtt_at, "mqtt")?
        };
        let mqtt_store = Store::open(&mqtt_backend)?;
        // A broker that ran on `mqtt.redb` before: moved in at the first start on Postgres.
        idn_store::snapshot::move_from_redb(&mqtt_store, &mqtt_at_file, idn_mqtt::TABLES)?;
        let (broker, hooks) = Broker::open_store(mqtt_store)?;
        broker.set_commands(cfg.mqtt_commands);
        // The site's one event log, published on this broker (§SM.6.2).
        let journal = match &cfg.journal {
            Some(j) => j.clone(),
            None => crate::journal::Journal::open(&store)?,
        };
        journal.set_broker(broker.clone());
        let updates = match &cfg.updates {
            Some(u) => u.clone(),
            None => crate::updates::Updates::new(
                &cfg.data_dir,
                authority.clone(),
                Some(store.clone()),
            ),
        };
        let saved = load_settings(&cfg.data_dir);
        let reach = Reach {
            quic: cfg.quic.is_some(),
            public: match &saved.quic_public {
                Some(p) => Some(p.clone()).filter(|p| !p.is_empty()),
                None => cfg.quic_public.clone(),
            },
            stun: saved.stun.clone().unwrap_or_else(|| cfg.stun.clone()),
            portmap: saved.portmap.unwrap_or(cfg.portmap),
            ..Default::default()
        };
        let users = cfg
            .users
            .clone()
            .unwrap_or_else(|| Arc::new(crate::users::Users::new(&cfg.data_dir)));
        let sm = SiteManager(Arc::new(Shared {
            cfg: cfg.clone(),
            authority,
            tls,
            store,
            backend,
            settings,
            users,
            key_used: Mutex::new(None),
            user_changed: Mutex::new(None),
            ddns: Arc::new(Mutex::new(None)),
            tunnel: Arc::new(Mutex::new(None)),
            tunnel_url: Mutex::new(None),
            rt: tokio::runtime::Handle::current(),
            new_records: Mutex::new(()),
            keys_noted: Default::default(),
            enrolling: Mutex::new(std::collections::HashSet::new()),
            online: Mutex::new(HashMap::new()),
            sides: Mutex::new(None),
            events,
            broker,
            journal,
            updates,
            answers: Mutex::new(HashMap::new()),
            rescan: tokio::sync::Notify::new(),
            store_waiting: Mutex::new(Vec::new()),
            store_committing: Mutex::new(()),
            downlink: Mutex::new(HashMap::new()),
            screens: Mutex::new(HashMap::new()),
            hold_days: std::sync::atomic::AtomicU32::new(saved.hold_days),
            voice: Mutex::new(None),
            voice_found: Mutex::new(None),
            tasks: Mutex::new(Vec::new()),
            door: Mutex::new(None),
            quic: Mutex::new(None),
            reach: Mutex::new(reach),
            offers: tokio::sync::watch::channel(0).0,
            stun_now: tokio::sync::Notify::new(),
            punched: Mutex::new(HashMap::new()),
            direct_asks: Mutex::new(HashMap::new()),
            portmap_now: tokio::sync::Notify::new(),
            site_media_now: tokio::sync::Notify::new(),
            ddns_task: Mutex::new(None),
            tunnel_task: Mutex::new(None),
            gateway: Mutex::default(),
            mapping: Mutex::new(None),
            portmap_busy: tokio::sync::Mutex::new(()),
            files: files::State::new(&cfg),
            streams: Default::default(),
            sidecar: sidecar::State::new(),
        }));
        // The site's one audit is the store's from now on (§SM.3.3).
        sm.audit_into_store();
        // The link's way for updates, and the update manager's audit the link's (its
        // machine field).
        sm.0.updates.set_link(Arc::new(updates::LinkWay(sm.downgrade())));
        let w = sm.downgrade();
        sm.0.updates.set_audit(Arc::new(
            move |by: &str, fp: &str, action: &str, detail: serde_json::Value| {
                if let Some(sm) = w.upgrade() {
                    sm.audit(by, fp, action, detail);
                }
            },
        ));
        // Remote support to machines on the LAN with no link (§SM.10.7).
        sm.take_node_traffic();
        if let Some(addr) = cfg.mqtt {
            sm.serve_mqtt_tcp(addr).await?;
        }
        // Every machine is offline until it connects.
        for m in sm.machines().unwrap_or_default() {
            sm.publish_status(&m.fingerprint);
        }
        sm.sidecar_start()?;
        // (Its tasks for its life are kept, to be ended by `shutdown`: each holds it, and
        // with it the store and the QUIC port, as long as it runs.)
        if cfg.sidecar.is_none() {
            sm.keep_task(tokio::spawn(sm.clone().deliver()));
        }
        sm.keep_task(tokio::spawn(sm.clone().hooks(hooks)));
        // Commands held when it stopped: on their way again (the machine's claim keeps
        // one from running twice).
        sm.resume_commands();
        sm.keep_task(tokio::spawn(sm.clone().announce()));
        // Its names kept on its public address, and its tunnel with the address through it
        // given to machines (§SM.17): as set through the API, else the start settings.
        let (ddns, tunnel) = sm.remote_at_start();
        sm.run_ddns(ddns);
        sm.run_tunnel(tunnel);
        if let Some(addr) = cfg.quic {
            let door = Arc::new(idn_nat::door::Door::bind(addr, transport::door_limits())?);
            let (creds, ca) = (sm.0.authority.server_creds(), sm.0.authority.ca_der());
            let q = Arc::new(transport::QuicServer::on_door(door.clone(), move || {
                idn_link::tls::door_tls(&creds, &ca)
            }));
            idn_open_protocol::log::log(&format!(
                "site manager: the door (QUIC) on UDP {}",
                q.local_addr()?
            ));
            *sm.0.door.lock_ok() = Some(door);
            *sm.0.quic.lock_ok() = Some(q.clone());
            // Its public address learned by STUN, for hole punching (idn-link.md §L.4.4).
            sm.keep_task(tokio::spawn(sm.clone().learn_public()));
            // And by asking the router to forward it, when that is on (idn-link.md §L.4.4).
            sm.keep_task(tokio::spawn(sm.clone().keep_port_mapped()));
            let me = sm.clone();
            sm.keep_task(tokio::spawn(async move {
                while let Some(link) = q.accept().await {
                    let me = me.clone();
                    tokio::spawn(async move { me.link(link).await });
                }
            }));
        }
        // Remote sites' and off-site machines' media and trust over their links.
        sm.start_site_media()?;
        // Old item ids forgotten every hour.
        let me = sm.clone();
        sm.keep_task(tokio::spawn(async move {
            loop {
                let _ = me.prune_seen();
                tokio::time::sleep(Duration::from_secs(3600)).await;
            }
        }));
        Ok(sm)
    }

    /// A task that runs for the Site Manager's life, ended by [`shutdown`](Self::shutdown).
    pub(crate) fn keep_task<T>(&self, h: tokio::task::JoinHandle<T>) {
        self.0.tasks.lock_ok().push(h.abort_handle());
    }

    /// The tasks kept for its life ended and its QUIC endpoint closed (the last of a
    /// stop): what they held (the Site Manager, its store, the UDP port) let go.
    pub(crate) fn end_tasks(&self) {
        for t in std::mem::take(&mut *self.0.tasks.lock_ok()) {
            t.abort();
        }
        self.0.quic.lock_ok().take();
        if let Some(d) = self.0.door.lock_ok().take() {
            d.close();
        }
    }

    /// TCP for MQTT clients on `addr`, served by the site's broker for the Site Manager's
    /// life.
    pub(crate) async fn serve_mqtt_tcp(&self, addr: SocketAddr) -> io::Result<()> {
        let l = tokio::net::TcpListener::bind(addr).await?;
        idn_open_protocol::log::log(&format!("site manager: MQTT on TCP {}", l.local_addr()?));
        // A container's: every client with a login (its loopback may be the host's).
        self.keep_task(tokio::spawn(crate::mqtt_site::accept(
            l,
            self.0.broker.clone(),
            false,
        )));
        Ok(())
    }

    /// The volume.
    pub fn data_dir(&self) -> &std::path::Path {
        &self.0.cfg.data_dir
    }

    /// Sends what changed in the state folder's files to the store (on Postgres; nothing
    /// on redb), right after the Site Manager's own writes there: an enrolment, a revoke,
    /// the settings, the site password, `updates.json`, a kept release. A failure is logged;
    /// the sync every 30 seconds tries again. Never inside a write transaction.
    pub(crate) fn files_changed(&self) {
        if let Err(e) = self.0.store.files_sync(&self.0.cfg.data_dir) {
            idn_open_protocol::log::log(&format!("site manager: store: files: {e}"));
        }
    }

    /// Days a message no application has taken is held before it goes (idn-site-manager.md §SM.6.3), on the
    /// Site Manager's own clock; 0: held until an application takes it.
    pub fn hold_days(&self) -> u32 {
        self.0.hold_days.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Sets the hold (at most 10 years), kept on the volume.
    pub fn set_hold_days(&self, days: u32) -> io::Result<()> {
        if days > 3650 {
            return Err(idn_common::err::invalid_input(
                "the hold is 0 (until taken) to 3650 days",
            ));
        }
        let mut s = load_settings(&self.0.cfg.data_dir);
        s.hold_days = days;
        idn_common::fsutil::write_atomic(
            &self.0.cfg.data_dir.join("settings.json"),
            &serde_json::to_vec_pretty(&s).unwrap_or_default(),
        )?;
        self.files_changed();
        self.0
            .hold_days
            .store(days, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }

    /// The addresses machines are given: `IDN_PUBLIC_URLS`, then the tunnel's (§SM.17), at
    /// most [`MAX_PUBLIC_URLS`] (a machine ignores a longer list; idn-link.md §L.4.5).
    pub fn public_urls(&self) -> Vec<String> {
        let mut v = self.0.cfg.public_urls.clone();
        if let Some(t) = self.0.tunnel_url.lock_ok().clone()
            && !v.contains(&t)
        {
            v.truncate(MAX_PUBLIC_URLS - 1);
            v.push(t);
        }
        v.truncate(MAX_PUBLIC_URLS);
        v
    }

    /// The link's address through the tunnel, now `a`: connected machines are sent the
    /// new list at once (idn-link.md §L.4.5).
    fn set_tunnel_url(&self, a: String) {
        let changed = {
            let mut cur = self.0.tunnel_url.lock_ok();
            let changed = cur.as_deref() != Some(a.as_str());
            *cur = Some(a);
            changed
        };
        if changed {
            let me = self.clone();
            self.0.rt.spawn(async move { me.push_site_settings().await });
        }
    }

    /// The tunnel's state (§SM.17); `None` when it is off.
    pub fn tunnel(&self) -> Option<crate::link::tunnel::Status> {
        self.0.tunnel.lock_ok().clone()
    }

    /// The DDNS updater's state (idn-site-manager.md §SM.17); `None` when it is off.
    pub fn ddns(&self) -> Option<crate::link::ddns::Status> {
        self.0.ddns.lock_ok().clone()
    }

    /// The site CA's fingerprint.
    pub fn ca_fingerprint(&self) -> String {
        self.0.authority.ca_fingerprint()
    }

    pub fn authority(&self) -> &Authority {
        &self.0.authority
    }

    /// Events as they happen.
    pub fn events(&self) -> broadcast::Receiver<Event> {
        self.0.events.subscribe()
    }

    /// The MQTT broker (idn-site-manager.md §SM.6).
    pub fn broker(&self) -> &Broker {
        &self.0.broker
    }

    // ---- tokens (idn-site-manager.md §SM.4.4)

    // ---- machines

    // ---- the inbox

    // ---- commands to machines

    // ---- links

    // ---- module settings (idn-node.md §N.44)

    // ---- down the link

    // ---- MQTT (idn-site-manager.md §SM.6)

    // ---- users and roles (idn-site-manager.md §SM.10.1)

    // ---- the audit (idn-site-manager.md §SM.10.6)

    // ---- remote-support screen sessions (idn-site-manager.md §SM.10.3)

    /// The HTTP routes: `/healthz`, the WebSocket link at `/idn/link`, and the API under
    /// `/api` (bearer `api_key`).
    pub fn router(&self, api_key: String) -> axum::Router {
        crate::link::http::router(self.clone(), api_key)
    }

    /// The site's door (idn-nat.md §NAT.6), when QUIC is on.
    pub(crate) fn door(&self) -> Option<Arc<idn_nat::door::Door>> {
        self.0.door.lock_ok().clone()
    }

    /// Voice, run by this Site Manager (a sidecar's), kept for its life (dropped, it
    /// stops).
    pub(crate) fn hold_voice(&self, v: crate::voice::Running) {
        self.set_voice_found(v.found());
        *self.0.voice.lock_ok() = Some(v);
    }

    /// Where the Site Manager's Voice is ([`crate::voice::info`]); `None`: it isn't
    /// running.
    pub(crate) fn set_voice_found(&self, f: Option<crate::voice::Found>) {
        *self.0.voice_found.lock_ok() = f;
    }

    /// [`set_voice_found`](Self::set_voice_found)'s.
    pub(crate) fn voice_found(&self) -> Option<crate::voice::Found> {
        self.0.voice_found.lock_ok().clone()
    }

    /// A view of it that doesn't keep it running.
    pub(crate) fn downgrade(&self) -> WeakSiteManager {
        WeakSiteManager(Arc::downgrade(&self.0))
    }

    /// Where the store is kept (Voice's store goes beside it).
    pub(crate) fn backend(&self) -> &Backend {
        &self.0.backend
    }

    /// The site's users and roles (§SM.3.1).
    pub(crate) fn site_users(&self) -> &Arc<crate::users::Users> {
        &self.0.users
    }

    /// `f` told when a named API key is used on this API (the Site Manager's key list
    /// notes its `last_used`).
    pub(crate) fn on_key_used(&self, f: Arc<dyn Fn(&str) + Send + Sync>) {
        *self.0.key_used.lock_ok() = Some(f);
    }

    /// `f` told the user's name when a user is changed or removed here (the LAN API ends
    /// that user's sessions).
    pub(crate) fn on_user_changed(&self, f: Arc<dyn Fn(&str) + Send + Sync>) {
        *self.0.user_changed.lock_ok() = Some(f);
    }

    pub(crate) fn tls(&self) -> Arc<rustls::ServerConfig> {
        self.0.tls.clone()
    }
}

/// A value's name as topic levels: `/` keeps its meaning, empty levels are dropped, and
/// each level is written as [`idn_mqtt::topic::level`] writes one.
pub(crate) fn point_topic(name: &str) -> Option<String> {
    let levels: Vec<_> = name
        .split('/')
        .filter(|l| !l.is_empty())
        .map(idn_mqtt::topic::level)
        .collect();
    (!levels.is_empty()).then(|| levels.join("/"))
}

fn user_prop<'a>(m: &'a Msg, k: &str) -> Option<&'a str> {
    m.props
        .user
        .iter()
        .find(|(a, _)| a == k)
        .map(|(_, v)| v.as_str())
}

fn storable(op: u8) -> bool {
    matches!(op, wire::OP_MESSAGE | wire::OP_VALUES | wire::OP_FILE)
}
