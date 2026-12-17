//! The Site Manager's link component (idn-site-manager.md, idn-link.md): the links from
//! the site's machines (QUIC and WebSocket), enrolment by token, and what the machines
//! send, stored before it is acknowledged and handed to the application server's side
//! (the MQTT broker, or a sidecar's event stream).

use idn_authority::{Authority, AuthorityConfig};
use idn_common::sync::LockOk as _;
use idn_link::store;
use idn_link::token::{self, Token};
use idn_link::transport::{self, Link};
use idn_link::wire::{self, Item};
use idn_mqtt::{Broker, Hook, Msg};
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
/// The tags of a machine of the site that has no record here (on the LAN only,
/// idn-site-manager.md §SM.4.5), by fingerprint → the same JSON as a record's `tags`.
/// Moved into its record, in the write that makes it, when it first connects over the
/// link: a machine keeps its tags whichever way it reaches the site.
pub(crate) const LAN_TAGS: Table<str, [u8]> = Table::new("lan_tags");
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
/// The inbox by machine, for its limit per machine: fingerprint
/// (64 bytes), then the item's inbox sequence (u64 BE) → the inbox record's size in
/// bytes. Each machine's items and bytes are counted in [`COUNTS`] (`inbox_items/<fp>`,
/// `inbox_bytes/<fp>`), kept with it in the same writes.
pub(crate) const INBOX_BY: Table<[u8], u64> = Table::new("inbox_by_machine");

/// Machine `fp`'s row key in [`INBOX_BY`].
fn inbox_by_key(fp: &str, seq: u64) -> Vec<u8> {
    let mut k = fp.as_bytes().to_vec();
    k.extend_from_slice(&seq.to_be_bytes());
    k
}

/// An inbox record's machine (its first 64 bytes).
fn rec_fp(rec: &[u8]) -> Option<&str> {
    std::str::from_utf8(rec.get(..64)?).ok()
}

/// Machine `fp`'s items and bytes in the inbox now, as counted.
fn inbox_held(r: &idn_store::Read<'_>, fp: &str) -> io::Result<(u64, u64)> {
    Ok((
        r.get(COUNTS, format!("inbox_items/{fp}").as_str())?
            .unwrap_or(0),
        r.get(COUNTS, format!("inbox_bytes/{fp}").as_str())?
            .unwrap_or(0),
    ))
}

/// Machine `fp`'s counts set (both gone at none).
fn inbox_held_set(w: &idn_store::Write<'_>, fp: &str, items: u64, bytes: u64) -> io::Result<()> {
    let (ki, kb) = (format!("inbox_items/{fp}"), format!("inbox_bytes/{fp}"));
    if items == 0 {
        w.remove(COUNTS, ki.as_str())?;
        w.remove(COUNTS, kb.as_str())?;
        return Ok(());
    }
    w.insert(COUNTS, ki.as_str(), &items)?;
    w.insert(COUNTS, kb.as_str(), &bytes)
}

/// Inbox record `rec` put at `seq` (in the write `w`): indexed by its machine and counted.
fn inbox_by_put(w: &idn_store::Write<'_>, seq: u64, rec: &[u8]) -> io::Result<()> {
    let Some(fp) = rec_fp(rec) else {
        return Ok(());
    };
    let size = rec.len() as u64;
    w.insert(INBOX_BY, inbox_by_key(fp, seq).as_slice(), &size)?;
    let (items, bytes) = inbox_held(w, fp)?;
    inbox_held_set(w, fp, items + 1, bytes + size)
}

/// Inbox record `rec` at `seq` gone (in the write `w`): out of its machine's index and
/// counts (once: a record not indexed isn't counted off).
fn inbox_by_take(w: &idn_store::Write<'_>, seq: u64, rec: &[u8]) -> io::Result<()> {
    let Some(fp) = rec_fp(rec) else {
        return Ok(());
    };
    let Some(size) = w.remove(INBOX_BY, inbox_by_key(fp, seq).as_slice())? else {
        return Ok(());
    };
    let (items, bytes) = inbox_held(w, fp)?;
    inbox_held_set(w, fp, items.saturating_sub(1), bytes.saturating_sub(size))
}

/// A machine's tags as one property: `key=value` pairs, comma separated, in key order.
pub fn tags_text(tags: &BTreeMap<String, String>) -> String {
    tags.iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(",")
}

/// The append-only audit (idn-site-manager.md §SM.10.6): a sequence → one JSON record.
pub(crate) const AUDIT: Table<u64, [u8]> = Table::new("audit");
/// Counters: `inbox`, `outbound` (the last sequence numbers given), the journal's
/// (one table, declared once).
pub(crate) use crate::journal::COUNTS;

/// How long item ids are remembered for repeats (idn-link.md §L.6.3).
const SEEN_FOR_MS: i64 = 24 * 3600 * 1000;

/// How long a message sent down that nothing on the machine took is kept before it goes
/// again ([`Config::downlink_retry`]).
const DOWNLINK_RETRY: Duration = Duration::from_secs(30);

/// How many times an item sent down that wasn't taken is tried before it becomes a dead
/// letter ([`Config::downlink_tries`]).
pub const DOWNLINK_TRIES: u32 = 10;

// The wire kinds of the Site Manager's own items (idn-link.md), each written once on this
// side. (The Node writes its own copies; shared constants belong in `idn-link`.)
/// A message on (or from) a machine's own MQTT broker (§SM.6.4).
pub(crate) const KIND_MQTT: &str = idn_link::mqtt::KIND;
/// A release offered to a machine (§SM.9.3).
pub(crate) const KIND_UPDATE_OFFER: &str = idn_link::update::OFFER;
/// A machine fetching a piece of the release offered to it (§SM.9.3).
pub(crate) const KIND_UPDATE_PIECE: &str = idn_link::update::PIECE;
/// A machine asked to go back to its earlier release (§SM.9.3).
pub(crate) const KIND_UPDATE_ROLLBACK: &str = idn_link::update::ROLLBACK;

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
    /// Where `cloudflared` is, for a tunnel set through the API or saved (those settings
    /// have no program of their own): a host that installed it says where, without an
    /// environment variable. `None`: the program of [`tunnel`](Self::tunnel) when that
    /// has one, else `IDN_CLOUDFLARED`, else looked for (the `PATH`; on Windows also
    /// `cloudflared\cloudflared.exe` under `%ProgramFiles(x86)%` and `%ProgramFiles%`).
    pub cloudflared: Option<std::path::PathBuf>,
    /// How long a message sent down that nothing on the machine took (its local MQTT
    /// endpoint off, starting or failed: `ST_UNKNOWN`) is kept before it goes again; it
    /// goes again at the machine's next link too (`IDN_DOWNLINK_RETRY_S`, default 30 s).
    pub downlink_retry: Duration,
    /// How many times an item sent down is tried while the machine doesn't take it (no
    /// answer, nothing there takes it yet) before it becomes a dead letter, so it can't
    /// hold up the items behind it for ever; one the machine refuses becomes one at once
    /// (`IDN_DOWNLINK_TRIES`, default [`DOWNLINK_TRIES`]).
    pub downlink_tries: u32,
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
    /// The file store's index: how long the folder must have been still
    /// before its modified time alone is trusted (`IDN_FILE_INDEX_STILL_MS`, 2000 ms).
    pub file_index_still: Duration,
    /// The index made again from a full walk at most this far apart
    /// (`IDN_FILE_INDEX_REWALK_S`, 60 s).
    pub file_index_rewalk: Duration,
    /// The most names the index holds; a folder with more is walked at every ask
    /// (`IDN_FILE_INDEX_NAMES`, 100000).
    pub file_index_names: usize,
    /// The most file ids changed between two asks kept to look at again; past it the
    /// folder is walked whole (`IDN_FILE_INDEX_CHANGED`, 4096).
    pub file_index_changed: usize,
    /// The folder watched by the operating system (`IDN_FILE_INDEX_WATCH`): `None` (auto,
    /// the default) where it can be, `Some(true)` on (said when it can't), `Some(false)`
    /// off (the folder's time and the full walk only).
    pub file_index_watch: Option<bool>,
    /// How long an enrolment token is kept after it ran out, used or not, before it is
    /// dropped (`IDN_TOKENS_KEPT_DAYS`, default [`TOKENS_KEPT_DAYS`]).
    pub tokens_kept: Duration,
    /// The most items one machine has in the inbox, waiting for the application's side
    /// (`IDN_INBOX_MAX_ITEMS`, default [`INBOX_MAX_ITEMS`]). Past it (or past
    /// [`inbox_max_bytes`](Self::inbox_max_bytes)) the machine's oldest items leave the
    /// inbox as dead letters (`inbox_full`, the item not kept), so a stopped application
    /// or a hold of 0 can't fill the disk.
    pub inbox_max_items: u64,
    /// The most bytes one machine has in the inbox (`IDN_INBOX_MAX_MB`, default
    /// [`INBOX_MAX_MB`] MiB); as [`inbox_max_items`](Self::inbox_max_items).
    pub inbox_max_bytes: u64,
    /// The most dead letters kept for one machine (`IDN_DEAD_MAX_PER_MACHINE`, default
    /// [`DEAD_MAX_PER_MACHINE`]): past it its oldest are dropped, so the dead letters a
    /// full inbox makes can't fill the disk instead.
    pub dead_max_per_machine: u64,
    /// How long a dead letter is kept after it was last refused (`IDN_DEAD_MAX_DAYS`,
    /// default [`DEAD_MAX_DAYS`] days); older ones are dropped.
    pub dead_max_age: Duration,
    /// Machine links open at once from one remote address (`IDN_LINK_PER_ADDRESS`,
    /// default [`LINKS_PER_ADDRESS`]; 0: no limit), an IPv6 address counted with its
    /// block ([`link_ipv6_block`](Self::link_ipv6_block)). Loopback isn't limited; one
    /// more is closed and logged (once a minute per address or block).
    pub links_per_address: usize,
    /// The prefix length IPv6 addresses are counted by for
    /// [`links_per_address`](Self::links_per_address) (`IDN_LINK_IPV6_BLOCK`, default 64,
    /// 32 to 128; 128: each address alone). IPv4 addresses are counted alone.
    pub link_ipv6_block: u8,
    /// How often each machine link's figures are sampled (idn-link.md §L.4.9): the Site
    /// Manager's ping (the round trip) and the link's own counters (traffic and loss each
    /// way) (`IDN_LINK_SAMPLE_S`, default 10 s, 2 to 300).
    pub link_sample: Duration,
    /// The most bytes one way of a link test sends (`IDN_LINK_TEST_MB`, default
    /// [`bandwidth::TEST_MB_DEFAULT`] MiB, 1 to 1024).
    pub link_test_bytes: u64,
    /// The longest one way of a link test sends (`IDN_LINK_TEST_MS`, default
    /// [`bandwidth::TEST_MS_DEFAULT`] ms, 200 to 30000).
    pub link_test_time: Duration,
    /// A link test is refused while the link carried more than this either way in its
    /// last sample, kbit/s (`IDN_LINK_TEST_BUSY_KBPS`, default
    /// [`bandwidth::TEST_BUSY_KBPS_DEFAULT`]; 0: never refused for it).
    pub link_test_busy_kbps: u64,
}

/// Days an enrolment token is kept after it ran out by default.
pub const TOKENS_KEPT_DAYS: u64 = 30;

/// Items one machine may have in the inbox by default ([`Config::inbox_max_items`]).
pub const INBOX_MAX_ITEMS: u64 = 100_000;

/// MiB one machine may have in the inbox by default ([`Config::inbox_max_bytes`]).
pub const INBOX_MAX_MB: u64 = 512;

/// Dead letters kept for one machine by default ([`Config::dead_max_per_machine`]).
pub const DEAD_MAX_PER_MACHINE: u64 = 1_000;

/// Days a dead letter is kept after it was last refused by default
/// ([`Config::dead_max_age`]).
pub const DEAD_MAX_DAYS: u64 = 30;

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
            cloudflared: None,
            http: None,
            discovery: None,
            downlink_retry: DOWNLINK_RETRY,
            downlink_tries: DOWNLINK_TRIES,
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
            file_index_still: files::STILL_FOR,
            file_index_rewalk: files::REWALK,
            file_index_names: files::MAX_NAMES,
            file_index_changed: files::MAX_TOUCHED,
            file_index_watch: None,
            tokens_kept: Duration::from_secs(TOKENS_KEPT_DAYS * 24 * 3600),
            inbox_max_items: INBOX_MAX_ITEMS,
            inbox_max_bytes: INBOX_MAX_MB << 20,
            dead_max_per_machine: DEAD_MAX_PER_MACHINE,
            dead_max_age: Duration::from_secs(DEAD_MAX_DAYS * 24 * 3600),
            links_per_address: LINKS_PER_ADDRESS,
            link_ipv6_block: per_address::IPV6_BLOCK,
            link_sample: bandwidth::SAMPLE_DEFAULT,
            link_test_bytes: bandwidth::TEST_MB_DEFAULT << 20,
            link_test_time: Duration::from_millis(bandwidth::TEST_MS_DEFAULT),
            link_test_busy_kbps: bandwidth::TEST_BUSY_KBPS_DEFAULT,
        }
    }
}

impl Config {
    /// The link's settings from the environment: `IDN_QUIC_PUBLIC` (the forwarded
    /// `host:port`), `IDN_STUN` (STUN servers, comma separated; `off`: none),
    /// `IDN_DOWNLINK_RETRY_S` (seconds before a message nothing took goes down again),
    /// `IDN_DOWNLINK_TRIES` (tries of an item sent down before it is a dead letter),
    /// `IDN_TOKENS_KEPT_DAYS` (days a token is kept after it ran out),
    /// `IDN_INBOX_MAX_ITEMS` and `IDN_INBOX_MAX_MB` (one machine's most in the inbox),
    /// `IDN_DEAD_MAX_PER_MACHINE` and `IDN_DEAD_MAX_DAYS` (the dead letters kept),
    /// `IDN_LINK_PER_ADDRESS` (machine links at once from one address) and
    /// `IDN_LINK_IPV6_BLOCK` (the prefix length an IPv6 address is counted by for it),
    /// the link's figures and test (idn-link.md §L.4.9): `IDN_LINK_SAMPLE_S`,
    /// `IDN_LINK_TEST_MB`, `IDN_LINK_TEST_MS` and `IDN_LINK_TEST_BUSY_KBPS`,
    /// `IDN_TOKENS_PER_USER` (one user's most login tokens in the record, 10 to 10000),
    /// `IDN_PORTMAP` (`on`: ask the router to forward the QUIC port),
    /// `IDN_PORTMAP_GATEWAY` (the router's IPv4 address, when the default route's isn't it
    /// or can't be found) and `IDN_SNAPSHOT_DIR` (the folders snapshots may be written
    /// into, comma separated); live streams' (idn-link.md §L.9.3): `IDN_LINK_SERVICES` (the
    /// site's services, [`parse_services`]), `IDN_LINK_STREAMS` (streams per link) and
    /// `IDN_STREAM_IDLE_S` (seconds before an idle stream ends); large files'
    /// (idn-link.md §L.9.2): `IDN_FILE_MAX_GB`, `IDN_FILES_MAX_GB`, `IDN_FILE_RATE` (bytes
    /// per second; `off`: none) and `IDN_FILE_FETCHES`; the file store's index:
    /// `IDN_FILE_INDEX_STILL_MS` (100 to 60000), `IDN_FILE_INDEX_REWALK_S` (5 to 86400),
    /// `IDN_FILE_INDEX_NAMES` (100 to 5000000), `IDN_FILE_INDEX_CHANGED` (16 to 1000000) and
    /// `IDN_FILE_INDEX_WATCH` (`auto`, `on`, `off`); the DDNS updater's `IDN_DDNS…`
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
        if let Some(v) = idn_common::switches::value("IDN_TOKENS_KEPT_DAYS") {
            self.tokens_kept = match v.trim().parse::<u64>() {
                Ok(n) if n <= 3650 => Duration::from_secs(n * 24 * 3600),
                _ => {
                    return Err(idn_common::err::invalid_input(format!(
                        "IDN_TOKENS_KEPT_DAYS: {v}: a number of days, 0 to 3650"
                    )));
                }
            };
        }
        if let Some(v) = idn_common::switches::value("IDN_INBOX_MAX_ITEMS") {
            self.inbox_max_items = match v.trim().parse::<u64>() {
                Ok(n) if n >= 1 => n,
                _ => {
                    return Err(idn_common::err::invalid_input(format!(
                        "IDN_INBOX_MAX_ITEMS: {v}: a number of items, at least 1"
                    )));
                }
            };
        }
        if let Some(v) = idn_common::switches::value("IDN_INBOX_MAX_MB") {
            self.inbox_max_bytes = match v.trim().parse::<u64>() {
                Ok(n) if (1..=(1 << 30)).contains(&n) => n << 20,
                _ => {
                    return Err(idn_common::err::invalid_input(format!(
                        "IDN_INBOX_MAX_MB: {v}: a number of MiB, at least 1"
                    )));
                }
            };
        }
        if let Some(v) = idn_common::switches::value("IDN_DEAD_MAX_PER_MACHINE") {
            self.dead_max_per_machine = match v.trim().parse::<u64>() {
                Ok(n) if n >= 1 => n,
                _ => {
                    return Err(idn_common::err::invalid_input(format!(
                        "IDN_DEAD_MAX_PER_MACHINE: {v}: a number of dead letters, at least 1"
                    )));
                }
            };
        }
        if let Some(v) = idn_common::switches::value("IDN_DEAD_MAX_DAYS") {
            self.dead_max_age = match v.trim().parse::<u64>() {
                Ok(n) if (1..=3650).contains(&n) => Duration::from_secs(n * 24 * 3600),
                _ => {
                    return Err(idn_common::err::invalid_input(format!(
                        "IDN_DEAD_MAX_DAYS: {v}: a number of days, 1 to 3650"
                    )));
                }
            };
        }
        if let Some(v) = idn_common::switches::value("IDN_LINK_PER_ADDRESS") {
            self.links_per_address = match v.trim().parse::<usize>() {
                Ok(n) => n,
                _ => {
                    return Err(idn_common::err::invalid_input(format!(
                        "IDN_LINK_PER_ADDRESS: {v}: a number of links (0: no limit)"
                    )));
                }
            };
        }
        if let Some(v) = idn_common::switches::value("IDN_LINK_IPV6_BLOCK") {
            self.link_ipv6_block = per_address::parse_ipv6_block(&v)?;
        }
        if let Some(v) = idn_common::switches::value("IDN_LINK_SAMPLE_S") {
            self.link_sample = match v.trim().parse::<u64>() {
                Ok(n) if (2..=300).contains(&n) => Duration::from_secs(n),
                _ => {
                    return Err(idn_common::err::invalid_input(format!(
                        "IDN_LINK_SAMPLE_S: {v}: a number of seconds, 2 to 300"
                    )));
                }
            };
        }
        if let Some(v) = idn_common::switches::value("IDN_LINK_TEST_MB") {
            self.link_test_bytes = match v.trim().parse::<u64>() {
                Ok(n) if (1..=1024).contains(&n) => n << 20,
                _ => {
                    return Err(idn_common::err::invalid_input(format!(
                        "IDN_LINK_TEST_MB: {v}: a number of MiB, 1 to 1024"
                    )));
                }
            };
        }
        if let Some(v) = idn_common::switches::value("IDN_LINK_TEST_MS") {
            self.link_test_time = match v.trim().parse::<u64>() {
                Ok(n) if (200..=30_000).contains(&n) => Duration::from_millis(n),
                _ => {
                    return Err(idn_common::err::invalid_input(format!(
                        "IDN_LINK_TEST_MS: {v}: a number of ms, 200 to 30000"
                    )));
                }
            };
        }
        if let Some(v) = idn_common::switches::value("IDN_LINK_TEST_BUSY_KBPS") {
            self.link_test_busy_kbps = match v.trim().parse::<u64>() {
                Ok(n) => n,
                _ => {
                    return Err(idn_common::err::invalid_input(format!(
                        "IDN_LINK_TEST_BUSY_KBPS: {v}: a number of kbit/s (0: never refused for it)"
                    )));
                }
            };
        }
        // (Read where a token is recorded; refused here when out of range.)
        crate::tokens::per_user_from_env()?;
        if let Some(v) = idn_common::switches::value("IDN_DOWNLINK_TRIES") {
            self.downlink_tries = match v.trim().parse::<u32>() {
                Ok(n) if n >= 1 => n,
                _ => {
                    return Err(idn_common::err::invalid_input(format!(
                        "IDN_DOWNLINK_TRIES: {v}: a number of tries, at least 1"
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

pub use bandwidth::{Bandwidth, LinkNeed, LinkNeedChange, LinkTest, TestRefused};
pub use downlink::WaitingDown;
pub use files::FileRefused;
pub use idn_link::punch::LinkTimings;
pub use remote_access::{
    DdnsAccess, Reached, RemoteAccess, Services, SiteMediaReach, TunnelAccess,
};
pub use sidecar::SidecarOptions;
pub use site_media::SiteMedia;
pub use streams::{
    Handler as StreamHandler, Incoming as StreamIncoming, Service, Target, parse_services,
    tags_allow,
};
pub(crate) use users_audit::TableAudit;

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
    /// Minted so that the machine joins as waiting ([`SiteManager::mint_token_waiting`]):
    /// its join is a request an administrator admits or refuses, and until then it holds
    /// no certificate and is sent nothing.
    #[serde(default)]
    pub waiting: bool,
    /// The request of the machine that used a waiting token.
    #[serde(default)]
    pub asked: Option<Asked>,
}

/// A machine's request to join, made with a waiting token.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Asked {
    /// The name it asked under (the token's, when the token gives one).
    pub name: String,
    pub asked_ms: i64,
    /// Admitted (true) or refused; `None`: waiting.
    pub decision: Option<bool>,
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
    /// The link's round trip (ms): the Site Manager's own ping, every
    /// [`Config::link_sample`] (10 s), either transport; none until the first answer.
    pub rtt_ms: Option<f64>,
    /// The link's traffic and loss each way, whether it counts as slow, and its last link
    /// test (idn-link.md §L.4.9).
    pub bandwidth: Bandwidth,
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
    /// The link's own settings as kept in the site's store ([`SavedSettings`]): read here,
    /// changed only by [`SiteManager::update_settings`], which keeps this copy in step with
    /// the store.
    link_settings: Mutex<SavedSettings>,
    /// The release last offered to each machine over the link, as kept in the store's
    /// `update_offers` (§SM.9.3): a piece's check reads this copy; changed together with
    /// the store, under this lock.
    update_offers: Mutex<BTreeMap<String, updates::Offer>>,
    /// The site's users and roles (§SM.3.1), shared with the rest of the Site Manager.
    users: Arc<crate::users::Users>,
    /// The audit's lines on their way into the store, committed by a thread of their own
    audit_writer: users_audit::AuditWriter,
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
    /// What each machine is owed of its settings, by fingerprint (§SM.5.3, a lab check):
    /// kept until a way takes them, tried again meanwhile.
    settings_owed: Mutex<HashMap<String, machine_modules::Owed>>,
    /// Held while a machine's settings are delivered, by fingerprint: one delivery a
    /// machine at a time, so an older one never arrives after a newer.
    settings_one: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    /// [`SiteManager::link_sides`] as last built, and when: the machine list asks for it
    /// several times a second while a panel waits for changes.
    sides: Mutex<Option<(std::time::Instant, crate::machines::LinkSides)>>,
    events: broadcast::Sender<Event>,
    broker: Broker,
    /// The site's one event log (`crate::journal`).
    journal: crate::journal::Journal,
    /// The site's one update manager (`crate::updates`); this link is its link way.
    updates: Arc<crate::updates::Updates>,
    /// Told when a held command is let go (answered, expired, cancelled): each one waiting
    /// for its machine looks at whether it is still held.
    commands_let_go: tokio::sync::Notify,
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
    /// Tries so far of each item sent down that wasn't taken, by its key in [`OUTBOUND`]
    /// (gone when it is taken, dropped or a dead letter).
    down_tries: Mutex<HashMap<Vec<u8>, u32>>,
    /// When the dead letters were last pruned past their limits (at most once a minute).
    dead_pruned: Mutex<Option<std::time::Instant>>,
    /// Running remote-support screen sessions (idn-site-manager.md §SM.10.3), by session id.
    screens: Mutex<HashMap<String, Arc<ScreenSession>>>,
    /// Days a message no application has taken is held (idn-site-manager.md §SM.6.3); 0: until one takes it.
    hold_days: std::sync::atomic::AtomicU32,
    /// Its life, whatever its mode: stopping, the journal's channel.
    life: Life,
    /// Machine links open now per remote address, and their limit
    /// ([`Config::links_per_address`]).
    per_address: per_address::PerAddress,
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

/// What every Site Manager keeps for its life, whatever its mode (they were the sidecar's
/// state).
struct Life {
    /// Stopping: no new links, no new stream.
    stopping: std::sync::atomic::AtomicBool,
    /// Events for the journal ([`SiteManager::emit`]), on a channel of their own: the
    /// broadcast they share with every stored item overflowed with one large batch (a
    /// `Stored` per item), and joins, revocations and links were lost from the journal.
    journal_tx: tokio::sync::mpsc::UnboundedSender<Event>,
    /// Its other end, taken by the journal's task at the start.
    journal_rx: Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<Event>>>,
    /// Events sent to the journal's task and not yet written: a stop waits for none to be
    /// left before it ends the task (they were lost).
    journal_queued: std::sync::atomic::AtomicUsize,
    /// Machine links online whose end (the machine's `Offline`) hasn't run yet: a stop
    /// waits for them too.
    links_running: std::sync::atomic::AtomicUsize,
}

impl Life {
    fn new() -> Life {
        let (journal_tx, journal_rx) = tokio::sync::mpsc::unbounded_channel();
        Life {
            stopping: std::sync::atomic::AtomicBool::new(false),
            journal_tx,
            journal_rx: Mutex::new(Some(journal_rx)),
            journal_queued: std::sync::atomic::AtomicUsize::new(0),
            links_running: std::sync::atomic::AtomicUsize::new(0),
        }
    }
}

/// A machine link counted in [`Life::links_running`] from when it is online until its
/// task ends (its `Offline` said).
struct LinkRunning<'a>(&'a std::sync::atomic::AtomicUsize);

impl<'a> LinkRunning<'a> {
    fn new(n: &'a std::sync::atomic::AtomicUsize) -> LinkRunning<'a> {
        n.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        LinkRunning(n)
    }
}

impl Drop for LinkRunning<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// The hold when nothing is set: 7 days.
pub const HOLD_DAYS: u32 = 7;

/// The link's own settings, set through the API: a row of the site's store
/// ([`crate::site_state::SITE_STATE`], [`SETTINGS_ROW`]; the file `settings.json` on the
/// volume until 2026-12-09). (Not the site's settings store,
/// [`crate::site_settings::SiteSettings`]: named apart.)
#[derive(Debug, Clone, Serialize, Deserialize)]
struct SavedSettings {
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
    /// What the site needs of a machine's link (idn-link.md §L.4.9); `None`: the defaults.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    link_need: Option<LinkNeed>,
}

fn default_hold() -> u32 {
    HOLD_DAYS
}

impl Default for SavedSettings {
    /// Nothing saved: the hold's default, everything else as the start settings say.
    fn default() -> SavedSettings {
        SavedSettings {
            hold_days: HOLD_DAYS,
            quic_public: None,
            stun: None,
            portmap: None,
            site_media: None,
            remote: None,
            link_need: None,
        }
    }
}

/// The link's settings' row in the site's store: the name their file had.
const SETTINGS_ROW: &str = "settings.json";

/// The saved settings, from the site's store `store`; the defaults when there are none.
/// The file a Site Manager from before kept in the volume `dir` is moved in first. Its
/// old rule kept: a damaged file (or row) is set aside (`settings.json.bad-…`) and
/// logged, not read as none and then saved over. Read once, at the start: from then on
/// the Site Manager's copy ([`SiteManager::saved_settings`]).
fn load_settings(store: &Store, dir: &std::path::Path) -> io::Result<SavedSettings> {
    crate::site_state::move_file(
        store,
        dir,
        SETTINGS_ROW,
        crate::site_state::Damaged::SetAside,
        |b| {
            serde_json::from_slice::<SavedSettings>(b)
                .map(drop)
                .map_err(|e| e.to_string())
        },
    )?;
    Ok(crate::site_state::load(store, dir, SETTINGS_ROW)?.unwrap_or_default())
}

/// Who may do what (idn-site-manager.md §SM.10.1): the API key is an administrator; Voice's sign-ins have
/// their users' roles. Shared with the media Site Manager.
pub use idn_web::Role;

pub mod bandwidth;
mod broker_side;
pub(crate) mod compat;
pub(crate) use compat::compat_json;
pub(crate) use updates::release_part_path;
mod dead_letters;
mod downlink;
mod enrol;
mod files;
mod files_watch;
mod library;
mod machine_links;
mod machine_modules;
mod per_address;
pub use per_address::LINKS_PER_ADDRESS;
mod remote_access;
mod screens;
pub mod sidecar;
mod site_media;
mod streams;
mod updates;
mod users_audit;

/// What a browser needs to watch a session (idn-site-manager.md §SM.10.3): a receiver for the frames, the
/// latest keyframe relayed (whether one came: a browser isn't sent it, it starts at the
/// next one on the live stream), whether control is allowed, and the machine.
pub type ScreenWatch = (
    broadcast::Receiver<Arc<Vec<u8>>>,
    Option<Arc<Vec<u8>>>,
    bool,
    String,
);

/// A running screen session: the pictures fan out to the browsers watching it (a browser
/// that joins starts at the next keyframe), and the latest keyframe is kept.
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

/// A [`SiteManager::start`] under way: dropped while it holds the Site Manager (a step
/// failed, the QUIC port taken), the tasks begun are ended, so nothing keeps a Site
/// Manager that never started running (its store, broker, DDNS and
/// tunnel ran on, and a retry found the store held open).
struct StartGuard(Option<SiteManager>);

impl Drop for StartGuard {
    fn drop(&mut self) {
        if let Some(sm) = self.0.take() {
            sm.end_tasks();
        }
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
                let mut backend =
                    Backend::from_env(&cfg.data_dir.join("site.redb"))?.program("idn-site-manager");
                if let Some(schema) = &cfg.store_schema {
                    backend = backend.with_schema(schema)?;
                }
                let store = Store::open(&backend)?;
                store.files_start(&cfg.data_dir)?;
                (store, backend, true)
            }
        };
        // A `site.redb` moved into Postgres by whoever opened the store: the Site Manager
        // this is part of did it (and said why not, when not) before its site authority
        // (`crate::host`); done here again, its "not moved" line came twice (a lab round).
        if opened_here {
            sidecar::move_redb_into(&store, &cfg.data_dir)?;
        }
        store.write(|w| {
            w.create_table(TOKENS)?;
            w.create_table(MACHINES)?;
            w.create_table(LAN_TAGS)?;
            w.create_table(SEEN)?;
            w.create_table(INBOX)?;
            w.create_table(COUNTS)?;
            w.create_table(OUTBOUND)?;
            w.create_table(AUDIT)?;
            w.create_table(COMMANDS)?;
            w.create_table(DEAD)?;
            w.create_table(RECENT)?;
            w.create_table(RECENT_IDS)?;
            w.create_table(INBOX_TAGS)?;
            w.create_table(INBOX_BY)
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
            None => {
                let dir = cfg.data_dir.join("authority");
                std::fs::create_dir_all(&dir)?;
                // Its lists in the store too.
                let lists = crate::site_lists::SiteLists::open(&store, &dir)?;
                Authority::open_with_stores(
                    AuthorityConfig {
                        state_dir: dir,
                        passphrase: None,
                    },
                    Arc::new(settings.clone()),
                    lists,
                )?
            }
        };
        // The site password changed while it was stopped (the `admin-password` command, a
        // file put in place): the administrator's tokens withdrawn now, as after any change
        // (§SM.3.5). (The Site Manager this is part of did so already.)
        if cfg.authority.is_none() {
            let say = |line: String| idn_open_protocol::log::log(&format!("site manager: {line}"));
            // (With the state in Postgres, a reset's note put in the folder first.)
            crate::host::take_password_note(&store, &cfg.data_dir, &say);
            crate::host::follow_password(&authority, &cfg.data_dir, &store, &say);
            // A restore (`restore`, `restore-snapshot`) that didn't keep the backup's login
            // tokens: every person's withdrawn now, before anything is served (§SM.8), as
            // `host::start` does (a sidecar or tenant never did).
            crate::tokens::switch_off_logins_at_start(&authority, &cfg.data_dir, &say);
            // Login tokens chosen at the command line (`revoke-token`; in the folder while
            // it was stopped, or notes in a Postgres store): revoked now, before anything
            // is served (§SM.3.5).
            crate::tokens::revoke_pending_at_start(&authority, &cfg.data_dir, &store, &say);
        }
        // The link's own state in the store: its settings, the
        // releases offered over it, the DDNS updater's last address; the files a Site
        // Manager from before kept for them moved in once.
        let saved = load_settings(&store, &cfg.data_dir)?;
        let offers = updates::load_offers(&store, &cfg.data_dir)?;
        crate::link::ddns::move_state_in(&store, &cfg.data_dir)?;
        // A site CA made at this start, sent at once (and the files just moved in gone
        // from the store's copy of the folder).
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
            None => crate::updates::Updates::new(&cfg.data_dir, authority.clone(), store.clone()),
        };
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
        let audit_writer = users_audit::AuditWriter::new(users.audit_file());
        let sm = SiteManager(Arc::new(Shared {
            cfg: cfg.clone(),
            authority,
            tls,
            store,
            backend,
            settings,
            link_settings: Mutex::new(saved.clone()),
            update_offers: Mutex::new(offers),
            users,
            audit_writer,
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
            settings_owed: Mutex::new(HashMap::new()),
            settings_one: Mutex::new(HashMap::new()),
            sides: Mutex::new(None),
            events,
            broker,
            journal,
            updates,
            commands_let_go: tokio::sync::Notify::new(),
            answers: Mutex::new(HashMap::new()),
            rescan: tokio::sync::Notify::new(),
            store_waiting: Mutex::new(Vec::new()),
            store_committing: Mutex::new(()),
            downlink: Mutex::new(HashMap::new()),
            down_tries: Mutex::new(HashMap::new()),
            dead_pruned: Mutex::new(None),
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
            life: Life::new(),
            per_address: per_address::PerAddress::new(cfg.links_per_address, cfg.link_ipv6_block),
            sidecar: sidecar::State::new(),
        }));
        // From here on a failed step ends what the start began (its tasks hold it, and
        // with it the store, the broker, DDNS and the tunnel); let go once started.
        let mut started = StartGuard(Some(sm.clone()));
        // The site's one audit is the store's from now on (§SM.3.3).
        sm.audit_into_store();
        // The link's way for updates, and the update manager's audit the link's (its
        // machine field).
        sm.0.updates
            .set_link(Arc::new(updates::LinkWay(sm.downgrade())));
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
        // Settings for a Node on the link alone (its name, the site's values) go there.
        sm.0.authority.set_node_link(Some(sm.node_link()));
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
        // Settings a machine didn't take, sent again while it is reached either way.
        sm.keep_task(tokio::spawn(sm.clone().retry_settings()));
        sm.keep_task(tokio::spawn(sm.clone().announce()));
        // Its names kept on its public address, and its tunnel with the address through it
        // given to machines (§SM.17): as set through the API, else the start settings.
        let (ddns, tunnel) = sm.remote_at_start();
        sm.run_ddns(ddns);
        sm.run_tunnel(tunnel);
        if let Some(addr) = cfg.quic {
            let door = Arc::new(idn_nat::door::Door::bind(addr, transport::door_limits())?);
            let (creds, ca) = (sm.0.authority.server_creds(), sm.0.authority.ca_der());
            let q = Arc::new(transport::QuicServer::on_door(door.clone(), creds, ca));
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
        // Old item ids and tokens long run out forgotten every hour (off the runtime's
        // workers: each is a commit).
        let me = sm.clone();
        sm.keep_task(tokio::spawn(async move {
            loop {
                let m2 = me.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = m2.prune_seen();
                    let _ = m2.prune_tokens();
                    // (And dead letters past their age, should none be made meanwhile.)
                    if m2.dead_prune_due() {
                        m2.dead_prune_logged();
                    }
                })
                .await;
                tokio::time::sleep(Duration::from_secs(3600)).await;
            }
        }));
        // A link-only Site Manager (a sidecar, a tenant) has no panel to follow what the
        // command line leaves while it runs (`admin-password`; `revoke-token` with the state
        // in Postgres): looked at every 5 s, as at its start, off the runtime's workers (a
        // file read and a look for another; in Postgres one query of the notes). Bug run
        // 2026-12b B2. (The Site Manager this is part of looks itself.)
        if cfg.authority.is_none() {
            let me = sm.clone();
            sm.keep_task(tokio::spawn(async move {
                let mut follow = crate::host::CommandLineFollow::default();
                loop {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    let m2 = me.clone();
                    follow = tokio::task::spawn_blocking(move || {
                        follow.look(&m2.0.authority, &m2.0.cfg.data_dir, &m2.0.store);
                        follow
                    })
                    .await
                    .unwrap_or_default();
                }
            }));
        }
        started.0 = None;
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

    /// Whether [`shutdown`](Self::shutdown) has begun.
    pub fn stopping(&self) -> bool {
        self.0
            .life
            .stopping
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// An event for the application's side, and into the journal (and so onto
    /// `idn/site/events`) through a channel of its own (never lost to a flood of stored
    /// items). `Stored` goes to the broadcast only: the inbox itself is the stream's
    /// cursor.
    pub(crate) fn emit(&self, e: Event) {
        if !matches!(e, Event::Stored(_)) {
            // (Counted before it is sent: the journal's task counts it off once written.)
            let queued = &self.0.life.journal_queued;
            queued.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if self.0.life.journal_tx.send(e.clone()).is_err() {
                queued.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
        let _ = self.0.events.send(e);
    }

    /// The volume.
    pub fn data_dir(&self) -> &std::path::Path {
        &self.0.cfg.data_dir
    }

    /// Sends what changed in the state folder's files to the store (on Postgres; nothing
    /// on redb), right after the Site Manager's own writes there: an enrolment, a revoke,
    /// the site password, a kept release. A failure is logged;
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

    /// Sets the hold (at most 10 years), kept in the site's store.
    pub fn set_hold_days(&self, days: u32) -> io::Result<()> {
        if days > 3650 {
            return Err(idn_common::err::invalid_input(
                "the hold is 0 (until taken) to 3650 days",
            ));
        }
        self.update_settings(|s| s.hold_days = days)?;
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
            self.0
                .rt
                .spawn(async move { me.push_site_settings().await });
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

    /// The site's one store (its tables: the record of login tokens issued among them).
    pub(crate) fn site_store(&self) -> &Store {
        &self.0.store
    }

    /// Events as they happen.
    pub fn events(&self) -> broadcast::Receiver<Event> {
        self.0.events.subscribe()
    }

    /// The MQTT broker (idn-site-manager.md §SM.6).
    pub fn broker(&self) -> &Broker {
        &self.0.broker
    }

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

#[cfg(test)]
mod tests {
    use super::*;

    /// The link's settings live in the site's store: the
    /// `settings.json` a Site Manager from before kept is moved in once and removed, a
    /// change lands in the store, the next start reads it back; a damaged file is set
    /// aside and the defaults taken, as before.
    #[test]
    fn the_link_settings_move_into_the_store() {
        let dir = idn_common::testing::TempDir::new("idn-sm-link-settings");
        std::fs::write(
            dir.join(SETTINGS_ROW),
            br#"{"hold_days": 3, "stun": ["stun.example.org:3478"]}"#,
        )
        .unwrap();
        let open = || Store::open_redb(&dir.join("site.redb")).unwrap();
        {
            let store = open();
            let s = load_settings(&store, &dir).unwrap();
            assert_eq!(s.hold_days, 3);
            assert_eq!(
                s.stun.as_deref(),
                Some(&["stun.example.org:3478".to_owned()][..])
            );
            assert!(!dir.join(SETTINGS_ROW).exists(), "moved, the file gone");
            // A change as `update_settings` keeps it.
            let mut s = s;
            s.hold_days = 5;
            s.portmap = Some(true);
            crate::site_state::save(&store, SETTINGS_ROW, &s).unwrap();
        }
        let store = open();
        let s = load_settings(&store, &dir).unwrap();
        assert_eq!(
            (s.hold_days, s.portmap),
            (5, Some(true)),
            "read back after a restart"
        );
        assert!(!dir.join(SETTINGS_ROW).exists(), "never a file again");
        drop(store);
        // A damaged file where the store has none: set aside, the defaults.
        let other = idn_common::testing::TempDir::new("idn-sm-link-settings-bad");
        std::fs::write(other.join(SETTINGS_ROW), b"{not json").unwrap();
        let store = Store::open_redb(&other.join("site.redb")).unwrap();
        let s = load_settings(&store, &other).unwrap();
        assert_eq!(s.hold_days, HOLD_DAYS);
        assert!(!other.join(SETTINGS_ROW).exists(), "set aside");
    }

    /// The releases offered over the link live in the site's store, one row a machine:
    /// the `update-offers.json` a Site Manager from before kept is moved in once and
    /// removed, and the next start reads them back.
    #[test]
    fn the_update_offers_move_into_the_store() {
        let dir = idn_common::testing::TempDir::new("idn-sm-update-offers");
        let until = wire::now_ms() + 3_600_000;
        std::fs::write(
            dir.join("update-offers.json"),
            serde_json::to_vec(&serde_json::json!({
                "aa": {"product": "example-player", "version": "2.0.0", "until_ms": until},
                "bb": {"product": "example-player", "version": "1.9.0", "until_ms": until},
            }))
            .unwrap(),
        )
        .unwrap();
        let open = || Store::open_redb(&dir.join("site.redb")).unwrap();
        {
            let store = open();
            let offers = updates::load_offers(&store, &dir).unwrap();
            assert_eq!(offers.len(), 2);
            assert!(
                !dir.join("update-offers.json").exists(),
                "moved, the file gone"
            );
            // A change as `set_offer` makes it: one machine's offer taken out.
            store
                .write(|w| w.remove(crate::site_state::UPDATE_OFFERS, "bb").map(drop))
                .unwrap();
        }
        let store = open();
        let offers = updates::load_offers(&store, &dir).unwrap();
        assert_eq!(
            offers.keys().collect::<Vec<_>>(),
            ["aa"],
            "read back after a restart"
        );
    }

    /// A start that fails after its tasks began (its QUIC port taken) ends them: nothing
    /// holds the Site Manager that never started, and its store is let go (
    /// the tasks held it, and its store, for ever).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_start_lets_go_of_what_it_began() {
        let d = idn_common::testing::TempDir::new("idn-sm-start-fails");
        let taken = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let failed = SiteManager::start(Config {
            data_dir: d.path().to_owned(),
            quic: Some(taken.local_addr().unwrap()),
            mqtt: None,
            stun: Vec::new(),
            ..Default::default()
        })
        .await;
        assert!(failed.is_err(), "its QUIC port is taken");
        // (The tasks end as the runtime gets to them: soon, not at once.)
        let until = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            match Store::open_redb(&d.join("site.redb")) {
                Ok(_) => break,
                Err(e) => {
                    assert!(
                        std::time::Instant::now() < until,
                        "the store still held: {e}"
                    );
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
    }
}
