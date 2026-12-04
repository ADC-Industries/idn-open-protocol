//! The setup checker as a library: what `idn doctor` checks on a machine and its network,
//! as a structured report a program can show in its own words (a diagnostics page) or send
//! on as JSON. Linux and Windows; nothing needs a desktop.
//!
//! ```no_run
//! use idn_open_protocol::doctor::{self, Group, Options, Progress};
//!
//! let mut opts = Options::default();
//! opts.groups = Some(vec![Group::Network, Group::Clock, Group::Discovery]);
//! let report = doctor::run_with(&opts, |p| {
//!     if let Progress::Check(c) = p {
//!         eprintln!("{:?} {}", c.status, c.explanation);
//!     }
//! });
//! println!("{}", serde_json::to_string_pretty(&report).unwrap());
//! ```
//!
//! Each [`Check`] has a stable [`id`](Check::id) (the constants in [`ids`]), so a program
//! can link it to its own help page; `subject` names what it is about when one check runs
//! for several things (an interface, a source). The GPU and FFmpeg checks come from the
//! `idn-ffmpeg` crate (`idn_ffmpeg::doctor::add`), which adds them to a report made here.

mod checks;

pub use checks::{run, run_with};

use serde::{Deserialize, Serialize};
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;

/// The version of the report's layout; raised when a field changes meaning or goes.
/// New fields can come without it (readers should ignore fields they don't know).
pub const SCHEMA: u32 = 1;

/// How a check came out, from best to worst ([`Report::status`] is the worst).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// Fine.
    Ok,
    /// Not run: not asked for, or what it needs isn't there (no IDN Node, say). The
    /// explanation says why.
    Skipped,
    /// Works, but worth checking (Wi-Fi, a slow link, phones on the AV network).
    Warning,
    /// A problem that stops video or sound (nothing found, a port blocked).
    Failed,
}

/// The groups of checks, in the order they run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Group {
    /// The machine's network interfaces and routes.
    Network,
    /// The IDN Node on this machine and the Discovery Server it uses.
    Node,
    /// The site clock (PTP) as the IDN Node keeps it.
    Clock,
    /// A firewall running on this machine.
    Firewall,
    /// Phones, TVs and speakers on the AV network (by mDNS).
    SharedNetwork,
    /// Finding sources (mDNS or the Discovery Server) and reaching each.
    Discovery,
    /// Receiving the sources named in [`Options::test`] (or all, [`Options::test_all`]).
    Media,
    /// The GPU's encoders and decoders (added by `idn_ffmpeg::doctor::add`).
    Gpu,
}

impl Group {
    /// The groups [`run`] can run, in order ([`Group::Gpu`] is idn-ffmpeg's).
    pub const ALL: [Group; 7] = [
        Group::Network,
        Group::Node,
        Group::Clock,
        Group::Firewall,
        Group::SharedNetwork,
        Group::Discovery,
        Group::Media,
    ];

    /// A heading for the group.
    pub fn title(self) -> &'static str {
        match self {
            Group::Network => "Network",
            Group::Node => "IDN Node",
            Group::Clock => "Site clock",
            Group::Firewall => "Firewall",
            Group::SharedNetwork => "Shared network check",
            Group::Discovery => "Sources",
            Group::Media => "Media test",
            Group::Gpu => "GPU and FFmpeg",
        }
    }
}

/// The stable check ids. They don't change between versions; a check that goes keeps its
/// id unused.
pub mod ids {
    /// No interface other than loopback has an IPv4 address.
    pub const NETWORK_UP: &str = "network.up";
    /// One network card (`subject`: its name): wired, Wi-Fi, its speed.
    pub const NETWORK_INTERFACE: &str = "network.interface";
    /// Only virtual interfaces (containers, VPNs) are up.
    pub const NETWORK_VIRTUAL_ONLY: &str = "network.virtual_only";
    /// A default or multicast route (Linux).
    pub const NETWORK_MULTICAST_ROUTE: &str = "network.multicast_route";
    /// The system's mDNS responder (Avahi) shares the mDNS port (Linux).
    pub const NETWORK_MDNS_RESPONDER: &str = "network.mdns_responder";
    /// The IDN Node runs on this machine.
    pub const NODE_RUNNING: &str = "node.running";
    /// The site clock's state.
    pub const CLOCK_SITE: &str = "clock.site";
    /// A firewall runs on this machine.
    pub const FIREWALL_STATUS: &str = "firewall.status";
    /// Phones, TVs or speakers announce themselves on this network.
    pub const SHARED_NETWORK_DEVICES: &str = "shared_network.devices";
    /// The Discovery Server answers.
    pub const DISCOVERY_SERVER: &str = "discovery.server";
    /// How many sources were found (none: why).
    pub const DISCOVERY_SOURCES: &str = "discovery.sources";
    /// One source (`subject`: its name): reachable and greeting like a video source.
    pub const DISCOVERY_SOURCE: &str = "discovery.source";
    /// Receiving one source (`subject`): connects, pictures, rate, errors.
    pub const MEDIA_RECEIVE: &str = "media.receive";
    /// The sender skipped frames for this receiver (`subject`).
    pub const MEDIA_SENDER_SKIPPED: &str = "media.sender_skipped";
    /// The media is encrypted, and on which path (`subject`; with a passphrase or site
    /// trust only).
    pub const MEDIA_ENCRYPTION: &str = "media.encryption";
    /// The tested streams' share of the fastest link.
    pub const MEDIA_BANDWIDTH: &str = "media.bandwidth";
    /// The GPU's hardware encoders.
    pub const GPU_ENCODERS: &str = "gpu.encoders";
    /// The GPU's decoder.
    pub const GPU_DECODERS: &str = "gpu.decoders";
}

/// One check's result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Check {
    /// The stable id (one of [`ids`]).
    pub id: String,
    /// What it is about, when the check runs for several things: an interface's name, a
    /// source's name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    /// Its group.
    pub group: Group,
    /// A short title ("Network interface").
    pub title: String,
    /// How it came out.
    pub status: Status,
    /// What was found, in a sentence or two.
    pub explanation: String,
    /// What to do about it, when there is something to do.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
}

impl Check {
    /// A check's result.
    pub fn new(
        group: Group,
        id: &str,
        title: &str,
        status: Status,
        explanation: impl Into<String>,
    ) -> Self {
        Check {
            id: id.into(),
            subject: None,
            group,
            title: title.into(),
            status,
            explanation: explanation.into(),
            fix: None,
        }
    }

    /// With what it is about.
    pub fn subject(mut self, s: impl Into<String>) -> Self {
        self.subject = Some(s.into());
        self
    }

    /// With what to do about it.
    pub fn fix(mut self, f: impl Into<String>) -> Self {
        self.fix = Some(f.into());
        self
    }
}

/// The report: every check that ran and what was learnt about the machine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Report {
    /// [`SCHEMA`].
    pub schema: u32,
    /// When the run started, Unix time in milliseconds.
    pub started_unix_ms: u64,
    /// How long it took, ms.
    pub duration_ms: u64,
    /// The checks, in the order they ran.
    #[serde(default)]
    pub checks: Vec<Check>,
    /// The machine's facts.
    #[serde(default)]
    pub facts: Facts,
}

impl Report {
    /// The worst status of any check (`Ok` without checks; skipped checks count as `Ok`).
    pub fn status(&self) -> Status {
        self.checks
            .iter()
            .map(|c| c.status)
            .filter(|s| *s != Status::Skipped)
            .max()
            .unwrap_or(Status::Ok)
    }

    /// The checks that failed.
    pub fn problems(&self) -> usize {
        self.count(Status::Failed)
    }

    /// The checks with a warning.
    pub fn warnings(&self) -> usize {
        self.count(Status::Warning)
    }

    fn count(&self, s: Status) -> usize {
        self.checks.iter().filter(|c| c.status == s).count()
    }

    /// The check with this id (and subject, if given), if it ran.
    pub fn check(&self, id: &str, subject: Option<&str>) -> Option<&Check> {
        self.checks
            .iter()
            .find(|c| c.id == id && (subject.is_none() || c.subject.as_deref() == subject))
    }
}

/// What the checks learnt about the machine; `None`/empty where a group didn't run or the
/// system doesn't say. Fields missing from a report (an older or newer version's) read as
/// their defaults, here and in the other facts.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Facts {
    /// The machine's host name.
    pub host: String,
    /// `linux`, `windows`, `macos`…
    pub os: String,
    /// `x86_64`, `aarch64`…
    pub arch: String,
    /// The network interfaces (loopback left out).
    pub interfaces: Vec<InterfaceFact>,
    /// A default or multicast route in the routing table (Linux only).
    pub multicast_route: Option<bool>,
    /// The system's mDNS responder, if one runs (`avahi`).
    pub mdns_responder: Option<String>,
    /// mDNS service types seen on the network (`None`: not looked).
    pub mdns_service_types: Option<usize>,
    /// Consumer devices announcing themselves (AirPlay, Chromecast…).
    pub consumer_devices: Vec<String>,
    /// The IDN Node.
    pub node: Option<NodeFact>,
    /// The site clock.
    pub clock: Option<ClockFact>,
    /// A firewall on this machine.
    pub firewall: Option<FirewallFact>,
    /// Finding sources.
    pub discovery: Option<DiscoveryFact>,
    /// Each source received.
    pub media: Vec<MediaFact>,
    /// The GPU and FFmpeg (`idn_ffmpeg::doctor::add`).
    pub gpu: Option<GpuFact>,
}

/// A network interface.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterfaceFact {
    /// Its name (`eth0`, `Ethernet 2`).
    pub name: String,
    /// Its IPv4 address.
    pub addr: Ipv4Addr,
    /// Connected and carrying.
    #[serde(default)]
    pub up: bool,
    /// A network card, not a virtual link (container bridge, VPN tunnel).
    #[serde(default)]
    pub physical: bool,
    /// A Wi-Fi card.
    #[serde(default)]
    pub wireless: bool,
    /// Its speed, Mbit/s, when known.
    pub speed_mbps: Option<u64>,
}

/// The IDN Node on this machine.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NodeFact {
    /// The Node answered.
    pub running: bool,
    /// Why not, when it didn't.
    pub error: Option<String>,
    /// The machine's device name as the Node has it.
    pub device_name: Option<String>,
    /// The Discovery Server it uses.
    pub discovery_server: Option<String>,
}

/// The site clock as the IDN Node keeps it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ClockFact {
    /// `master`, `slave`, `listening`, `faulty`, `off`, `machine` (no PTP: this machine's
    /// own clock) or `error`.
    pub state: String,
    /// A slave within the limit for 10 s.
    pub locked: bool,
    /// Site time can be trusted (master, locked slave, or the machine's own clock).
    pub usable: bool,
    /// The grandmaster's identity.
    pub grandmaster: String,
    /// The offset from the master, ns (always finite: 0 when not known).
    pub offset_ns: f64,
    /// The path delay to the master, ns (always finite: 0 when not known).
    pub delay_ns: f64,
}

/// A firewall on this machine.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FirewallFact {
    /// One is on (`None`: couldn't tell).
    pub active: Option<bool>,
    /// What runs: `ufw`, `firewalld`, `windows:public`, `windows:private`,
    /// `windows:domain` (each Windows Firewall profile that is on).
    pub names: Vec<String>,
}

/// Finding sources.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DiscoveryFact {
    /// The Discovery Server asked, if any (else mDNS).
    pub server: Option<String>,
    /// The sources found.
    pub sources: Vec<SourceFact>,
}

/// A source found.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SourceFact {
    /// `HOST (name)`.
    pub name: String,
    /// Its address, if it resolved.
    pub addr: Option<String>,
    /// Its groups.
    pub groups: Vec<String>,
    /// Its port accepted a connection.
    pub reachable: bool,
    /// It greeted like a video source.
    pub greeted: bool,
    /// The time to connect, ms.
    pub connect_ms: Option<u64>,
}

/// One source received.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaFact {
    /// `HOST (name)`.
    pub name: String,
    /// It connected.
    pub connected: bool,
    /// Why not.
    pub error: Option<String>,
    /// Pictures a second.
    pub frames_per_s: f64,
    /// Video, Mbit/s.
    pub video_mbps: f64,
    /// Audio, Mbit/s.
    pub audio_mbps: f64,
    /// Pictures that didn't decode.
    pub decode_errors: u64,
    /// How the video came (`video via quic`…).
    pub via: Vec<String>,
    /// Round trip, ms (IDN sources).
    pub rtt_ms: Option<f64>,
    /// Encrypted (asked only with a passphrase or site trust).
    pub encrypted: Option<bool>,
}

/// The GPU and FFmpeg.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GpuFact {
    /// The GPU's name, when known.
    pub name: Option<String>,
    /// The hardware encoders: `(codec, backend)`, e.g. `("H.264", "VA-API")`.
    pub encoders: Vec<(String, String)>,
    /// The CPU's encoders.
    pub cpu_encoders: Vec<(String, String)>,
    /// The codecs FFmpeg decodes.
    pub decoders: Vec<String>,
    /// The GPU decoder (`VA-API`, `NVDEC`, `D3D11VA`), if one opened.
    pub hw_decoder: Option<String>,
}

/// What to check and how long to take.
#[derive(Debug, Clone)]
pub struct Options {
    /// The groups to run (`None`: all of [`Group::ALL`]; [`Group::Media`] then only when
    /// a source is named).
    pub groups: Option<Vec<Group>>,
    /// The interface to search on (an IPv4 address of this machine; `None`: all).
    pub interface: Option<Ipv4Addr>,
    /// The Discovery Server (`HOST[:PORT]`); `None`: the IDN Node's, else mDNS.
    pub discovery_server: Option<String>,
    /// Ask the machine's IDN Node (its Discovery Server, the site clock). Default on.
    pub use_node: bool,
    /// The name this program gives the IDN Node. Default `idn-doctor`.
    pub app_name: String,
    /// A connection to the IDN Node to ask (with [`use_node`](Self::use_node)); `None`:
    /// the run opens its own with [`Node::probe`](crate::node::Node::probe), which leaves
    /// the calling program's state alone. A program that has looked already (for the
    /// Discovery Server, say) passes its connection here so the Node is asked once.
    pub node: Option<Arc<crate::node::Node>>,
    /// How long to look for sources. Default 4 s.
    pub discovery_time: Duration,
    /// How long to listen for the network's mDNS service types (the shared-network
    /// check). Default 2 s.
    pub service_types_time: Duration,
    /// How long to wait for each source's port. Default 2 s.
    pub connect_timeout: Duration,
    /// How long a media test waits to connect. Default 10 s.
    pub media_connect_timeout: Duration,
    /// How long a media test measures (from a second after the first picture; at least
    /// 3 s). Default 4 s.
    pub media_time: Duration,
    /// Sources to receive (`HOST (name)`).
    pub test: Vec<String>,
    /// Receive every source found.
    pub test_all: bool,
    /// Encryption for the media tests (a passphrase or site trust); `None`: none.
    pub secure: Option<crate::secure::SecureConfig>,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            groups: None,
            interface: None,
            discovery_server: None,
            use_node: true,
            app_name: "idn-doctor".into(),
            node: None,
            discovery_time: Duration::from_secs(4),
            service_types_time: Duration::from_secs(2),
            connect_timeout: Duration::from_secs(2),
            media_connect_timeout: Duration::from_secs(10),
            media_time: Duration::from_secs(4),
            test: Vec::new(),
            test_all: false,
            secure: None,
        }
    }
}

impl Options {
    /// Whether this group runs.
    pub fn runs(&self, g: Group) -> bool {
        match &self.groups {
            Some(list) => list.contains(&g),
            None => g != Group::Media || self.test_all || !self.test.is_empty(),
        }
    }
}

/// What [`run_with`] reports while it runs.
#[derive(Debug, Clone, Copy)]
pub enum Progress<'a> {
    /// A group starts: `index` of `total` groups that run.
    Group {
        /// The group.
        group: Group,
        /// Its place, from 0.
        index: usize,
        /// How many run.
        total: usize,
    },
    /// A check is done.
    Check(&'a Check),
}

#[cfg(test)]
mod tests;
