//! The Site Manager's settings ([`Config`]), their defaults and the environment.

use super::*;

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
    /// Where machines on the WebSocket may reach the QUIC port: `host:port` addresses (as
    /// the administrator forwarded it on the router, a VPN's), offered to them in this
    /// order over the link and tried in turn (idn-link.md §L.4.4); at most 8, each checked
    /// at the start. The site's saved setting, once set, takes their place.
    pub quic_public: Vec<String>,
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
    /// Where this Site Manager's store is kept, named by the program instead of the
    /// environment: an application's endpoint with a database of its own (each of several
    /// in one process its own database or schema). `None`: `IDN_STORE` decides.
    pub store_at: Option<Backend>,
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
    /// The name its log lines start with (`[name] …`), so that the lines of several Site
    /// Managers in one process (an application's endpoints) can be told apart; `None`:
    /// none.
    pub log_name: Option<String>,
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
            quic_public: Vec::new(),
            stun: idn_nat::stun::DEFAULT_SERVERS.map(str::to_owned).to_vec(),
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
            store_at: None,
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
            log_name: None,
        }
    }
}

impl Config {
    /// The link's settings from the environment: `IDN_QUIC_PUBLIC` (the public
    /// `host:port` addresses, comma separated, in the order machines try them), `IDN_STUN` (STUN servers, comma separated; `off`: none),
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
            self.quic_public = quic_public_list(&p).map_err(|e| {
                idn_common::err::invalid_input(format!(
                    "IDN_QUIC_PUBLIC: {e} (host:port addresses, comma separated)"
                ))
            })?;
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

/// Public QUIC `host:port` addresses from a comma-separated text, in order, checked
/// ([`idn_nat::punch::public_list`]); the error names the entry refused.
pub(super) fn quic_public_list(v: &str) -> Result<Vec<String>, String> {
    idn_nat::punch::public_list(&v.split(',').collect::<Vec<_>>())
}

/// STUN servers from a comma-separated text.
pub(super) fn stun_list(v: &str) -> Vec<String> {
    v.split(',')
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect()
}
