//! The Site Manager's settings ([`Config`]), their defaults and the environment.

use super::*;

mod limits;
mod sets;

pub use limits::{
    DEAD_MAX_DAYS, DEAD_MAX_PER_MACHINE, FileLimits, INBOX_MAX_ITEMS, INBOX_MAX_MB, InboxLimits,
    LinkLimits, MACHINE_SHARE, REQUESTS_MAX, SEEN_MAX, TOKENS_KEPT_DAYS, VALUES_MAX,
};
pub use sets::{FilesSet, InboxSet, LinkSet};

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
    pub(super) fn refused(c: Config, field: &str) -> String {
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
}
