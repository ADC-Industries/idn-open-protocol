//! The framework under a host application's IDN plugin: what an OBS Studio plugin (or
//! another host's) does that is not the host's own API. A source side receives an IDN or
//! NDI-Compatible source and hands its pictures and sound to the host, with tally back to
//! the sender; an output side takes the host's rendered pictures and sound and sends them
//! as an IDN output, its clock mapped to IDN timestamps; a routed side is a receiver on
//! the IDN Node that plays what is routed to it. The settings, their defaults and the
//! network configuration are here too.
//!
//! No host's types or calls are in this crate: the host's own layer turns its frames,
//! sound, settings and clock into the plain types here and back (see `README.md`).
//! `media/idn-obs` is such a layer for OBS Studio.

use idn_common::sync::LockOk as _;
use std::sync::{Arc, Mutex, OnceLock};

pub mod frame;
pub mod gpu;
pub mod output;
pub mod output_page;
pub mod routed;
pub mod settings;
pub mod shq_choice;
pub mod source;

pub use frame::{
    AudioFrame, ColorSpace, FrameFormat, PixelFormat, PlaneRef, Range, ToneMap, Transfer,
    VideoFrame,
};
pub use output::{OutputFormat, OutputSide};
pub use routed::{AudioSink, RoutedSide};
pub use settings::{
    NetSettings, OutputSettings, RoutedSettings, SettingsRead, SourceSettings, Timing, Value, keys,
};
pub use source::{SourceSide, SourceSink, Tally, TallyHandle};

/// A log line's level.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Info,
    Warning,
}

/// What the kit knows of its host, given once at load ([`init`]).
#[derive(Debug, Clone, Copy)]
pub struct Host {
    /// The host's short name: the default receiver and output names ("OBS", "OBS
    /// Camera 1"), the routed receiver's mixer, and the log's wording.
    pub name: &'static str,
    /// The program's name the IDN Node is told ("OBS Studio").
    pub app: &'static str,
    /// Where the kit's log lines go.
    pub log: fn(Level, &str),
    /// The host's monotonic clock, nanoseconds: the time base of the frames and sound
    /// it hands to an output, and of the routed side's blocks.
    pub clock_ns: fn() -> u64,
}

/// Until [`init`]: lines to stderr, a clock of the kit's own.
static DEFAULT_HOST: Host = Host {
    name: "Host",
    app: "IDN plugin",
    log: stderr_log,
    clock_ns: own_clock_ns,
};

static HOST: OnceLock<Host> = OnceLock::new();

/// Tells the kit about its host, once, before any source or output starts. `false`
/// when it was told already (the first stays).
pub fn init(host: Host) -> bool {
    HOST.set(host).is_ok()
}

/// The host as given to [`init`].
pub fn host() -> &'static Host {
    HOST.get().unwrap_or(&DEFAULT_HOST)
}

fn stderr_log(level: Level, msg: &str) {
    eprintln!("[idn-plugin-kit] {level:?}: {msg}");
}

fn own_clock_ns() -> u64 {
    static T0: OnceLock<std::time::Instant> = OnceLock::new();
    T0.get_or_init(std::time::Instant::now).elapsed().as_nanos() as u64
}

/// One line into the host's log.
pub fn log(level: Level, msg: &str) {
    (host().log)(level, msg);
}

pub(crate) fn info(msg: &str) {
    log(Level::Info, msg);
}

pub(crate) fn warn(msg: &str) {
    log(Level::Warning, msg);
}

/// The machine's IDN Node, connected once per process (spec/extensions/idn-node.md
/// §N.5); asked again on each use until one answers.
pub fn node() -> Option<Arc<idn_open_protocol::node::Node>> {
    static NODE: Mutex<Option<Arc<idn_open_protocol::node::Node>>> = Mutex::new(None);
    let mut h = NODE.lock_ok();
    if h.is_none() {
        match idn_open_protocol::node::Node::connect(host().app) {
            Ok(x) => {
                info(&format!(
                    "IDN Node: using {}'s site identity ({:?})",
                    x.device_name(),
                    x.enrollment().state()
                ));
                *h = Some(Arc::new(x));
            }
            Err(e) => info(&format!("IDN Node: not used ({e})")),
        }
    }
    h.clone()
}

/// What a source or output connects with: encryption, the `link/1` identity and the
/// Discovery Server; from the IDN Node when `use_node` and one runs, else from the fields.
pub struct NetConfig {
    pub secure: Option<idn_open_protocol::secure::SecureConfig>,
    pub link: Option<idn_open_protocol::link::LinkConfig>,
    pub server: Option<String>,
}

/// What `net` (a source's or output's settings) connects with, as `name` in `role`.
pub fn net_config(
    net: &NetSettings,
    name: &str,
    role: idn_open_protocol::trust::DeviceRole,
) -> NetConfig {
    let server = net.server.as_deref();
    if net.use_node
        && let Some(h) = node()
    {
        let node_server = h
            .status()
            .ok()
            .and_then(|s| s.attr("server").map(str::to_owned))
            .filter(|s| !s.is_empty());
        return NetConfig {
            secure: Some(h.secure_config()),
            link: Some(h.link_config()),
            server: server.map(str::to_owned).or(node_server),
        };
    }
    NetConfig {
        secure: secure_config(
            net.passphrase.as_deref(),
            server,
            net.trust_dir.as_deref(),
            name,
            role,
        ),
        link: None,
        server: server.map(str::to_owned),
    }
}

/// The encryption from the fields: a passphrase (`secure/1`) and/or site trust through a
/// Discovery Server and a trust directory (`secure/2`). `None` when neither is set.
pub fn secure_config(
    passphrase: Option<&str>,
    server: Option<&str>,
    trust_dir: Option<&str>,
    name: &str,
    role: idn_open_protocol::trust::DeviceRole,
) -> Option<idn_open_protocol::secure::SecureConfig> {
    use idn_open_protocol::secure::SecureConfig;
    if let (Some(dir), Some(server)) = (trust_dir, server) {
        match idn_open_protocol::trust::Enrollment::start(
            idn_open_protocol::trust::EnrollmentConfig {
                discovery_server: server.to_owned(),
                state_dir: dir.into(),
                name: name.to_owned(),
                role,
                passphrase: passphrase.map(str::to_owned),
            },
        ) {
            Ok(e) => return Some(SecureConfig::with_site(e)),
            Err(e) => warn(&format!("site trust: {e}; using the passphrase only")),
        }
    }
    let p = passphrase?;
    match SecureConfig::new(p) {
        Ok(c) => Some(c),
        Err(e) => {
            warn(&format!("passphrase: {e}; not encrypting"));
            None
        }
    }
}

/// Translates the host's clock ([`Host::clock_ns`], monotonic) to IDN's timestamps
/// (100 ns since the Unix epoch) by the two clocks' relation, read side by side, so that
/// a frame's timestamp is the time it was rendered or captured, in wall-clock terms,
/// whatever the pipeline's delay before it reaches the plugin. Picture and sound are
/// translated alike, so they leave with the relation the host gave them (pinning the
/// first frame to its arrival time put every timestamp 80 ms ahead).
pub struct ClockMap {
    /// wall (100 ns) − monotonic (100 ns), refreshed now and then (the clocks drift).
    offset: i64,
    measured: std::time::Instant,
}

impl Default for ClockMap {
    fn default() -> Self {
        Self::new()
    }
}

impl ClockMap {
    pub fn new() -> Self {
        ClockMap {
            offset: Self::measure(),
            measured: std::time::Instant::now(),
        }
    }

    fn measure() -> i64 {
        let mono = (host().clock_ns)() as i64 / 100;
        idn_open_protocol::api::timestamp_now() - mono
    }

    /// The IDN timestamp of host time `host_ns`.
    pub fn map(&mut self, host_ns: u64) -> i64 {
        if self.measured.elapsed() > std::time::Duration::from_secs(10) {
            self.offset = Self::measure();
            self.measured = std::time::Instant::now();
        }
        (host_ns / 100) as i64 + self.offset
    }
}

/// Sets the library's pool from a source's or output's video threads (0 leaves it).
pub fn apply_threads(n: usize) {
    if n > 0 && n != idn_open_protocol::worker_threads() {
        idn_open_protocol::set_worker_threads(n);
        info(&format!("video threads: {n}"));
    }
}

/// The longest wait between tries to open a source's input (`IDN_INPUT_OPEN_RETRY_S`,
/// seconds, at least 1; default 30).
pub fn input_retry_max() -> std::time::Duration {
    let s = idn_common::switches::value("IDN_INPUT_OPEN_RETRY_S")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(30);
    std::time::Duration::from_secs(s.max(1))
}

/// FFmpeg, probed once: decodes NDI|HX and `codec/1` pictures for the sources and
/// encodes for the outputs. No VA-API device is looked for off Linux.
pub fn ffmpeg() -> Arc<idn_ffmpeg::Ffmpeg> {
    static FF: OnceLock<Arc<idn_ffmpeg::Ffmpeg>> = OnceLock::new();
    FF.get_or_init(|| {
        #[cfg(target_os = "linux")]
        let ff = idn_ffmpeg::Ffmpeg::probe();
        #[cfg(not(target_os = "linux"))]
        let ff = idn_ffmpeg::Ffmpeg::probe_device(None);
        Arc::new(ff)
    })
    .clone()
}

/// [`ffmpeg`] decoding as `choice` (one handle per choice, made once).
pub fn ffmpeg_decoding(choice: Option<idn_ffmpeg::DecoderChoice>) -> Arc<idn_ffmpeg::Ffmpeg> {
    use idn_ffmpeg::DecoderChoice as D;
    // No choice: the probed FFmpeg, which takes the machine's setting at each decoder.
    let Some(choice) = choice else {
        return ffmpeg();
    };
    static BY: OnceLock<[Arc<idn_ffmpeg::Ffmpeg>; 3]> = OnceLock::new();
    let all = BY.get_or_init(|| {
        let ff = ffmpeg();
        [D::Auto, D::Gpu, D::Software].map(|c| Arc::new(ff.with_decoder(c)))
    });
    all[match choice {
        D::Auto => 0,
        D::Gpu => 1,
        D::Software => 2,
    }]
    .clone()
}

/// The sources on the network, by name, after a look of `wait` (mDNS and the Discovery
/// Server): for a host's source picker.
pub fn find_sources(wait: std::time::Duration) -> Vec<String> {
    let opts = idn_open_protocol::discovery::BrowseOptions::default();
    match idn_open_protocol::discovery::browse(wait, &opts) {
        Ok(found) => found.iter().map(|s| s.name.clone()).collect(),
        Err(_) => Vec::new(),
    }
}
