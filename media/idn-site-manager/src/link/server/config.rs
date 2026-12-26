//! The Site Manager's settings ([`Config`]), their defaults and the environment.

use super::*;

/// Settings for [`SiteManager::start`]: the folder, the door, and a group for each part
/// (each with its defaults, so `Config { data_dir, door, ..Default::default() }` is a
/// whole one). Every range is checked by [`Config::check`], at every start.
#[derive(Debug, Clone, Default)]
pub struct Config {
    /// The volume: CA, devices, tokens, machines, the inbox.
    pub data_dir: PathBuf,
    /// The name its log lines start with (`[name] …`), so that the lines of several Site
    /// Managers in one process (an application's endpoints) can be told apart; `None`:
    /// none.
    pub log_name: Option<String>,
    /// The endpoint of this machine's IDN Node for the site media gateway it runs (its
    /// `IDN_NODE`), when it isn't where programs look by themselves: a Node in the same
    /// program, on an endpoint of its own. `None`: as this program's environment says.
    pub node: Option<String>,
    /// The door: UDP for QUIC links ([`Door::None`]: WebSocket only).
    pub door: Door,
    /// What else it listens on, and the addresses it gives out.
    pub listen: Listen,
    /// How machines off the site reach the door.
    pub off_site: OffSite,
    /// The machine links' timings and limits.
    pub link: LinkLimits,
    /// The inbox, the dead letters, what goes down and the tokens kept.
    pub inbox: InboxLimits,
    /// Large files over the link and the file store.
    pub files: FileLimits,
    /// Where its store is kept.
    pub store: StoreAt,
    /// Run as an application's own endpoint (idn-site-manager-sidecar.md): the inbox to the
    /// API's event stream instead of the MQTT broker; `None`: the usual Site Manager.
    pub endpoint: Option<SidecarOptions>,
    /// The folders snapshots may be written into (`POST /api/snapshot`,
    /// idn-site-manager-sidecar.md §SC.4.1), in every mode; empty: snapshots refused.
    pub snapshot_dirs: Vec<PathBuf>,
    /// Where Voice's recordings are kept: with the other state files in the store (the
    /// default), or in a storage location.
    pub voice_recordings: VoiceRecordings,
    /// The folders a storage location of kind `folder` may lie in when it is made or changed
    /// over an endpoint's HTTP API (`/api/storage`, [`Self::endpoint`]), and a certificate
    /// file (`ca`) one names; empty: no folder locations over it. Each a full path, best
    /// written by this program alone, and never one the state folder is in. The program's own
    /// calls ([`HostCall`](crate::link::http::HostCall), [`idn_storage::Storage`]) aren't held
    /// to it.
    pub storage_folders: Vec<PathBuf>,
    /// Whether a location of kind `rclone` (any rclone remote, as rclone writes one: this
    /// machine's files too) may be made over that API; off unless set.
    pub storage_raw_rclone: bool,
}

/// The door of a Site Manager: its UDP port for QUIC links.
#[derive(Debug, Clone, Default)]
pub enum Door {
    /// None: machines link over the WebSocket only.
    #[default]
    None,
    /// A UDP port of its own, at this address.
    Own(SocketAddr),
    /// A door several Site Managers in this process share: its machines send the site's
    /// name to reach it. Its public addresses, STUN and port mapping are the door's.
    Shared(Arc<SharedDoor>),
}

impl Door {
    /// The address of a door of its own.
    pub fn own(&self) -> Option<SocketAddr> {
        match self {
            Door::Own(a) => Some(*a),
            Door::None | Door::Shared(_) => None,
        }
    }

    /// The door several sites share, when it is one.
    pub fn shared(&self) -> Option<&Arc<SharedDoor>> {
        match self {
            Door::Shared(d) => Some(d),
            Door::None | Door::Own(_) => None,
        }
    }

    /// The address the door is on: the one set for a door of its own, the bound one of a
    /// shared door.
    pub fn addr(&self) -> Option<SocketAddr> {
        match self {
            Door::Own(a) => Some(*a),
            Door::Shared(d) => d.local_addr().ok(),
            Door::None => None,
        }
    }

    /// QUIC is on at all.
    pub fn is_some(&self) -> bool {
        !matches!(self, Door::None)
    }
}

/// What the Site Manager listens on besides the door, and the addresses it gives out
/// ([`Config::listen`]).
#[derive(Debug, Clone, Default)]
pub struct Listen {
    /// The addresses machines are given in tokens: `idn://host:29206`,
    /// `wss://host/idn/link` (or `ws://`, on a local network). Each checked at the start
    /// ([`idn_link::transport::check_url`]).
    pub public_urls: Vec<String>,
    /// TCP for MQTT clients (`None`: MQTT over the WebSocket at `/mqtt` only).
    pub mqtt: Option<SocketAddr>,
    /// Act on commands published to the broker (`idn/<machine>/cmd/…`, `res/…`, `nack/…`,
    /// `to/…`, idn-site-manager.md §SM.6); off unless set. Off, the broker still carries
    /// everything published: what an application wants done it asks for over the HTTP API.
    pub mqtt_commands: bool,
    /// The HTTP API's address as it finally is (a quick tunnel set through the API reaches
    /// it); `None`: `127.0.0.1:8080`.
    pub http: Option<SocketAddr>,
    /// The site's Discovery Server (loopback): a direct link is offered only towards a
    /// source registered there (idn-link.md §L.4.6); `None`: none offered.
    pub discovery: Option<SocketAddr>,
}

/// How machines off the site reach the door ([`Config::off_site`]): the start values,
/// which the site's saved remote access, once set through the API, takes the place of.
#[derive(Debug, Clone)]
pub struct OffSite {
    /// Where machines on the WebSocket may reach the QUIC port: `host:port` addresses (as
    /// the administrator forwarded it on the router, a VPN's), offered to them in this
    /// order over the link and tried in turn (idn-link.md §L.4.4); at most 8, each checked
    /// at the start. The site's saved setting, once set, takes their place.
    pub quic_public: Vec<String>,
    /// STUN servers (`host:port`) asked for the QUIC socket's public address, for hole
    /// punching (idn-link.md §L.4.4); empty: no hole punching. The site's saved setting,
    /// once set, takes their place.
    pub stun: Vec<String>,
    /// Ask the router to forward the QUIC port (PCP, NAT-PMP, UPnP IGD) and offer what it
    /// maps as a forwarded address (idn-link.md §L.4.4); off unless set. The site's saved
    /// setting, once set, takes its place.
    pub portmap: bool,
    /// The router to ask by PCP and NAT-PMP; `None`: the default route's gateway (found on
    /// Linux only; elsewhere only UPnP IGD, which needs no address, is asked).
    pub portmap_gateway: Option<std::net::Ipv4Addr>,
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
}

impl Default for OffSite {
    fn default() -> OffSite {
        OffSite {
            quic_public: Vec::new(),
            stun: idn_nat::stun::DEFAULT_SERVERS.map(str::to_owned).to_vec(),
            portmap: false,
            portmap_gateway: None,
            ddns: None,
            tunnel: None,
            cloudflared: None,
        }
    }
}

/// The machine links' timings and limits ([`Config::link`]).
#[derive(Debug, Clone)]
pub struct LinkLimits {
    /// The link's timings, sent to each machine with the offer (idn-link.md §L.4.4).
    pub timings: LinkTimings,
    /// Machine links open at once from one remote address (`IDN_LINK_PER_ADDRESS`,
    /// default [`LINKS_PER_ADDRESS`]; 0: no limit), an IPv6 address counted with its
    /// block ([`ipv6_block`](Self::ipv6_block)). Loopback isn't limited; one
    /// more is closed and logged (once a minute per address or block).
    pub per_address: usize,
    /// The prefix length IPv6 addresses are counted by for
    /// [`per_address`](Self::per_address) (`IDN_LINK_IPV6_BLOCK`, default 64,
    /// 32 to 128; 128: each address alone). IPv4 addresses are counted alone.
    pub ipv6_block: u8,
    /// How often each machine link's figures are sampled (idn-link.md §L.4.9): the Site
    /// Manager's ping (the round trip) and the link's own counters (traffic and loss each
    /// way) (`IDN_LINK_SAMPLE_S`, default 10 s, 2 to 300).
    pub sample: Duration,
    /// The most one way of a link test sends, MiB (`IDN_LINK_TEST_MB`, default
    /// [`bandwidth::TEST_MB_DEFAULT`], 1 to 1024).
    pub test_mb: u64,
    /// The longest one way of a link test sends (`IDN_LINK_TEST_MS`, default
    /// [`bandwidth::TEST_MS_DEFAULT`] ms, 200 to 30000).
    pub test_time: Duration,
    /// A link test is refused while the link carried more than this either way in its
    /// last sample, kbit/s (`IDN_LINK_TEST_BUSY_KBPS`, default
    /// [`bandwidth::TEST_BUSY_KBPS_DEFAULT`]; 0: never refused for it).
    pub test_busy_kbps: u64,
    /// The site's services machines may open over the link (idn-link.md §L.9.3,
    /// `IDN_LINK_SERVICES`); none by default.
    pub services: Vec<Service>,
    /// Open streams per machine's link at most, both ways (`IDN_LINK_STREAMS`, 64).
    pub stream_max: usize,
    /// A stream with no bytes either way this long is ended (`IDN_STREAM_IDLE_S`, 1800 s).
    pub stream_idle: Duration,
}

impl Default for LinkLimits {
    fn default() -> LinkLimits {
        LinkLimits {
            timings: LinkTimings::default(),
            per_address: LINKS_PER_ADDRESS,
            ipv6_block: per_address::IPV6_BLOCK,
            sample: bandwidth::SAMPLE_DEFAULT,
            test_mb: bandwidth::TEST_MB_DEFAULT,
            test_time: Duration::from_millis(bandwidth::TEST_MS_DEFAULT),
            test_busy_kbps: bandwidth::TEST_BUSY_KBPS_DEFAULT,
            services: Vec::new(),
            stream_max: idn_link::stream::MAX_DEFAULT,
            stream_idle: idn_link::stream::IDLE_DEFAULT,
        }
    }
}

/// The inbox, the dead letters, what goes down and the tokens kept ([`Config::inbox`]).
#[derive(Debug, Clone)]
pub struct InboxLimits {
    /// The most items one machine has in the inbox, waiting for the application's side
    /// (`IDN_INBOX_MAX_ITEMS`, default [`INBOX_MAX_ITEMS`], at least 1). Past it (or past
    /// [`max_mb`](Self::max_mb)) the machine's oldest items leave the
    /// inbox as dead letters (`inbox_full`, the item not kept), so a stopped application
    /// or a hold of 0 can't fill the disk.
    pub max_items: u64,
    /// The most one machine has in the inbox, MiB (`IDN_INBOX_MAX_MB`, default
    /// [`INBOX_MAX_MB`], 1 to 2^30); as [`max_items`](Self::max_items).
    pub max_mb: u64,
    /// The most dead letters kept for one machine (`IDN_DEAD_MAX_PER_MACHINE`, default
    /// [`DEAD_MAX_PER_MACHINE`]): past it its oldest are dropped, so the dead letters a
    /// full inbox makes can't fill the disk instead.
    pub dead_max_per_machine: u64,
    /// How long a dead letter is kept after it was last refused (`IDN_DEAD_MAX_DAYS`,
    /// default [`DEAD_MAX_DAYS`] days); older ones are dropped.
    pub dead_max_age: Duration,
    /// How long a message sent down that nothing on the machine took (its local MQTT
    /// endpoint off, starting or failed: `ST_UNKNOWN`) is kept before it goes again; it
    /// goes again at the machine's next link too (`IDN_DOWNLINK_RETRY_S`, default 30 s).
    pub downlink_retry: Duration,
    /// How many times an item sent down is tried while the machine doesn't take it (no
    /// answer, nothing there takes it yet) before it becomes a dead letter, so it can't
    /// hold up the items behind it for ever; one the machine refuses becomes one at once
    /// (`IDN_DOWNLINK_TRIES`, default [`DOWNLINK_TRIES`]).
    pub downlink_tries: u32,
    /// How long an enrolment token is kept after it ran out, used or not, before it is
    /// dropped (`IDN_TOKENS_KEPT_DAYS`, default [`TOKENS_KEPT_DAYS`]).
    pub tokens_kept: Duration,
    /// Voice's live notices held for the event stream's reader at most
    /// (`IDN_STREAM_VOICE_NOTICES`, default [`VOICE_NOTICES`], 16 to 65536, taken up to a
    /// power of two): past it the oldest go (counted in the health's
    /// `voice_notices_dropped`), so a slow reader never holds Voice up. An SOS's notices
    /// have as much room of their own: talk never pushes one out.
    pub voice_notices: usize,
    /// The most requests one machine has waiting for the application's answer
    /// (`IDN_REQUESTS_PER_MACHINE`, default [`REQUESTS_MAX`], 1 to 256): one more is
    /// refused, `too_many`, and the machine has the problem `requests_limit`.
    pub requests_max: usize,
    /// The most values (names) kept for one machine as its newest, retained on MQTT
    /// (`IDN_VALUES_PER_MACHINE`, default [`VALUES_MAX`], 1 to 1000000): a new name past it
    /// isn't kept, and the machine has the problem `values_limit`.
    pub values_max: usize,
    /// The most ids of one machine's items kept to tell a repeat by, for a day
    /// (`IDN_SEEN_PER_MACHINE`, default [`SEEN_MAX`], 1000 to 100000000): past it the
    /// machine's oldest go, so a machine that sends without end can't fill the disk.
    pub seen_max: u64,
}

impl Default for InboxLimits {
    fn default() -> InboxLimits {
        InboxLimits {
            max_items: INBOX_MAX_ITEMS,
            max_mb: INBOX_MAX_MB,
            dead_max_per_machine: DEAD_MAX_PER_MACHINE,
            dead_max_age: Duration::from_secs(DEAD_MAX_DAYS * 24 * 3600),
            downlink_retry: DOWNLINK_RETRY,
            downlink_tries: DOWNLINK_TRIES,
            tokens_kept: Duration::from_secs(TOKENS_KEPT_DAYS * 24 * 3600),
            voice_notices: VOICE_NOTICES,
            requests_max: REQUESTS_MAX,
            values_max: VALUES_MAX,
            seen_max: SEEN_MAX,
        }
    }
}

/// Large files over the link and the file store ([`Config::files`]).
#[derive(Debug, Clone)]
pub struct FileLimits {
    /// The largest file over the link, GiB (`IDN_FILE_MAX_GB`, 16; idn-link.md §L.9.2).
    pub max_gb: u64,
    /// The file store (`<data_dir>/files/`) in all, GiB (`IDN_FILES_MAX_GB`, 100): a new
    /// upload or fetch that doesn't fit is refused, nothing deleted for it.
    pub store_max_gb: u64,
    /// The most of the store one machine's files may hold, those kept from it and those it
    /// offered that aren't here whole yet together, percent (`IDN_FILES_MACHINE_SHARE`, default [`MACHINE_SHARE`], 1 to 100): an
    /// offer past it is refused, and the machine has the problem `files_limit`.
    pub machine_share: u8,
    /// Bytes per second at most for files each way (`IDN_FILE_RATE`); none: no cap.
    pub rate: Option<u64>,
    /// Fetches at once per machine's link each way (`IDN_FILE_FETCHES`, 4).
    pub fetches: usize,
    /// The file store's index: how long the folder must have been still
    /// before its modified time alone is trusted (`IDN_FILE_INDEX_STILL_MS`, 2000 ms).
    pub index_still: Duration,
    /// The index made again from a full walk at most this far apart
    /// (`IDN_FILE_INDEX_REWALK_S`, 60 s).
    pub index_rewalk: Duration,
    /// The most names the index holds; a folder with more is walked at every ask
    /// (`IDN_FILE_INDEX_NAMES`, 100000).
    pub index_names: usize,
    /// The most file ids changed between two asks kept to look at again; past it the
    /// folder is walked whole (`IDN_FILE_INDEX_CHANGED`, 4096).
    pub index_changed: usize,
    /// The folder watched by the operating system (`IDN_FILE_INDEX_WATCH`): `None` (auto,
    /// the default) where it can be, `Some(true)` on (said when it can't), `Some(false)`
    /// off (the folder's time and the full walk only).
    pub index_watch: Option<bool>,
}

impl Default for FileLimits {
    fn default() -> FileLimits {
        FileLimits {
            max_gb: idn_link::files::MAX_DEFAULT >> 30,
            store_max_gb: 100,
            machine_share: MACHINE_SHARE,
            rate: None,
            fetches: idn_link::files::FETCHES_DEFAULT,
            index_still: files::STILL_FOR,
            index_rewalk: files::REWALK,
            index_names: files::MAX_NAMES,
            index_changed: files::MAX_TOUCHED,
            index_watch: None,
        }
    }
}

/// Where the Site Manager's store is kept ([`Config::store`]).
#[derive(Debug, Clone, Default)]
pub struct StoreAt {
    /// Where this Site Manager's store is kept, named by the program instead of the
    /// environment: an application's endpoint with a database of its own (each of several
    /// in one process its own database or schema). `None`: `IDN_STORE` decides.
    pub at: Option<Backend>,
    /// On Postgres, this Site Manager's schema instead of `IDN_STORE_SCHEMA`'s: each of
    /// several tenants in one process its own (idn-site-manager-tenants.md). Nothing on redb.
    pub schema: Option<String>,
}

impl StoreAt {
    /// The store this names, for a Site Manager whose own database would be the file `redb`:
    /// `at`, else what the environment says, in `schema`; its lines after `log_name`.
    pub(crate) fn backend(
        &self,
        redb: &std::path::Path,
        log_name: Option<&str>,
    ) -> io::Result<Backend> {
        let backend = match &self.at {
            Some(b) => b.clone(),
            None => Backend::from_env(redb)?,
        }
        .program("idn-site-manager")
        .log_name(log_name);
        match &self.schema {
            Some(schema) => backend.with_schema(schema),
            None => Ok(backend),
        }
    }
}

/// What a full Site Manager shares with its link part ([`crate::host`]): not settings,
/// and not an integrator's to give ([`SiteManager::start_with`]).
#[derive(Debug, Clone, Default)]
pub(crate) struct HostParts {
    /// The site authority to use (the Site Manager's own, §SM.4.1: one site CA per
    /// site); `None`: the one in `data_dir/authority`, opened (made at the first start)
    /// here.
    pub(crate) authority: Option<Authority>,
    /// The site's one store, already opened by the Site Manager it is part of
    /// ([`crate::host`]: opened before the site authority, its files put back, synced
    /// every 30 s), and where it is kept (for its parts' stores beside it); `None`: opened
    /// here from the environment (`IDN_STORE`, else `<data_dir>/site.redb`).
    pub(crate) store: Option<(Store, Backend)>,
    /// The site's users (§SM.3.1: `users.json` and the site password in `data_dir`),
    /// shared with the Site Manager it is part of; `None`: its own on `data_dir`.
    pub(crate) users: Option<Arc<crate::users::Users>>,
    /// The site's one event log, on [`store`](Self::store), shared with the Site Manager
    /// it is part of; `None`: opened here on the store.
    pub(crate) journal: Option<crate::journal::Journal>,
    /// The site's one update manager (§SM.9), shared with the Site Manager it is part of
    /// (its API's LAN way beside this link's); `None`: made here.
    pub(crate) updates: Option<Arc<crate::updates::Updates>>,
    /// The machines' topics on [`store`](Self::store), shared with the Site Manager it is
    /// part of; `None`: opened here on the store.
    pub(crate) topics: Option<crate::topics::Topics>,
}

/// A tenant's or an application's own [`InboxLimits`], as JSON: each key left out leaves
/// the limit as it was. Unknown keys are refused; ranges are checked at the start
/// ([`Config::check`]).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct InboxSet {
    /// [`InboxLimits::max_items`].
    pub max_items: Option<u64>,
    /// [`InboxLimits::max_mb`].
    pub max_mb: Option<u64>,
    /// [`InboxLimits::dead_max_per_machine`].
    pub dead_max_per_machine: Option<u64>,
    /// [`InboxLimits::dead_max_age`], days.
    pub dead_max_days: Option<u64>,
    /// [`InboxLimits::downlink_retry`], seconds.
    pub downlink_retry_s: Option<u64>,
    /// [`InboxLimits::downlink_tries`].
    pub downlink_tries: Option<u32>,
    /// [`InboxLimits::tokens_kept`], days.
    pub tokens_kept_days: Option<u64>,
    /// [`InboxLimits::voice_notices`].
    pub voice_notices: Option<usize>,
    /// [`InboxLimits::requests_max`].
    pub requests_max: Option<usize>,
    /// [`InboxLimits::values_max`].
    pub values_max: Option<usize>,
    /// [`InboxLimits::seen_max`].
    pub seen_max: Option<u64>,
}

impl InboxSet {
    /// The keys given set in `to`.
    pub fn apply(&self, to: &mut InboxLimits) {
        if let Some(n) = self.max_items {
            to.max_items = n;
        }
        if let Some(n) = self.max_mb {
            to.max_mb = n;
        }
        if let Some(n) = self.dead_max_per_machine {
            to.dead_max_per_machine = n;
        }
        if let Some(n) = self.dead_max_days {
            to.dead_max_age = days(n);
        }
        if let Some(n) = self.downlink_retry_s {
            to.downlink_retry = Duration::from_secs(n);
        }
        if let Some(n) = self.downlink_tries {
            to.downlink_tries = n;
        }
        if let Some(n) = self.tokens_kept_days {
            to.tokens_kept = days(n);
        }
        if let Some(n) = self.voice_notices {
            to.voice_notices = n;
        }
        if let Some(n) = self.requests_max {
            to.requests_max = n;
        }
        if let Some(n) = self.values_max {
            to.values_max = n;
        }
        if let Some(n) = self.seen_max {
            to.seen_max = n;
        }
    }
}

/// A tenant's or an application's own [`FileLimits`], as JSON: each key left out leaves
/// the limit as it was. Unknown keys are refused; ranges are checked at the start
/// ([`Config::check`]).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FilesSet {
    /// [`FileLimits::max_gb`].
    pub max_gb: Option<u64>,
    /// [`FileLimits::store_max_gb`].
    pub store_max_gb: Option<u64>,
    /// [`FileLimits::machine_share`], percent.
    pub machine_share: Option<u8>,
    /// [`FileLimits::rate`], bytes per second; `null` or left out: as it was (no cap by
    /// default).
    pub rate: Option<u64>,
    /// [`FileLimits::fetches`].
    pub fetches: Option<usize>,
}

impl FilesSet {
    /// The keys given set in `to`.
    pub fn apply(&self, to: &mut FileLimits) {
        if let Some(n) = self.max_gb {
            to.max_gb = n;
        }
        if let Some(n) = self.store_max_gb {
            to.store_max_gb = n;
        }
        if let Some(n) = self.machine_share {
            to.machine_share = n;
        }
        if let Some(n) = self.rate {
            to.rate = Some(n);
        }
        if let Some(n) = self.fetches {
            to.fetches = n;
        }
    }
}

/// A tenant's or an application's own [`LinkLimits`], as JSON: each key left out leaves
/// the limit as it was. Unknown keys are refused; ranges are checked at the start
/// ([`Config::check`]).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LinkSet {
    /// [`LinkLimits::per_address`] (0: no limit).
    pub per_address: Option<usize>,
    /// [`LinkLimits::ipv6_block`].
    pub ipv6_block: Option<u8>,
    /// [`LinkLimits::sample`], seconds.
    pub sample_s: Option<u64>,
    /// [`LinkLimits::test_mb`].
    pub test_mb: Option<u64>,
    /// [`LinkLimits::test_time`], ms.
    pub test_ms: Option<u64>,
    /// [`LinkLimits::test_busy_kbps`] (0: never refused for it).
    pub test_busy_kbps: Option<u64>,
    /// [`LinkLimits::stream_max`].
    pub stream_max: Option<usize>,
    /// [`LinkLimits::stream_idle`], seconds.
    pub stream_idle_s: Option<u64>,
}

impl LinkSet {
    /// The keys given set in `to`.
    pub fn apply(&self, to: &mut LinkLimits) {
        if let Some(n) = self.per_address {
            to.per_address = n;
        }
        if let Some(n) = self.ipv6_block {
            to.ipv6_block = n;
        }
        if let Some(n) = self.sample_s {
            to.sample = Duration::from_secs(n);
        }
        if let Some(n) = self.test_mb {
            to.test_mb = n;
        }
        if let Some(n) = self.test_ms {
            to.test_time = Duration::from_millis(n);
        }
        if let Some(n) = self.test_busy_kbps {
            to.test_busy_kbps = n;
        }
        if let Some(n) = self.stream_max {
            to.stream_max = n;
        }
        if let Some(n) = self.stream_idle_s {
            to.stream_idle = Duration::from_secs(n);
        }
    }
}

/// Seconds in a day.
const DAY: u64 = 24 * 3600;

/// `n` days (a number too large for a duration kept as the most there is, refused by
/// [`Config::check`]).
fn days(n: u64) -> Duration {
    Duration::from_secs(n.saturating_mul(DAY))
}

/// A whole number from the environment variable `name` (its text `v`) that `ok` takes,
/// else the refusal `"<name>: <v>: <what>"`.
pub(super) fn env_number<T: std::str::FromStr>(
    name: &str,
    v: &str,
    ok: impl Fn(&T) -> bool,
    what: &str,
) -> io::Result<T> {
    match v.trim().parse::<T>() {
        Ok(n) if ok(&n) => Ok(n),
        _ => Err(idn_common::err::invalid_input(format!(
            "{name}: {v}: {what}"
        ))),
    }
}

/// Days an enrolment token is kept after it ran out by default
/// ([`InboxLimits::tokens_kept`]).
pub const TOKENS_KEPT_DAYS: u64 = 30;

/// Items one machine may have in the inbox by default ([`InboxLimits::max_items`]).
pub const INBOX_MAX_ITEMS: u64 = 100_000;

/// MiB one machine may have in the inbox by default ([`InboxLimits::max_mb`]).
pub const INBOX_MAX_MB: u64 = 512;

/// Dead letters kept for one machine by default ([`InboxLimits::dead_max_per_machine`]).
pub const DEAD_MAX_PER_MACHINE: u64 = 1_000;

/// Days a dead letter is kept after it was last refused by default
/// ([`InboxLimits::dead_max_age`]).
pub const DEAD_MAX_DAYS: u64 = 30;

/// Voice's live notices held for the event stream's reader by default
/// ([`InboxLimits::voice_notices`]).
pub const VOICE_NOTICES: usize = 1024;

/// Requests one machine may have waiting by default ([`InboxLimits::requests_max`]).
pub const REQUESTS_MAX: usize = 16;

/// Values kept for one machine by default ([`InboxLimits::values_max`]).
pub const VALUES_MAX: usize = 10_000;

/// Ids of one machine's items kept by default ([`InboxLimits::seen_max`]).
pub const SEEN_MAX: u64 = 1_000_000;

/// The file store's share promised to one machine by default, percent
/// ([`FileLimits::machine_share`]).
pub const MACHINE_SHARE: u8 = 50;

impl Config {
    /// Every range of these settings checked, whoever set them (the environment, an
    /// application's options, a tenants file, a host): the first one out of range, named
    /// by its field. [`SiteManager::start`] calls it.
    pub fn check(&self) -> io::Result<()> {
        /// `v` from `min` to `max` (`None`: no most), else refused naming `field`.
        fn within<T: PartialOrd + std::fmt::Display>(
            field: &str,
            what: &str,
            v: T,
            min: T,
            max: Option<T>,
        ) -> io::Result<()> {
            let most = max.as_ref().is_some_and(|m| v > *m);
            if v < min || most {
                let range = match max {
                    Some(m) => format!("{min} to {m}"),
                    None => format!("at least {min}"),
                };
                return Err(idn_common::err::invalid_input(format!(
                    "{field}: {v}: {what}, {range}"
                )));
            }
            Ok(())
        }
        for u in &self.listen.public_urls {
            idn_link::transport::check_url(u).map_err(|e| {
                idn_common::err::invalid_input(format!("listen.public_urls: {u:?}: {e}"))
            })?;
        }
        let ms = |d: Duration| u64::try_from(d.as_millis()).unwrap_or(u64::MAX);
        let (l, i, f) = (&self.link, &self.inbox, &self.files);
        idn_nat::punch::public_list(&self.off_site.quic_public)
            .map_err(|e| idn_common::err::invalid_input(format!("off_site.quic_public: {e}")))?;
        // A shared door's public addresses are the door's, set where it is opened.
        if matches!(self.door, Door::Shared(_)) && !self.off_site.quic_public.is_empty() {
            return Err(idn_common::err::invalid_input(
                "off_site.quic_public: the door is shared: set on the process",
            ));
        }
        let blocks = &per_address::IPV6_BLOCKS;
        let (lo, hi) = (*blocks.start(), *blocks.end());
        within(
            "link.ipv6_block",
            "an IPv6 prefix length",
            l.ipv6_block,
            lo,
            Some(hi),
        )?;
        within("link.sample", "seconds", l.sample.as_secs(), 2, Some(300))?;
        within("link.test_mb", "MiB", l.test_mb, 1, Some(1024))?;
        within("link.test_time", "ms", ms(l.test_time), 200, Some(30_000))?;
        within("link.stream_max", "streams", l.stream_max, 1, None)?;
        within(
            "link.stream_idle",
            "seconds",
            l.stream_idle.as_secs(),
            10,
            None,
        )?;
        within("inbox.max_items", "items", i.max_items, 1, None)?;
        within("inbox.max_mb", "MiB", i.max_mb, 1, Some(1 << 30))?;
        within(
            "inbox.dead_max_per_machine",
            "dead letters",
            i.dead_max_per_machine,
            1,
            None,
        )?;
        let dead_days = i.dead_max_age.as_secs() / DAY;
        within("inbox.dead_max_age", "days", dead_days, 1, Some(3650))?;
        within(
            "inbox.downlink_retry",
            "seconds",
            i.downlink_retry.as_secs(),
            1,
            None,
        )?;
        within("inbox.downlink_tries", "tries", i.downlink_tries, 1, None)?;
        let kept_days = i.tokens_kept.as_secs() / DAY;
        within("inbox.tokens_kept", "days", kept_days, 0, Some(3650))?;
        within(
            "inbox.voice_notices",
            "notices",
            i.voice_notices,
            16,
            Some(65_536),
        )?;
        let waiting = machine_limits::REQUESTS_WAITING;
        within(
            "inbox.requests_max",
            "requests",
            i.requests_max,
            1,
            Some(waiting),
        )?;
        within(
            "inbox.values_max",
            "values",
            i.values_max,
            1,
            Some(1_000_000),
        )?;
        // (At least a batch: its repeat, sent again, is told by them.)
        within("inbox.seen_max", "ids", i.seen_max, 1000, Some(100_000_000))?;
        // (At most 2^30 GiB: the bytes are counted in 64 bits.)
        within("files.max_gb", "GiB", f.max_gb, 1, Some(1 << 30))?;
        within(
            "files.store_max_gb",
            "GiB",
            f.store_max_gb,
            1,
            Some(1 << 30),
        )?;
        within(
            "files.machine_share",
            "percent",
            f.machine_share,
            1,
            Some(100),
        )?;
        if let Some(r) = f.rate {
            within(
                "files.rate",
                "bytes per second",
                r,
                idn_link::files::RATE_FLOOR,
                None,
            )?;
        }
        within("files.fetches", "fetches at once", f.fetches, 1, None)?;
        for (field, b, v) in [
            ("files.index_still", &files::STILL_MS, ms(f.index_still)),
            (
                "files.index_rewalk",
                &files::REWALK_S,
                f.index_rewalk.as_secs(),
            ),
            ("files.index_names", &files::NAMES, f.index_names as u64),
            (
                "files.index_changed",
                &files::CHANGED,
                f.index_changed as u64,
            ),
        ] {
            within(field, b.what, v, b.lo, Some(b.hi))?;
        }
        self.voice_recordings.check()?;
        if let Some(f) = self.storage_folders.iter().find(|f| !f.is_absolute()) {
            return Err(idn_common::err::invalid_input(format!(
                "storage_folders: {}: a full path",
                f.display()
            )));
        }
        Ok(())
    }

    /// The link's settings from the environment, each group's in turn: large files'
    /// ([`FileLimits::from_env`]), how machines off the site reach it
    /// ([`OffSite::from_env`]), the inbox's ([`InboxLimits::from_env`]), the links'
    /// ([`LinkLimits::from_env`]), where Voice's recordings are kept
    /// ([`VoiceRecordings::from_env`]), `IDN_TOKENS_PER_USER` (one user's most login tokens
    /// in the record, 10 to 10000), `IDN_SNAPSHOT_DIR` (the folders snapshots may be
    /// written into, comma separated), `IDN_STORAGE_FOLDERS` (the folders storage locations
    /// made over an endpoint's API may lie in, comma separated) and
    /// `IDN_STORAGE_RAW_RCLONE` (`on`: raw rclone remotes too). A value out of range is refused, naming its
    /// variable.
    pub fn link_from_env(mut self) -> io::Result<Config> {
        self.files.from_env()?;
        self.off_site.from_env()?;
        // A quick tunnel reaches the HTTP port as it finally is (§SM.17: `--http-port` over
        // `IDN_HTTP`), not `IDN_HTTP` read again.
        if let (Some(t), Some(http)) = (self.off_site.tunnel.as_mut(), self.listen.http) {
            t.set_http(http);
        }
        self.inbox.from_env()?;
        self.link.from_env()?;
        if idn_common::switches::value("IDN_VOICE_REC_STORE").is_some() {
            self.voice_recordings = VoiceRecordings::from_env()?;
        } else {
            // (Transcripts have variables of their own, read whatever the store.)
            let t = super::VoiceTranscripts::from_env();
            if t != super::VoiceTranscripts::default() {
                self.voice_recordings.transcripts = t;
            }
        }
        // (Read where a token is recorded; refused here when out of range.)
        crate::tokens::per_user_from_env()?;
        let folders = |v: String| -> Vec<PathBuf> {
            v.split(',')
                .map(str::trim)
                .filter(|d| !d.is_empty())
                .map(PathBuf::from)
                .collect()
        };
        if let Some(v) = idn_common::switches::value("IDN_SNAPSHOT_DIR") {
            self.snapshot_dirs = folders(v);
        }
        if let Some(v) = idn_common::switches::value("IDN_STORAGE_FOLDERS") {
            self.storage_folders = folders(v);
        }
        if idn_common::switches::value("IDN_STORAGE_RAW_RCLONE").is_some() {
            self.storage_raw_rclone = idn_common::switches::on("IDN_STORAGE_RAW_RCLONE");
        }
        Ok(self)
    }
}

impl OffSite {
    /// These settings from the environment: the DDNS updater's `IDN_DDNS…`
    /// ([`crate::link::ddns::Settings::from_env`]), the tunnel's `IDN_TUNNEL…`
    /// ([`crate::link::tunnel::Settings::from_env`]), `IDN_QUIC_PUBLIC` (the public
    /// `host:port` addresses, comma separated, in the order machines try them), `IDN_STUN`
    /// (STUN servers, comma separated; `off`: none), `IDN_PORTMAP` (`on`: ask the router to
    /// forward the QUIC port) and `IDN_PORTMAP_GATEWAY` (the router's IPv4 address, when
    /// the default route's isn't it or can't be found).
    pub fn from_env(&mut self) -> io::Result<()> {
        self.ddns = crate::link::ddns::Settings::from_env()?;
        self.tunnel = crate::link::tunnel::Settings::from_env()?;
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
        Ok(())
    }
}

impl InboxLimits {
    /// These limits from the environment: `IDN_INBOX_MAX_ITEMS` and `IDN_INBOX_MAX_MB`
    /// (one machine's most in the inbox), `IDN_DEAD_MAX_PER_MACHINE` and
    /// `IDN_DEAD_MAX_DAYS` (the dead letters kept), `IDN_DOWNLINK_RETRY_S` (seconds before
    /// a message nothing took goes down again), `IDN_DOWNLINK_TRIES` (tries of an item
    /// sent down before it is a dead letter), `IDN_TOKENS_KEPT_DAYS` (days a token is
    /// kept after it ran out), `IDN_STREAM_VOICE_NOTICES` (Voice's notices held for the
    /// event stream), `IDN_REQUESTS_PER_MACHINE` (one machine's most requests waiting),
    /// `IDN_VALUES_PER_MACHINE` (one machine's most values kept) and `IDN_SEEN_PER_MACHINE`
    /// (one machine's most item ids kept).
    pub fn from_env(&mut self) -> io::Result<()> {
        let var = idn_common::switches::value;
        if let Some(v) = var("IDN_REQUESTS_PER_MACHINE") {
            self.requests_max = env_number::<usize>(
                "IDN_REQUESTS_PER_MACHINE",
                &v,
                |n| (1..=machine_limits::REQUESTS_WAITING).contains(n),
                "a number of requests, 1 to 256",
            )?;
        }
        if let Some(v) = var("IDN_VALUES_PER_MACHINE") {
            self.values_max = env_number::<usize>(
                "IDN_VALUES_PER_MACHINE",
                &v,
                |n| (1..=1_000_000).contains(n),
                "a number of values, 1 to 1000000",
            )?;
        }
        if let Some(v) = var("IDN_SEEN_PER_MACHINE") {
            self.seen_max = env_number::<u64>(
                "IDN_SEEN_PER_MACHINE",
                &v,
                |n| (1000..=100_000_000).contains(n),
                "a number of ids, 1000 to 100000000",
            )?;
        }
        if let Some(v) = var("IDN_STREAM_VOICE_NOTICES") {
            self.voice_notices = env_number::<usize>(
                "IDN_STREAM_VOICE_NOTICES",
                &v,
                |n| (16..=65_536).contains(n),
                "a number of notices, 16 to 65536",
            )?;
        }
        if let Some(v) = var("IDN_DOWNLINK_RETRY_S") {
            let n = env_number::<u64>(
                "IDN_DOWNLINK_RETRY_S",
                &v,
                |n| *n >= 1,
                "a number of seconds, at least 1",
            )?;
            self.downlink_retry = Duration::from_secs(n);
        }
        if let Some(v) = var("IDN_TOKENS_KEPT_DAYS") {
            let n = env_number::<u64>(
                "IDN_TOKENS_KEPT_DAYS",
                &v,
                |n| *n <= 3650,
                "a number of days, 0 to 3650",
            )?;
            self.tokens_kept = days(n);
        }
        if let Some(v) = var("IDN_INBOX_MAX_ITEMS") {
            self.max_items = env_number::<u64>(
                "IDN_INBOX_MAX_ITEMS",
                &v,
                |n| *n >= 1,
                "a number of items, at least 1",
            )?;
        }
        if let Some(v) = var("IDN_INBOX_MAX_MB") {
            self.max_mb = env_number::<u64>(
                "IDN_INBOX_MAX_MB",
                &v,
                |n| (1..=(1 << 30)).contains(n),
                "a number of MiB, at least 1",
            )?;
        }
        if let Some(v) = var("IDN_DEAD_MAX_PER_MACHINE") {
            self.dead_max_per_machine = env_number::<u64>(
                "IDN_DEAD_MAX_PER_MACHINE",
                &v,
                |n| *n >= 1,
                "a number of dead letters, at least 1",
            )?;
        }
        if let Some(v) = var("IDN_DEAD_MAX_DAYS") {
            let n = env_number::<u64>(
                "IDN_DEAD_MAX_DAYS",
                &v,
                |n| (1..=3650).contains(n),
                "a number of days, 1 to 3650",
            )?;
            self.dead_max_age = days(n);
        }
        if let Some(v) = var("IDN_DOWNLINK_TRIES") {
            self.downlink_tries = env_number::<u32>(
                "IDN_DOWNLINK_TRIES",
                &v,
                |n| *n >= 1,
                "a number of tries, at least 1",
            )?;
        }
        Ok(())
    }
}

impl LinkLimits {
    /// These limits from the environment: `IDN_LINK_PER_ADDRESS` (machine links at once
    /// from one address) and `IDN_LINK_IPV6_BLOCK` (the prefix length an IPv6 address is
    /// counted by for it); the link's figures and test (idn-link.md §L.4.9):
    /// `IDN_LINK_SAMPLE_S`, `IDN_LINK_TEST_MB`, `IDN_LINK_TEST_MS` and
    /// `IDN_LINK_TEST_BUSY_KBPS`; live streams' (idn-link.md §L.9.3): `IDN_LINK_SERVICES`
    /// (the site's services, [`parse_services`]), `IDN_LINK_STREAMS` (streams per link)
    /// and `IDN_STREAM_IDLE_S` (seconds before an idle stream ends).
    pub fn from_env(&mut self) -> io::Result<()> {
        let var = idn_common::switches::value;
        if let Some(v) = var("IDN_LINK_PER_ADDRESS") {
            self.per_address = env_number::<usize>(
                "IDN_LINK_PER_ADDRESS",
                &v,
                |_| true,
                "a number of links (0: no limit)",
            )?;
        }
        if let Some(v) = var("IDN_LINK_IPV6_BLOCK") {
            self.ipv6_block = per_address::parse_ipv6_block(&v)?;
        }
        if let Some(v) = var("IDN_LINK_SAMPLE_S") {
            let n = env_number::<u64>(
                "IDN_LINK_SAMPLE_S",
                &v,
                |n| (2..=300).contains(n),
                "a number of seconds, 2 to 300",
            )?;
            self.sample = Duration::from_secs(n);
        }
        if let Some(v) = var("IDN_LINK_TEST_MB") {
            self.test_mb = env_number::<u64>(
                "IDN_LINK_TEST_MB",
                &v,
                |n| (1..=1024).contains(n),
                "a number of MiB, 1 to 1024",
            )?;
        }
        if let Some(v) = var("IDN_LINK_TEST_MS") {
            let n = env_number::<u64>(
                "IDN_LINK_TEST_MS",
                &v,
                |n| (200..=30_000).contains(n),
                "a number of ms, 200 to 30000",
            )?;
            self.test_time = Duration::from_millis(n);
        }
        if let Some(v) = var("IDN_LINK_TEST_BUSY_KBPS") {
            self.test_busy_kbps = env_number::<u64>(
                "IDN_LINK_TEST_BUSY_KBPS",
                &v,
                |_| true,
                "a number of kbit/s (0: never refused for it)",
            )?;
        }
        if let Some(v) = var("IDN_LINK_SERVICES") {
            self.services = parse_services(&v)?;
        }
        if let Some(v) = var("IDN_LINK_STREAMS") {
            self.stream_max = env_number::<usize>(
                "IDN_LINK_STREAMS",
                &v,
                |n| *n >= 1,
                "a number of streams, at least 1",
            )?;
        }
        if let Some(v) = var("IDN_STREAM_IDLE_S") {
            let n = env_number::<u64>(
                "IDN_STREAM_IDLE_S",
                &v,
                |n| *n >= 10,
                "a number of seconds, at least 10",
            )?;
            self.stream_idle = Duration::from_secs(n);
        }
        Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The text of `c`'s refusal by [`Config::check`], which must name `field` first.
    fn refused(c: Config, field: &str) -> String {
        let e = c.check().expect_err(field).to_string();
        assert!(e.starts_with(&format!("{field}: ")), "{field}: {e}");
        e
    }

    /// The defaults are within every range.
    #[test]
    fn the_defaults_pass_the_check() {
        Config::default().check().unwrap();
    }

    /// An address no machine could use is refused, named.
    #[test]
    fn a_public_address_machines_cant_use_is_refused() {
        let with = |u: &str| Config {
            listen: Listen {
                public_urls: vec!["wss://site.example.com/idn/link".into(), u.into()],
                ..Default::default()
            },
            ..Default::default()
        };
        with("idn://site.example.com:29206").check().unwrap();
        for bad in ["nonsense", "https://site.example.com/idn/link", ""] {
            let e = refused(with(bad), "listen.public_urls");
            assert!(e.contains(&format!("{bad:?}")), "{e}");
        }
    }

    /// One value out of range in each group is refused, named by its field.
    #[test]
    fn a_value_out_of_range_is_refused_by_its_field() {
        refused(
            Config {
                off_site: OffSite {
                    quic_public: vec!["plant.example.com".into()],
                    ..Default::default()
                },
                ..Default::default()
            },
            "off_site.quic_public",
        );
        let e = refused(
            Config {
                link: LinkLimits {
                    sample: Duration::from_secs(1),
                    ..Default::default()
                },
                ..Default::default()
            },
            "link.sample",
        );
        assert!(e.contains("2 to 300"), "{e}");
        let e = refused(
            Config {
                inbox: InboxLimits {
                    downlink_tries: 0,
                    ..Default::default()
                },
                ..Default::default()
            },
            "inbox.downlink_tries",
        );
        assert!(e.contains("at least 1"), "{e}");
        refused(
            Config {
                files: FileLimits {
                    rate: Some(1000),
                    ..Default::default()
                },
                ..Default::default()
            },
            "files.rate",
        );
        refused(
            Config {
                files: FileLimits {
                    index_names: 1,
                    ..Default::default()
                },
                ..Default::default()
            },
            "files.index_names",
        );
        refused(
            Config {
                voice_recordings: VoiceRecordings {
                    store: RecordingsStore::Location(Default::default()),
                    ..Default::default()
                },
                ..Default::default()
            },
            "voice_recordings.location",
        );
        refused(
            Config {
                storage_folders: vec!["copies".into()],
                ..Default::default()
            },
            "storage_folders",
        );
    }

    /// A tenant's own limits, as the tenants file gives them: set over the process's,
    /// one out of range refused at the start by its field, an unknown key refused as read.
    #[test]
    fn a_tenants_limits_are_set_and_checked() {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Tenant {
            #[serde(default)]
            inbox: InboxSet,
            #[serde(default)]
            files: FilesSet,
            #[serde(default)]
            link: LinkSet,
        }
        let with = |json: serde_json::Value| -> Config {
            let t: Tenant = serde_json::from_value(json).unwrap();
            let mut c = Config::default();
            t.inbox.apply(&mut c.inbox);
            t.files.apply(&mut c.files);
            t.link.apply(&mut c.link);
            c
        };
        let c = with(serde_json::json!({
            "inbox": {"max_items": 50, "max_mb": 8, "dead_max_days": 2, "downlink_retry_s": 5},
            "files": {"max_gb": 2, "rate": 1_000_000, "machine_share": 20},
            "link": {"per_address": 0, "test_ms": 1000, "stream_idle_s": 60}
        }));
        c.check().unwrap();
        assert_eq!((c.inbox.max_items, c.inbox.max_mb), (50, 8));
        assert_eq!(c.inbox.dead_max_age, Duration::from_secs(2 * DAY));
        assert_eq!(c.inbox.downlink_retry, Duration::from_secs(5));
        assert_eq!(
            c.inbox.downlink_tries, DOWNLINK_TRIES,
            "left out: as it was"
        );
        assert_eq!((c.files.max_gb, c.files.rate), (2, Some(1_000_000)));
        assert_eq!(c.files.store_max_gb, FileLimits::default().store_max_gb);
        assert_eq!(c.files.machine_share, 20);
        let more = with(serde_json::json!({
            "inbox": {"requests_max": 300, "values_max": 5}, "files": {"machine_share": 0}
        }));
        let few = with(serde_json::json!({"inbox": {"seen_max": 999}}));
        refused(few, "inbox.seen_max");
        assert_eq!((more.inbox.requests_max, more.inbox.values_max), (300, 5));
        refused(more, "inbox.requests_max");
        let more = with(serde_json::json!({"files": {"machine_share": 0}}));
        refused(more, "files.machine_share");
        assert_eq!(c.link.per_address, 0);
        assert_eq!(c.link.test_time, Duration::from_millis(1000));
        assert_eq!(c.link.stream_idle, Duration::from_secs(60));
        assert_eq!(c.link.sample, bandwidth::SAMPLE_DEFAULT);
        // Nothing given: the process's.
        let c = with(serde_json::json!({}));
        assert_eq!(c.inbox.max_items, INBOX_MAX_ITEMS);
        // Out of range: refused at the start, named.
        let c = with(serde_json::json!({"inbox": {"max_items": 0}}));
        let e = refused(c, "inbox.max_items");
        assert!(e.contains("at least 1"), "{e}");
        // A misspelt key isn't ignored.
        let e = serde_json::from_value::<Tenant>(serde_json::json!({"inbox": {"max_item": 5}}))
            .err()
            .expect("an unknown key")
            .to_string();
        assert!(e.contains("max_item"), "{e}");
    }
}
