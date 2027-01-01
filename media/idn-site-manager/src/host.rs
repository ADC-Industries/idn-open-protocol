//! The Site Manager hosted in a program (roadmap: IDN as a server and libraries, the
//! UI in the client): the site authority, the discovery server, the Site Manager's API on the
//! network, the site on mDNS, the authority's events and the link component
//! ([`Config::link`]: machines from outside, the `/api/…` API on HTTP, one broker with the
//! API's), started with [`start`] and stopped with its [`Handle`]. The `idn discovery-server` command and the `idn-site-manager` program
//! (as the Node runs it) are its command line around this.

pub use crate::backups::Staged;
pub use crate::host_api::{
    ApiKeyInfo, Caller, DeviceHealth, DeviceMachine, DeviceProblem, DeviceService, SiteEvent,
    SiteEventEntry, SiteEvents,
};
pub use idn_authority::KeyRequest;
use idn_authority::{Authority, AuthorityConfig, AuthorityEvent};
use idn_common::sync::LockOk as _;
use idn_open_protocol::discovery::DiscoveryServer;
use idn_open_protocol::discovery::site::SiteAnnouncer;
pub use idn_open_protocol::trust::KeyGrant;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

mod events;
/// A membership's files of site `site` set aside in `dir/old-site-SITE/` (its identity,
/// `device.key`, stays): the next start joins anew.
fn set_aside_site(dir: &std::path::Path, site: &str) -> io::Result<()> {
    let old = dir.join(format!("old-site-{site}"));
    std::fs::create_dir_all(&old)?;
    for f in ["ca.crt", "device.crt", "crl.der", "lan.crt", "options.xml"] {
        match std::fs::rename(dir.join(f), old.join(f)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;

use events::*;

mod handle;
mod services;
mod startup;
pub use handle::{EventsReader, Handle, PARTS_MOST, STORE_ANSWER_MOST, STORE_CLOSE_MOST};
use services::*;
#[cfg(test)]
use startup::*;
pub(crate) use startup::{
    CommandLineFollow, follow_password, look_at_marks, not_followed, open_authority,
    take_password_note,
};
pub use startup::{start, start_existing};

/// How a program starts the Site Manager ([`start`]).
#[derive(Clone)]
pub struct Config {
    /// Its folder: the site's keys, users, templates, audit, saved routes (§N.11).
    pub dir: PathBuf,
    /// The site's passphrase: any machine that knows it joins by itself, with no window, code
    /// or person asked. `None` (as most sites want it): a machine needs a code, a token or
    /// approval. It does not encrypt the site's keys, which only the folder's permissions
    /// protect, with or without it. At least 8 characters
    /// (`idn_open_protocol::secure::MIN_PASSPHRASE`; a shorter one fails the start): someone
    /// listening on the network can try words against it at their leisure. Once a machine is
    /// removed from the site it lets nobody in until it is changed.
    pub passphrase: Option<String>,
    /// The discovery server's port (`idn_open_protocol::discovery::ds::DEFAULT_PORT`).
    pub discovery_port: u16,
    /// Where machines reach the discovery server besides this machine's own addresses: a
    /// container's published port, an address forwarded here. A machine follows the site to
    /// an address announced for it only when it is this machine's own or one of these
    /// (`idn_authority::Authority::set_public_addresses`). Empty: none.
    pub discovery_public: Vec<std::net::SocketAddr>,
    /// The Site Manager's API on the network (HTTPS, its own certificate), on this port;
    /// `None`: none (a host that serves its own). `Some(0)`: a free port the system picks
    /// ([`Handle::api`] says which). No other port is ever tried: when this one can't be
    /// bound (another program has it), [`start`] still succeeds (the site runs, as a
    /// service must not stop and start again over it), but without the API:
    /// [`Handle::api`] is `None` and [`Handle::api_error`] says why (the line is also said).
    pub api_port: Option<u16>,
    /// The site announced on mDNS (machines find it without its address).
    pub announce: bool,
    /// A new site (no machine yet) opens its window for machines this long at the start
    /// (the Node's own machine is the first to ask).
    pub open_new_site: Option<Duration>,
    /// The site password, set at the start (one refused, too short, is said and the site
    /// keeps its own); one stored that can't be read is replaced.
    pub password: Option<String>,
    /// A backup restored just before (its folder replaced): this machine's certificate is
    /// made from the restored keys for its Node.
    pub restored: bool,
    /// This machine: its device key's SPKI (hex) and its name
    /// (`idn_node::host::device_spki_hex`), for its certificate after a restore, and (given
    /// here) at a start where the site never had it, so its Node is in the site with no
    /// code or approval (the Node told this Site Manager's folder: `idn_node::host::Config::
    /// own_site_manager`). Its own members never stop a restore. `None`: from
    /// `IDN_SITE_HOST_SPKI` / `IDN_SITE_HOST_NAME` (as the Node sets them for the Site
    /// Manager it runs), after a restore only.
    pub host: Option<(String, String)>,
    /// The endpoint of this machine's IDN Node, when it isn't where programs look by
    /// themselves (`idn_node::host::Config::endpoint` of a Node in the same program): given
    /// as `IDN_NODE` to the programs the Site Manager runs (the site media gateway, Voice's
    /// feeds). `None`: the link server's own ([`crate::link::server::Config::node`]), else
    /// as this program's environment says.
    pub node: Option<String>,
    /// IDN Voice (§SM.12): one per Site Manager, its HTTPS on
    /// [`voice_https`](Self::voice_https) and at `/voice` on the link component's HTTP port
    /// when that runs.
    pub voice: bool,
    /// Voice (with [`voice`](Self::voice) or [`messaging`](Self::messaging) on) runs in a
    /// program of its own, `idn-voice-server`, on this Site Manager's folder: talks, calls and
    /// phones stay while this one restarts. Its ports, link and recordings are that program's
    /// settings; this one answers what it asks of the site, and tells phones where it is
    /// ([`Handle::voice_info`]).
    pub voice_elsewhere: bool,
    /// Voice's HTTPS address: `Some(None)` none, `Some(Some(a))` that one (its port 0: a free
    /// one, [`Handle::voice_port`] says which). `None`: `IDN_VOICE_HTTPS`, else the API's port
    /// + 1 on every address (29203 beside the default 29202, and without the API).
    pub voice_https: Option<Option<std::net::SocketAddr>>,
    /// Text messages in it: `None` as `voice`. `Some(true)` with `voice` off: Voice runs with
    /// messages alone. Neither on: it doesn't run ([`voice_options`](Self::voice_options)).
    pub messaging: Option<bool>,
    /// IDN's programs folder (`idn-codec`, `rclone`, …) when it isn't the host program's
    /// own; one for the whole process, set before anything here looks for a program (Voice
    /// looks for `idn-codec` once, as it starts). The same folder as a Node in the process
    /// has (`idn_node::host::Config::programs_dir`), whichever starts first: another one
    /// than is set already, or one that isn't there, fails the start. `None`: as it is.
    pub programs_dir: Option<PathBuf>,
    /// The name its log lines start with (`[name] …`), to tell several Site Managers in one
    /// process apart; its link component's lines too, in place of that one's own
    /// ([`crate::link::server::Config::log_name`]). `None`: the link component's, when it
    /// runs and has one.
    pub log_name: Option<String>,
    /// The link component (§SM.2.5, idn-link.md): machines from outside over the link,
    /// and the `/api/…` API on HTTP, sharing this Site Manager's site authority, folder
    /// and MQTT broker; `None`: none.
    pub link: Option<LinkComponent>,
}

impl std::fmt::Debug for Config {
    /// Secrets never shown.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // (Every field named: a new one is weighed here.)
        let Self {
            dir,
            passphrase: _,
            discovery_port,
            discovery_public,
            api_port,
            announce,
            open_new_site,
            password: _,
            restored,
            host,
            node,
            voice,
            voice_elsewhere,
            voice_https,
            messaging,
            programs_dir,
            log_name,
            link,
        } = self;
        f.debug_struct("Config")
            .field("dir", dir)
            .field("passphrase", &idn_common::secret::hidden(&self.passphrase))
            .field("discovery_port", discovery_port)
            .field("discovery_public", discovery_public)
            .field("api_port", api_port)
            .field("announce", announce)
            .field("open_new_site", open_new_site)
            .field("password", &idn_common::secret::hidden(&self.password))
            .field("restored", restored)
            .field("host", host)
            .field("node", node)
            .field("voice", voice)
            .field("voice_elsewhere", voice_elsewhere)
            .field("voice_https", voice_https)
            .field("messaging", messaging)
            .field("programs_dir", programs_dir)
            .field("log_name", log_name)
            .field("link", link)
            .finish()
    }
}

impl Config {
    /// A Site Manager in folder `dir` with nothing more asked for: the discovery server on
    /// its default port and the site announced on mDNS; no API on the network, no link
    /// component, no Voice, no password set, the machine's certificate left to its Node. Give
    /// what a program wants over it (`Config { api_port: Some(PANEL_PORT), ..Config::new(dir) }`):
    /// a field added later then needs no change there.
    pub fn new(dir: impl Into<PathBuf>) -> Config {
        Config {
            dir: dir.into(),
            passphrase: None,
            discovery_port: idn_open_protocol::discovery::ds::DEFAULT_PORT,
            discovery_public: Vec::new(),
            api_port: None,
            announce: true,
            open_new_site: None,
            password: None,
            restored: false,
            host: None,
            node: None,
            voice: false,
            voice_elsewhere: false,
            voice_https: None,
            messaging: None,
            programs_dir: None,
            log_name: None,
            link: None,
        }
    }

    /// What Voice is started with: each option sets the site's switch (`voice_on`,
    /// `messaging_on`) only where it differs from the last start's, so a switch changed
    /// while Voice ran stays as it is over a restart.
    pub fn voice_options(&self) -> idn_voice::model::StartOptions {
        idn_voice::model::StartOptions {
            voice: self.voice,
            messaging: self.messaging,
        }
    }

    /// The name the Site Manager's log lines start with: its own ([`Config::log_name`]),
    /// else its link component's ([`crate::link::server::Config::log_name`]), when it runs
    /// and has one.
    pub(crate) fn log_name(&self) -> Option<String> {
        self.log_name
            .clone()
            .or_else(|| self.link.as_ref().and_then(|l| l.server.log_name.clone()))
    }

    /// The Node's endpoint for the programs it runs ([`Config::node`]).
    pub(crate) fn node_endpoint(&self) -> Option<String> {
        let link = || self.link.as_ref().and_then(|l| l.server.node.clone());
        self.node.clone().or_else(link)
    }
}

/// How the link component runs inside the Site Manager ([`Config::link`]).
#[derive(Clone)]
pub struct LinkComponent {
    /// Its HTTP address (`/healthz`, `/idn/link`, `/api/…`, `/mqtt`, `/voice`):
    /// `IDN_HTTP`, 0.0.0.0:8080 by default; what a tunnel points at.
    pub http: std::net::SocketAddr,
    /// The application's API key for `/api/…` (`Authorization: Bearer …`). A blank one is
    /// refused ([`Handle::link_error`]).
    pub api_key: String,
    /// The rest: QUIC, the addresses tokens give machines, STUN, port mapping, the
    /// broker's TCP port when the Site Manager has no API to keep it, commands over MQTT.
    /// Its `data_dir` is the Site Manager's ([`Config::dir`]), whatever it says here; its
    /// site authority, store, users, event log and update manager are the Site
    /// Manager's too. What it says as `node` counts only where [`Config::node`] says
    /// nothing, its `listen.discovery` is this Site Manager's discovery server, and an
    /// `endpoint` (a Site Manager that is an application's own endpoint) runs on its own
    /// only: [`start`] refuses one given here.
    pub server: crate::link::server::Config,
}

impl LinkComponent {
    /// The link component on HTTP address `http`, with the application's `api_key`, and
    /// `server` as it is by default: no QUIC, no address tokens could give machines (its
    /// `listen.public_urls` and `door`).
    pub fn new(http: std::net::SocketAddr, api_key: impl Into<String>) -> LinkComponent {
        LinkComponent {
            http,
            api_key: api_key.into(),
            server: crate::link::server::Config::default(),
        }
    }
}

impl std::fmt::Debug for LinkComponent {
    /// Secrets never shown.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // (Every field named: a new one is weighed here.)
        let Self {
            http,
            api_key: _,
            server,
        } = self;
        f.debug_struct("LinkComponent")
            .field("http", http)
            .field("api_key", &idn_common::secret::Hidden)
            .field("server", server)
            .finish()
    }
}

/// The link component running: its own runtime, its Site Manager side and its HTTP
/// server's stop.
struct LinkRunning {
    /// (Dropped first: its tasks go, then the last handle below.)
    rt: idn_common::runtime::OwnedRuntime,
    sm: crate::link::server::SiteManager,
    http: Option<std::net::SocketAddr>,
    http_stop: Option<tokio::sync::watch::Sender<bool>>,
}

/// The most the link's own stop takes: its links closed and its store settled.
const LINK_SHUTDOWN_MOST: Duration = Duration::from_secs(4);

impl LinkRunning {
    /// Its links closed and its store settled ([`LINK_SHUTDOWN_MOST`] at most), then its
    /// HTTP server, then its runtime. Inside an async context (an embedder's runtime,
    /// where nothing may block on another runtime) the stop runs on a thread of its own
    /// that keeps the runtime until the stop is done, and is waited for either way, so a
    /// start right after finds the port and the store free: on a multi-thread runtime
    /// joined (the task moved off its worker meanwhile); on a current-thread one, where
    /// that can't be done, waited for on this thread, the stop's own most and the
    /// runtime's [`idn_common::runtime::SHUTDOWN_WAIT`] at most, and said when it took
    /// longer.
    fn stop(mut self) {
        let sm = self.sm.clone();
        let name = sm.log_name();
        let http_stop = self.http_stop.take();
        let stopping = async move {
            // (As a task of its own: a step that blocks, a lock held by a thread in a call
            // to the store, then holds up a worker, not this wait's clock.)
            let ending = tokio::spawn(async move { sm.shutdown().await });
            let _ = tokio::time::timeout(LINK_SHUTDOWN_MOST, ending).await;
            if let Some(tx) = http_stop {
                let _ = tx.send(true);
            }
        };
        let Ok(outer) = tokio::runtime::Handle::try_current() else {
            self.rt.block_on(stopping);
            return;
        };
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let t = std::thread::Builder::new()
            .name("idn-sm-link-stop".into())
            .spawn(move || {
                self.rt.block_on(stopping);
                // Outside any runtime here: dropped with its tasks given their 1 s.
                drop(self);
                let _ = done_tx.send(());
            });
        match t {
            Ok(t) if outer.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
                tokio::task::block_in_place(|| {
                    let _ = t.join();
                });
            }
            Ok(_) => {
                // (A thread that ended without sending, by a panic, ends the wait too.)
                let most = LINK_SHUTDOWN_MOST
                    + idn_common::runtime::SHUTDOWN_WAIT
                    + Duration::from_secs(1);
                if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = done_rx.recv_timeout(most)
                {
                    crate::link::server::log_as(
                        name.as_deref(),
                        &format!(
                            "site manager: the link's stop took longer than {} s; going on",
                            most.as_secs()
                        ),
                    );
                }
            }
            Err(e) => crate::link::server::log_as(
                name.as_deref(),
                &format!("site manager: the link's stop thread didn't start: {e}"),
            ),
        }
    }
}
