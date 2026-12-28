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
pub use output::{OutputFormat, OutputSide, Started};
pub use routed::{AudioSink, RoutedSide};
pub use settings::{
    NetSettings, OutputSettings, RoutedSettings, SettingsRead, SourceSettings, Timing, Value, keys,
};
pub use source::{SoundSink, SourceSide, SourceSink, Tally, TallyHandle};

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
    type Known = (Option<Arc<idn_open_protocol::node::Node>>, String);
    static NODE: Mutex<Known> = Mutex::new((None, String::new()));
    let mut known = NODE.lock_ok();
    let (h, said) = &mut *known;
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
            // (Once for each reason: an output waiting for the Node asks again and again.)
            Err(e) => {
                let why = e.to_string();
                if *said != why {
                    info(&format!("IDN Node: not used ({why})"));
                    *said = why;
                }
            }
        }
    }
    h.clone()
}

/// What a source or output connects with: encryption, the `link/1` identity and the
/// Discovery Server; from the IDN Node when `use_node` and one runs, else from the fields.
pub struct NetConfig {
    pub secure: Option<idn_open_protocol::secure::SecureConfig>,
    pub link: Option<idn_open_protocol::link::LinkConfig>,
    /// The Discovery Server set for it; `None`: the Node's, followed with its encryption, else
    /// mDNS.
    pub server: Option<String>,
}

/// Why there is no [`NetConfig`] for some settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoNet {
    /// Encryption from the IDN Node was asked for, and the Node doesn't answer yet: to be
    /// tried again.
    Waiting(String),
    /// The settings can't be used as they are.
    Wrong(String),
}

impl std::fmt::Display for NoNet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (NoNet::Waiting(why) | NoNet::Wrong(why)) = self;
        f.write_str(why)
    }
}

/// What `net` (a source's or output's settings) connects with, as `name` in `role`.
///
/// Without encryption only where the settings say so: `use_node` off and the fields empty
/// (or the IDN Node turned off for the whole program, `IDN_NODE=off`). With `use_node` and
/// no Node answering, the fields are used if they are filled in; else the answer is
/// [`NoNet::Waiting`]. (It was no encryption at all, for as long as the output ran, when
/// the host started before the Node did.)
pub fn net_config(
    net: &NetSettings,
    name: &str,
    role: idn_open_protocol::trust::DeviceRole,
) -> Result<NetConfig, NoNet> {
    let h = net.use_node.then(node).flatten();
    let off = idn_open_protocol::node::endpoints().is_empty();
    net_config_with(net, h.as_deref(), off, name, role)
}

/// The Discovery Server of `net`: its own, else that of the Node that answered, if one did.
fn discovery_server(
    net: &NetSettings,
    node: Option<&idn_open_protocol::node::Node>,
) -> Option<String> {
    let nodes = || {
        node?
            .status()
            .ok()?
            .attr("server")
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    net.server.clone().or_else(nodes)
}

/// [`net_config`] with the Node that answered, if one did; `node_off`: the IDN Node is
/// turned off for the whole program.
fn net_config_with(
    net: &NetSettings,
    node: Option<&idn_open_protocol::node::Node>,
    node_off: bool,
    name: &str,
    role: idn_open_protocol::trust::DeviceRole,
) -> Result<NetConfig, NoNet> {
    let server = net.server.as_deref();
    if let Some(h) = node {
        return Ok(NetConfig {
            secure: Some(h.secure_config()),
            link: Some(h.link_config()),
            // (Its own only: the Node's goes with the encryption, and is followed.)
            server: net.server.clone(),
        });
    }
    let secure = secure_config(
        net.passphrase.as_deref(),
        server,
        net.trust_dir.as_deref(),
        name,
        role,
    )
    .map_err(NoNet::Wrong)?;
    if secure.is_none() && net.use_node && !node_off {
        return Err(NoNet::Waiting(
            "waiting for the IDN Node, whose encryption these settings ask for (turn the \
             IDN Node off in them to send unencrypted)"
                .into(),
        ));
    }
    Ok(NetConfig {
        secure,
        link: None,
        server: server.map(str::to_owned),
    })
}

/// The encryption from the fields: a passphrase (`secure/1`) and/or site trust through a
/// Discovery Server and a trust directory (`secure/2`). `None` when neither is set. One
/// that is set and can't be used is an error, never left out: whoever filled it in asked
/// for encryption.
pub fn secure_config(
    passphrase: Option<&str>,
    server: Option<&str>,
    trust_dir: Option<&str>,
    name: &str,
    role: idn_open_protocol::trust::DeviceRole,
) -> Result<Option<idn_open_protocol::secure::SecureConfig>, String> {
    use idn_open_protocol::secure::{SecureConfig, check_passphrase};
    if let Some(p) = passphrase {
        check_passphrase(p).map_err(|e| format!("passphrase: {e}"))?;
    }
    if let Some(dir) = trust_dir {
        let server = server.ok_or("site trust: a site trust directory needs a Discovery Server")?;
        // (Another machine's folder would hold this one's key, and opening it signs this
        // user in there.)
        if is_network_path(dir) {
            return Err("site trust: the trust directory must be on this machine".into());
        }
        return idn_open_protocol::trust::Enrollment::start(
            idn_open_protocol::trust::EnrollmentConfig {
                discovery_server: server.to_owned(),
                state_dir: dir.into(),
                name: name.to_owned(),
                role,
                passphrase: passphrase.map(str::to_owned),
            },
        )
        .map(|e| Some(SecureConfig::with_site(e)))
        .map_err(|e| format!("site trust: {e}"));
    }
    passphrase
        .map(|p| SecureConfig::new(p).map_err(|e| format!("passphrase: {e}")))
        .transpose()
}

/// Whether `path` names another machine's folder (`\\host\share`, `//host/share`, and
/// Windows' long forms of it).
pub fn is_network_path(path: &str) -> bool {
    let p = path.trim().replace('/', "\\");
    let Some(rest) = p.strip_prefix("\\\\") else {
        return false;
    };
    // (`\\?\C:\...` and `\\.\C:\...` are this machine's.)
    match rest
        .strip_prefix("?\\")
        .or_else(|| rest.strip_prefix(".\\"))
    {
        Some(long) => !long
            .get(1..2)
            .is_some_and(|c| c == ":" && long.as_bytes()[0].is_ascii_alphabetic()),
        None => true,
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

    /// (The host's clock read before and after the other, the closest pair of three: a
    /// thread put aside between two reads moved every stamp by as long.)
    fn measure() -> i64 {
        let read = |_| {
            let before = (host().clock_ns)() as i64;
            let wall = idn_open_protocol::api::timestamp_now();
            let after = (host().clock_ns)() as i64;
            (after - before, wall - (before + (after - before) / 2) / 100)
        };
        (0..3).map(read).min_by_key(|r| r.0).map_or(0, |r| r.1)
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

/// The sources on the network, by name, for a host's source picker: those a source with the
/// settings `net` can find. With a Discovery Server (theirs, else the IDN Node's when they
/// use the Node) the ones registered there, else the ones mDNS finds in `wait`; at most
/// `wait` for either. An error when they can't be asked, a server that doesn't answer in
/// time included.
///
/// (It asked mDNS alone, which senders with a Discovery Server don't announce on: the list
/// was empty at such a site.)
pub fn find_sources(wait: std::time::Duration, net: &NetSettings) -> std::io::Result<Vec<String>> {
    let node = net.use_node.then(node).flatten();
    find_on(wait, discovery_server(net, node.as_deref()))
}

/// [`find_sources`] on the Discovery Server `server`, or with mDNS.
fn find_on(wait: std::time::Duration, server: Option<String>) -> std::io::Result<Vec<String>> {
    use idn_open_protocol::discovery::{BrowseOptions, browse, ds};
    let found = match server {
        None => browse(wait, &BrowseOptions::default())?,
        Some(server) => {
            // (On a thread of its own: looking up the server's name and connecting to one
            // that is away take longer than a settings page may.)
            let (tx, rx) = std::sync::mpsc::channel();
            let asked = server.clone();
            std::thread::Builder::new()
                .name("idn-find-sources".into())
                .spawn(move || {
                    let _ = tx.send(
                        ds::server_addr(&asked).and_then(|addr| ds::query_sources(addr, wait)),
                    );
                })?;
            rx.recv_timeout(wait)
                .unwrap_or_else(|_| Err(std::io::ErrorKind::TimedOut.into()))
                .map_err(|e| {
                    std::io::Error::new(e.kind(), format!("Discovery Server {server}: {e}"))
                })?
        }
    };
    let mut names: Vec<String> = found.into_iter().map(|s| s.name).collect();
    names.sort_unstable();
    names.dedup();
    Ok(names)
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_open_protocol::discovery::{DiscoveryServer, ds, responder::Published};
    use std::time::Duration;

    /// The picker lists what is registered at the settings' Discovery Server, and says when
    /// that server isn't there.
    #[test]
    fn sources_at_the_discovery_server_are_found() {
        let server = DiscoveryServer::start(0).unwrap();
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], server.port()));
        let _registered = ds::SourceRegistration::start(
            addr,
            &Published {
                name: "PICKER (Cam 1)".into(),
                port: 15992,
                groups: vec!["public".into()],
                routing: false,
                idn_ext: None,
            },
        );
        let net = NetSettings {
            server: Some(addr.to_string()),
            ..Default::default()
        };
        idn_common::testing::wait_for("the source in the list", Duration::from_secs(10), || {
            find_sources(Duration::from_secs(1), &net)
                .is_ok_and(|names| names == ["PICKER (Cam 1)"])
        });
        let nobody = NetSettings {
            server: Some(format!("127.0.0.1:{}", idn_common::testing::test_port())),
            ..Default::default()
        };
        let e = find_sources(Duration::from_secs(1), &nobody).unwrap_err();
        assert!(
            e.to_string().starts_with("Discovery Server 127.0.0.1:"),
            "{e}"
        );
    }
}
