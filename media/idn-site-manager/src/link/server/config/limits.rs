//! The limits and timings of the machine links, the inbox and the file store: their
//! defaults, and the links' and the inbox's from the environment.

use super::*;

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
