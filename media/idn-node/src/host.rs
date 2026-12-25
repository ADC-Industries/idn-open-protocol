//! The Node hosted in a process: its state folder and endpoint ([`Place`]), and the Node
//! run until stopped ([`serve`]). The `idn-node` program runs it as the machine's service
//! or a user's; a product that embeds IDN (the UI in the product) runs it in its own
//! process with [`start`], usually from [`Config::hosted`] (docs/MEDIA-API.md, "Embedding
//! the Node in a product"). One machine has one Node: before starting, [`running_node`]
//! tells whether one already answers, and [`start`] refuses with an error
//! [`already_running`] recognises.

use crate::NodeError;
use crate::server::NodeCore;
/// The host program's releases (it carries the Node, [`Config::product`]) installed by the
/// host: see [`crate::update::on_host_release`].
pub use crate::update::on_host_release;
use crate::{awake, ipc, panel, service};
use idn_common::sync::LockOk as _;
use idn_open_protocol::node;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// The running Node whose log [`library_line`] writes to (the last one started).
///
/// A process static, not the core's: the library's logger is one plain `fn(&str)` for
/// the whole process (`idn_common::log::set_logger`, set once), which can carry no core
/// of its own. Held weakly: a Node stopped isn't kept alive by it.
static LOG_CORE: std::sync::Mutex<Option<std::sync::Weak<NodeCore>>> = std::sync::Mutex::new(None);

/// A logger for a program that runs the Node alone (`idn-node run`; install it with
/// `idn_open_protocol::log::set_logger`): the library's lines (the link, the local MQTT
/// endpoint, the modules, the Site Manager's link) go into the Node's log beside its own,
/// on standard error before the Node has started. Without it they went nowhere. A host
/// program keeps its own logger.
pub fn library_line(m: &str) {
    let core = LOG_CORE
        .lock_ok()
        .as_ref()
        .and_then(std::sync::Weak::upgrade);
    match core {
        Some(c) => c.log(m),
        None => eprintln!("{m}"),
    }
}

/// Where the Node keeps its state and listens.
#[derive(Debug, Clone)]
pub struct Place {
    pub state: PathBuf,
    pub endpoint: String,
    /// The service's place (group-shared socket) rather than a user's (Unix only).
    #[cfg_attr(not(unix), allow(dead_code))]
    pub system: bool,
}

impl Place {
    pub fn system() -> Place {
        Place {
            state: service::system_state_dir(),
            endpoint: node::system_endpoint(),
            system: true,
        }
    }

    /// User mode; `state` and `endpoint` given on the command line take the place of the
    /// defaults (which need XDG_RUNTIME_DIR / USERNAME and a home directory).
    pub fn user(state: Option<PathBuf>, endpoint: Option<String>) -> std::io::Result<Place> {
        let endpoint = match endpoint {
            Some(e) => e,
            None => node::user_endpoint().ok_or_else(|| {
                std::io::Error::other(
                    "no user endpoint: XDG_RUNTIME_DIR (Linux) or USERNAME (Windows) is not set; give --endpoint",
                )
            })?,
        };
        if let Some(state) = state {
            return Ok(Place {
                state,
                endpoint,
                system: false,
            });
        }
        let state = Place::user_state_dir()
            .ok_or_else(|| std::io::Error::other("no user state directory; give --state"))?;
        Ok(Place {
            state,
            endpoint,
            system: false,
        })
    }

    /// A user's Node's state folder by default (`idn-node run --user` without `--state`):
    /// `%LOCALAPPDATA%\IDN Node` (Windows), `$XDG_STATE_HOME/idn-node` or
    /// `~/.local/state/idn-node`; `None` without those.
    pub fn user_state_dir() -> Option<PathBuf> {
        if cfg!(windows) {
            std::env::var_os("LOCALAPPDATA")
                .map(PathBuf::from)
                .map(|d| d.join("IDN Node"))
        } else {
            idn_common::paths::state_base().map(|d| d.join("idn-node"))
        }
    }
}

/// Runs the Node until `stop` fires (the service manager) or Ctrl+C, then sends the stop
/// notices of every output still alive ([`idn_open_protocol::shutdown::run_hooks`]).
/// `link`: as [`Config::link`] (`idn-node run --api-listen ADDR|off`).
pub async fn serve(
    place: Place,
    panel_port: Option<u16>,
    lan_port: Option<u16>,
    stop: Option<tokio::sync::oneshot::Receiver<()>>,
    link: Option<std::net::SocketAddr>,
) -> std::io::Result<()> {
    let cfg = Config {
        service: place.system,
        diagnostics: true,
        panel: true,
        panel_port,
        lan_panel_port: lan_port,
        link: link.is_some(),
        local_api: link,
        ..Config::hosted(place)
    };
    let r = serve_with(cfg, stop, None).await;
    // The process ends next (the service stopped by Windows' service manager, or Ctrl+C):
    // the stop notices of any output still alive go now, so other machines drop its
    // sources at once rather than in two minutes. (Not in `start`: a program hosting the
    // Node goes on running, with outputs of its own.) At most two seconds: a hook that
    // stalls doesn't keep the service stopping.
    let (tx, rx) = std::sync::mpsc::channel();
    let _ = std::thread::Builder::new()
        .name("idn-node-stop-notices".into())
        .spawn(move || {
            let _ = std::panic::catch_unwind(idn_open_protocol::shutdown::run_hooks);
            let _ = tx.send(());
        });
    let _ = rx.recv_timeout(std::time::Duration::from_secs(2));
    r
}

/// What [`start`] is told once the Node is up: it, and its panel's port.
type Ready = std::sync::mpsc::Sender<(Arc<NodeCore>, u16, Option<crate::link::handle::LinkHandle>)>;

/// What every way out of [`serve_with`] after its endpoint is taken undoes: the endpoint
/// (a socket file left behind), the Node's background work once it started, what this
/// process's senders and receivers read of it (the site clock, the machine's rate and video
/// settings), and the host as its carrier (an early error, an update
/// installed at the start or the panel's port taken skipped all of it).
struct Ending<'a> {
    place: &'a Place,
    core: Option<Arc<NodeCore>>,
}

impl Drop for Ending<'_> {
    fn drop(&mut self) {
        if let Some(core) = self.core.take() {
            core.set_panel_running(false);
            core.shutdown();
        }
        idn_open_protocol::node::clock::clear_here();
        idn_open_protocol::node::rate::clear_here();
        idn_open_protocol::node::video::clear_here();
        crate::update::clear_host();
        ipc::cleanup(self.place);
    }
}

/// Runs the Node as `cfg` says until `stop` fires (or Ctrl+C), telling `ready` once it
/// is up. (Its programs folder, `cfg.programs_dir`, is [`start`]'s to set.)
async fn serve_with(
    cfg: Config,
    stop: Option<tokio::sync::oneshot::Receiver<()>>,
    ready: Option<Ready>,
) -> std::io::Result<()> {
    let place = &cfg.place;
    // Its log and crash reports in its state directory; its own crash reports from before
    // join the programs' for the Site Manager (§N.16). (Process-wide: stderr and the panic
    // hook; a host program may keep its own.)
    if cfg.diagnostics {
        idn_open_protocol::diag::init_in("idn-node", &place.state.join("logs"));
    }
    // The endpoint first: with another Node on it, nothing of this one starts (its clock,
    // enrollment and ports were up before the refusal).
    let listener = ipc::listen(place)?;
    // From here, every way out cleans up (the endpoint; the core once it runs).
    let mut ending = Ending { place, core: None };
    // The host program as the Node's carrier: its releases offered here and installed by
    // it (idn-site-manager.md §SM.9). Set at every start: none for the `idn-node` program.
    // (After the endpoint is taken: a start refused leaves the running Node's as it is.)
    crate::update::set_host(
        cfg.product.clone(),
        cfg.release_key,
        cfg.product_version.clone(),
    );
    let crashes = place.state.join("crashes");
    for p in idn_open_protocol::diag::crash_reports() {
        if let Some(name) = p.file_name() {
            let _ = std::fs::create_dir_all(&crashes);
            if std::fs::copy(&p, crashes.join(name)).is_ok() {
                idn_open_protocol::diag::mark_reported(&p);
            }
        }
    }
    // How the carrier's last install went, and an update staged for this start handed to
    // the carrier (idn-site-manager.md §SM.9). The machine's service only when it is one
    // (every hosted Node counted as the service).
    let service = cfg.service;
    crate::update::at_start(&place.state, service);
    let core = NodeCore::start_as(&place.state, service)?;
    *LOG_CORE.lock_ok() = Some(Arc::downgrade(&core));
    ending.core = Some(core.clone());
    // The Site Manager the host runs beside it, before the link, the panel or the site
    // loop's next look can join or pick another site.
    if let Some((dir, server)) = &cfg.own_site_manager {
        core.set_own_site_manager(Some((dir.clone(), server.clone())));
    }
    core.set_auto_switch_override(cfg.auto_switch);
    // Ports given on the command line win for this run.
    if let Some(p) = cfg.panel_port {
        core.set_panel_port(p);
    }
    if let Some(p) = cfg.lan_panel_port {
        core.set_lan_port(p);
    }
    core.log(&format!("listening on {}", place.endpoint));
    // The link, the modules and the local API for programs (§N.44–§N.46). Never fatal:
    // the media services run without them.
    let link = match cfg.link {
        true => {
            let state = place.state.clone();
            let sites: Arc<dyn crate::link::sites::SiteStore> = core.clone();
            let name = Some(core.settings().name).filter(|n| !n.is_empty());
            let listen = cfg.local_api;
            // (The core's word on it, the one kept.)
            let service = core.runs_as_service();
            let cloud = core.cloud().clone();
            match tokio::task::spawn_blocking(move || {
                crate::link::service::start(&state, sites, name, listen, service, cloud)
            })
            .await
            {
                Ok(Ok(l)) => Some(l),
                Ok(Err(e)) => {
                    core.log(&format!("the link and its modules didn't start: {e}"));
                    None
                }
                Err(e) => {
                    core.log(&format!("the link and its modules didn't start: {e}"));
                    None
                }
            }
        }
        false => None,
    };
    // The SQL module's query states for the status's `<sql>` (§N.47.6.4).
    if let Some(l) = &link {
        core.set_sql_states(l.sql_reader());
    }
    // Direct links to sources on other machines of the site (idn-link.md §L.4.6).
    // (Every Node: one on the site's LAN, with no link, takes offers for its sources.)
    let direct = crate::link::direct::start(link.as_ref().map(|l| l.handle()));
    // As the Windows service: the session agent (`idn-session`, §N.12.2) kept running in
    // every session someone is logged on in, as that user. (Off Windows the desktop's
    // autostart starts it.)
    #[cfg(windows)]
    let _agents = service.then(|| {
        let helper = crate::link::service::session_helper();
        crate::link::session::HelperSupervisor::start_agents(
            crate::link::service::command_line(&helper),
            helper.env,
        )
    });
    let panel = match cfg.panel {
        true => Some(panel::Panel::start(core.clone())?),
        false => None,
    };
    let panel_port = panel.as_ref().map_or(0, |p| p.port());
    // Without one, no panel link handed out and none reported.
    core.set_panel_running(panel.is_some());
    if let Some(p) = &panel {
        // A free port asked for (0): the one it got, for the panel's links.
        if core.settings().panel_port == 0 {
            core.set_panel_port(p.port());
        }
        core.log(&format!("panel on http://127.0.0.1:{}/", p.port()));
    }
    if let Some(r) = ready {
        let _ = r.send((core.clone(), panel_port, link.as_ref().map(|l| l.handle())));
    }
    let ipc_core = core.clone();
    let ipc_task = tokio::spawn(async move { ipc::accept(listener, ipc_core).await });
    // The site link to another location and AES67 streams run here, with the service
    // (idn-remote.md X.12.1, idn-node.md §N.14.5): up at boot, no one logged in.
    let link_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    // The site link reaches the main site on the machine link, through this relay
    // (idn-node.md §N.14.2).
    let relay = link.as_ref().and_then(|l| {
        crate::link::site_relay::SiteLinkRelay::start(l.handle())
            .inspect_err(|e| core.log(&format!("the site link's relay didn't start: {e}")))
            .ok()
    });
    let link_thread = {
        let (core, stop, endpoint) = (core.clone(), link_stop.clone(), place.endpoint.clone());
        let relay_at = relay.as_ref().map(|r| (r.addr, r.token.clone()));
        std::thread::Builder::new()
            .name("idn-node-services".into())
            .spawn(move || node_services(core, stop, endpoint, relay_at))?
    };
    let stopped = async {
        match stop {
            Some(rx) => {
                let _ = rx.await;
            }
            // Ctrl+C, or (Unix) SIGTERM: a Node started by hand and stopped with `kill`
            // stops its services too, rather than leaving them running.
            #[cfg(unix)]
            None => match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            {
                Ok(mut term) => {
                    tokio::select! {
                        _ = tokio::signal::ctrl_c() => {}
                        _ = term.recv() => {}
                    }
                }
                Err(_) => {
                    let _ = tokio::signal::ctrl_c().await;
                }
            },
            #[cfg(not(unix))]
            None => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    };
    tokio::select! {
        _ = stopped => {}
        r = ipc_task => {
            if let Ok(Err(e)) = r {
                core.log(&format!("listener ended: {e}"));
            }
        }
    }
    core.log("stopping");
    // The link to the Site Manager closed first, properly: the machine is offline there
    // at once, not when the link times out.
    if let Some(l) = &link {
        l.close_link();
    }
    // The panels next: their ports free and their push channels ended once it returns.
    core.set_panel_running(false);
    drop(panel);
    link_stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = link_thread.join();
    drop(direct);
    // The link to the Site Manager, its modules and the local API for programs.
    drop(link);
    // The core's shutdown, the endpoint's cleanup, the clock and the rest cleared: `ending`.
    drop(ending);
    Ok(())
}

/// The services settings `s` name that this machine may run: with a Site Manager of the
/// hosting program's beside the Node (`hosted`), not the Node's own (the same ports, and
/// maybe the same folder).
fn services_here(
    s: &crate::server::Settings,
    hosted: bool,
) -> Vec<idn_node_support::bridges::Service> {
    let mut all = s.services();
    all.retain(|x| !(hosted && x.kind == "sitemanager"));
    all
}

/// Runs the services the Node runs itself (the site link, AES67 streams, its routers)
/// until `stop`, reporting how each is doing.
fn node_services(
    core: Arc<NodeCore>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    endpoint: String,
    relay: Option<(std::net::SocketAddr, String)>,
) {
    use crate::supervisor::Supervisor;
    use idn_node_support::bridges::{Runs, Service};
    use std::collections::BTreeMap;
    use std::sync::atomic::Ordering;
    // A bridge's messages in the log under its service's title (by its arguments).
    let titles: Arc<std::sync::Mutex<BTreeMap<Vec<String>, String>>> = Arc::default();
    let (log_core, log_titles) = (core.clone(), titles.clone());
    // The Site Manager's folder (§N.12).
    let site_manager_dir = core.site_manager_dir();
    let mut sup = Supervisor::idn()
        .env("IDN_NODE", &endpoint)
        .env("IDN_SITE_MANAGER_DIR", &site_manager_dir.to_string_lossy())
        // IDN Data's panel opens only with a token from this Node's.
        .env("IDN_DATA_PANEL_KEY", &core.data_panel_key())
        // This machine, for a restore of its Site Manager.
        .env("IDN_SITE_HOST_SPKI", &core.device_spki_hex())
        .env("IDN_SITE_HOST_NAME", &core.settings().name)
        // The site link's way to the main site: this Node's relay (idn-node.md §N.14.2).
        .env(
            "IDN_SITE_LINK_RELAY",
            &relay
                .as_ref()
                .map(|(a, _)| a.to_string())
                .unwrap_or_default(),
        )
        .env(
            "IDN_SITE_LINK_TOKEN",
            relay.as_ref().map_or("", |(_, t)| t.as_str()),
        )
        .log_to(move |args, l| {
            let t = log_titles
                .lock_ok()
                .get(args)
                .cloned()
                .unwrap_or_else(|| args.join(" "));
            log_core.log(&format!("{t}: {l}"));
        });
    let mut said: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut labels: BTreeMap<String, String> = BTreeMap::new();
    let mut awake = awake::Awake::default();
    // The Node's own Site Manager left off beside the hosting program's: said once.
    let mut said_hosted = false;
    // The routers run here too, in a thread of their own (§N.29).
    let routers = crate::routers::start(core.clone(), stop.clone())
        .inspect_err(|e| core.log(&format!("Routers: {e}")))
        .ok();
    while !stop.load(Ordering::Relaxed) {
        // A restore of this machine's Site Manager: its certificate from the restored keys.
        core.take_host_issued(&site_manager_dir);
        // And of the one the hosting program runs beside it, when it said which.
        core.take_own_issued();
        // What its programs have to copy, to whichever of the two there is.
        core.hand_over_folders();
        // The machine's rate worked out now, before the commands carry it (
        // at the start they had 48 kHz, then started again at the real rate).
        core.audio_rate();
        let hosted = core.has_hosted_site_manager();
        let settings = core.settings();
        if hosted && settings.sitemanager.on && !said_hosted {
            said_hosted = true;
            core.log(
                "site manager: [sitemanager] on is ignored: the program hosting this Node runs \
                 this machine's Site Manager",
            );
        }
        let all = services_here(&settings, hosted);
        let services: Vec<_> = all.iter().filter(|s| s.runs == Runs::Node).collect();
        let want: BTreeMap<String, Vec<String>> = services
            .iter()
            .filter(|s| s.on)
            .filter_map(|s| Some((s.id.clone(), s.args.clone()?)))
            .collect();
        if want != said {
            let label = |s: &Service| match s.kind {
                "sitelink" => "site link".to_owned(),
                "aes67_send" => format!("AES67 send {:?}", s.title),
                "aes67_recv" => format!("AES67 receive {:?}", s.title),
                "listen" => "listening on phones".to_owned(),
                _ => s.id.clone(),
            };
            for &s in &services {
                labels.insert(s.id.clone(), label(s));
            }
            for (id, args) in &want {
                if said.get(id) != Some(args) {
                    core.log(&format!("{}: idn {}", labels[id], args.join(" ")));
                }
            }
            for id in said.keys().filter(|id| !want.contains_key(*id)) {
                core.log(&format!("{}: off", labels.get(id).unwrap_or(id)));
            }
            *titles.lock_ok() = services
                .iter()
                .filter_map(|&s| Some((s.args.clone()?, label(s))))
                .collect();
            said = want.clone();
        }
        sup.supervise(&want.values().cloned().collect::<Vec<_>>());
        // Awake while any service or router runs, here or in someone's session (unless
        // turned off).
        let busy = settings.keep_awake
            && (core.routers_running() > 0
                || all
                    .iter()
                    .any(|s| s.on && s.args.is_some() && s.unsupported.is_none()));
        awake.hold(busy, &|l| core.log(l));
        core.set_node_services(
            want.iter()
                .filter_map(|(id, a)| Some((id.clone(), sup.state(a)?)))
                .collect(),
        );
        for _ in 0..20 {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
    sup.stop_all();
    if let Some(t) = routers {
        let _ = t.join();
    }
}

/// How a program hosting the Node starts it ([`start`]).
#[derive(Debug, Clone)]
pub struct Config {
    /// Its state folder and the endpoint IDN's programs reach it on ([`Place::system`] for
    /// the machine's, [`Place::user`] for a user's, or one of the host's own).
    pub place: Place,
    /// IDN's programs folder (`idn`, `idn-aoip`, …) when it isn't the host program's own:
    /// the services the Node runs are started from there. One for the process: a Site
    /// Manager hosted beside it is given the same (`idn_site_manager::host::Config::
    /// programs_dir`); another than is set already fails the start.
    pub programs_dir: Option<PathBuf>,
    /// The HTTP API's port, and its port on the network (default: the Node's settings').
    pub panel_port: Option<u16>,
    pub lan_panel_port: Option<u16>,
    /// It runs as the machine's IDN Node service (`idn-node`'s own unit or Windows
    /// service). Normally `place.system`.
    pub service: bool,
    /// The process's stderr copied into the Node's log and a panic hook writing crash
    /// reports (process-wide); false: the host program keeps its own.
    pub diagnostics: bool,
    /// The HTTP API (127.0.0.1, and on the network while its password is set or in a
    /// site); false: none (the host is the UI; [`Handle::panel_port`] is then 0).
    pub panel: bool,
    /// The host program's release product (`example-player`: a-z, 0-9 and -): the host
    /// carries this Node, the Site Manager offers it the host's signed releases
    /// (`managed_by`, source `host`) and [`crate::update::on_host_release`] installs them;
    /// `None`: the host takes no releases through IDN (offers refused).
    pub product: Option<String>,
    /// The public key the host's releases are signed with (the only key a release offered to it is checked against).
    pub release_key: Option<[u8; 32]>,
    /// The host program's own version (its releases' scheme). An install the Node handed
    /// to [`crate::update::on_host_release`] that hadn't returned when the process ended
    /// is decided at the next start by it: changed (or IDN's build changed), `done`; the
    /// same, `failed`. An offer of this version is refused (installed already).
    pub product_version: Option<String>,
    /// Remembered sites' auto-switch (idn-node.md §N.43.2) while this host runs the Node:
    /// `Some(false)` never switches by itself (a server whose screens mustn't move
    /// mid-service), `Some(true)` always may; `None`: the Node's setting
    /// `sites.auto_switch`.
    pub auto_switch: Option<bool>,
    /// The link to the Site Manager and the modules (idn-node.md §N.44); false: neither in
    /// this Node. With it, [`Handle::link`] gives the link in-process (idn-link.md §L.9.1).
    pub link: bool,
    /// The local API for the machine's programs (idn-node.md §N.46), with [`Config::link`],
    /// on this address, a loopback one ([`start`] refuses any other; `127.0.0.1:29208`,
    /// [`crate::link::service::listen_default`]); `None`: none, the host uses the link
    /// through [`Handle::link`] and nothing on the machine can enrol it through a port. Two
    /// Nodes on one machine (a user-mode Node beside the service's) need different
    /// addresses, or `None` for one of them.
    pub local_api: Option<std::net::SocketAddr>,
    /// The Site Manager this program runs beside the Node (`idn_site_manager::host`): its
    /// folder and the address this machine reaches its Discovery Server on (`HOST[:PORT]`),
    /// as [`Handle::set_own_site_manager`] takes them, said before anything of the Node
    /// can join or pick a site. Start the Node with it, then the Site Manager with this
    /// machine as its host ([`device_spki_hex`] and a name). `None`: none, or one started
    /// later ([`Handle::set_own_site_manager`] then). With one, the Node runs no Site Manager
    /// of its own (`[sitemanager] on` in its settings is ignored, with a line in the log, and
    /// refused when set), and its local MQTT endpoint is on 127.0.0.1:1885 unless
    /// `[mqtt] loopback` says (the site's broker has 1883).
    pub own_site_manager: Option<(PathBuf, String)>,
}

impl Config {
    /// For a product that embeds the Node as part of itself: its state and endpoint at
    /// `place`, no panel, no releases taken until [`Config::product`] is set, the product's own
    /// stderr and panic hook, IDN's programs (for the services the settings turn on) in
    /// the product's folder. Change any field after.
    pub fn hosted(place: Place) -> Config {
        Config {
            service: false,
            place,
            programs_dir: None,
            panel_port: None,
            lan_panel_port: None,
            diagnostics: false,
            panel: false,
            product: None,
            release_key: None,
            product_version: None,
            auto_switch: None,
            link: true,
            local_api: None,
            own_site_manager: None,
        }
    }
}

/// This machine's key (its SPKI, hex) for the Node with its state at `place`, read (or
/// made, the first time) before it is started: for a Site Manager the host runs with
/// this machine as its host ([`Config::own_site_manager`]). The same as
/// [`Handle::device_spki_hex`] once it runs.
pub fn device_spki_hex(place: &Place) -> std::io::Result<String> {
    NodeCore::device_key_in(&place.state).map(|k| idn_common::hex::hex(&k.spki()))
}

/// Whether `e` from [`start`] means another IDN Node already answers on its endpoint (the
/// machine's service, or another program hosting one): use that one as a client
/// (`idn_open_protocol::node::Node::connect`), don't start a second.
pub fn already_running(e: &std::io::Error) -> bool {
    e.get_ref().is_some_and(|i| i.is::<ipc::AlreadyRunning>())
}

/// The endpoint of an IDN Node that answers on this machine now (`IDN_NODE`, the
/// machine's service, a user's, as programs look), if any: before [`start`], to use it
/// instead.
pub fn running_node() -> Option<String> {
    node::endpoints().into_iter().find(|e| answers(e))
}

/// Something listens on `endpoint` (a Node, or whatever took the name). One this account
/// may not connect to (the service's socket, not in group `idn`) is there too.
fn answers(endpoint: &str) -> bool {
    #[cfg(unix)]
    {
        match std::os::unix::net::UnixStream::connect(endpoint) {
            Ok(_) => true,
            Err(e) => e.kind() == std::io::ErrorKind::PermissionDenied,
        }
    }
    #[cfg(windows)]
    {
        // A pipe whose instances are all busy serving programs is there too.
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(endpoint)
        {
            Ok(_) => true,
            // Busy, or not this account's to open (another user's Node): there.
            Err(e) => {
                e.raw_os_error() == Some(231) // ERROR_PIPE_BUSY
                    || e.kind() == std::io::ErrorKind::PermissionDenied
            }
        }
    }
}

/// The Node running in this process ([`start`]); stopped by [`Handle::stop`] or when
/// dropped. One a process: the Node's log, crash reports and programs folder are the
/// process's.
///
/// Its calls that change something refuse with [`NodeError`]: its `code` for the program,
/// its text for a person. Those that return an `io::Error` carry the same code
/// (`idn_common::code::code_of`).
pub struct Handle {
    core: Arc<NodeCore>,
    endpoint: String,
    panel_port: u16,
    link: Option<crate::link::handle::LinkHandle>,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<std::io::Result<()>>>,
}

impl Handle {
    /// The endpoint IDN's programs and clients reach it on: `Node::connect_to` it for its
    /// settings, status and routes, as every IDN program does
    /// (`idn_open_protocol::node::Node`).
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// The HTTP API's port (on 127.0.0.1).
    pub fn panel_port(&self) -> u16 {
        self.panel_port
    }

    /// What makes the media library's transcripts on request: a program hosting the Node
    /// hands in its own transcriber (an `idn_captions::Transcriber`, a clone of the one
    /// it runs for the process, which Voice may share), or none (none are made; those kept are
    /// still read, searched and removed). It goes to the library open now and to each
    /// opened after, in place of the one the Node's `transcripts` feature starts.
    pub fn set_library_transcriber(
        &self,
        t: Option<Arc<dyn idn_library::transcripts::Transcriber>>,
    ) {
        self.core.set_library_transcriber(t);
    }

    /// The link in-process (idn-link.md §L.9.1): status, joining by token, messages,
    /// values, requests, the Site Manager's commands. `None` when [`Config::link`] is off.
    pub fn link(&self) -> Option<&crate::link::handle::LinkHandle> {
        self.link.as_ref()
    }

    /// The site clock as the Node keeps it (state, lock, grandmaster, offset, the mapping
    /// to site time); the same reaches `idn_open_protocol::node::clock` in this process
    /// (`site_now`, `status`), for the host's own senders and receivers.
    pub fn clock(&self) -> idn_open_protocol::node::clock::ClockInfo {
        idn_open_protocol::node::clock::ClockInfo::from_element(&self.core.clock_element())
    }

    /// This machine's address as its site sees it: the one it reaches the site's Discovery
    /// Server from, else the interface set in the Node's settings, else the one it reaches
    /// the network from. `None` without a network.
    pub fn site_address(&self) -> Option<std::net::IpAddr> {
        let s = self.core.settings();
        s.server
            .as_deref()
            .and_then(|sv| idn_open_protocol::discovery::ds::server_addr(sv).ok())
            .and_then(|a| idn_common::net::local_addr_towards(a.ip()))
            .or_else(|| s.interface.as_deref().and_then(|i| i.parse().ok()))
            .or_else(idn_common::net::outgoing_ip)
    }

    /// The machine's current site membership (`None` while the Node has none): a program
    /// in this process secures its own senders and receivers with it, as IDN's programs do
    /// through their connection to the Node.
    ///
    /// The membership now, not for good: the Node makes a new one whenever it starts its
    /// membership again (a site joined or left, its address or the machine's name
    /// changed), and the one returned earlier then no longer follows the site. Ask again
    /// rather than keep it; to check site tokens, use [`Handle::token_check`].
    pub fn enrollment(&self) -> Option<Arc<idn_open_protocol::trust::Enrollment>> {
        self.core.enrollment()
    }

    /// A token check for `engine` (`desk`, `switcher`, …) that reads the Node's current
    /// membership at every check ([`Handle::enrollment`]), so it follows the site joined,
    /// left or changed; named API keys' uses are told to the site as IDN's programs tell
    /// them. After [`Handle::stop`] it refuses every token (no site).
    pub fn token_check(&self, engine: &str) -> Arc<idn_web::TokenCheck> {
        let core = Arc::downgrade(&self.core);
        idn_web::TokenCheck::builder(engine)
            .membership(move || core.upgrade()?.enrollment())
            .build()
    }

    /// Sets the site's address (its Discovery Server, `HOST[:PORT]`; `None`: none, sites
    /// found on the network again when site search is on) and starts the membership again
    /// with it, as `idn-node set server=…` does. Then [`join_with_code`](Self::join_with_code)
    /// with a code from that site, or wait for its approval.
    pub fn set_site(&self, server: Option<&str>) -> std::io::Result<()> {
        self.core.set(crate::server::Change {
            server: Some(
                server
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty()),
            ),
            ..Default::default()
        })
    }

    /// Joins the site with a join code from its Site Manager (idn-node.md §N.11.8), as
    /// `idn-node join CODE` does: the code goes to the site, and [`site_status`] then says
    /// the answer (`code_accepted` waiting for approval, `enrolled`, `wrong_code` with the
    /// tries left, `code_expired`, `code_needed`). The code is for the site whose address
    /// is set: to join another site while in one, [`set_site`](Self::set_site) its address
    /// first (the active site stays remembered, idn-node.md §N.43), then the code. Refused
    /// with why: no site address yet ([`set_site`](Self::set_site), or one found by site
    /// search), or a code for the site this machine is already in (`already_in_site`).
    ///
    /// [`site_status`]: Self::site_status
    pub fn join_with_code(&self, code: &str) -> Result<(), NodeError> {
        self.core.join_code(code)
    }

    /// Leaves the site, or cancels a join still waiting (§N.42): the site is told, its
    /// certificates on this machine forgotten, its address cleared. Refused on a machine
    /// its site locked, or that runs the site's Site Manager.
    pub fn leave_site(&self) -> Result<(), NodeError> {
        self.core.leave_site()
    }

    /// The sites found on the network by site search (their name, address and join mode),
    /// for a "join a site" list; [`search_sites`](Self::search_sites) looks again now.
    pub fn sites_found(&self) -> Vec<idn_open_protocol::discovery::site::SiteInfo> {
        self.core.sites_found()
    }

    /// Searches for sites on the network now rather than at the next round.
    pub fn search_sites(&self) {
        self.core.search_sites_now()
    }

    /// The sites this machine remembers (idn-node.md §N.43), one active: name, server,
    /// last address, this machine's role, whether found on the network, locked, revoked.
    pub fn sites(&self) -> Vec<crate::server::RememberedSite> {
        self.core.remembered_sites()
    }

    /// Makes a remembered site the active one, without asking it again (§N.43.2): `which`
    /// is its slot, id or name. Refused while the active site locks this machine, while
    /// this machine runs its site's Site Manager, or for a site that revoked it. The
    /// `site_switched {from, to, why}` notice follows ([`notices_since`]).
    pub fn switch_site(&self, which: &str) -> Result<(), NodeError> {
        self.core.switch_site(which, false)
    }

    /// Forgets a remembered site that isn't active (§N.43.3): its certificates and pushed
    /// settings deleted here; the site isn't told.
    pub fn forget_site(&self, which: &str) -> Result<(), NodeError> {
        self.core.forget_site(which)
    }

    /// The machine's site membership, typed ([`site_status`] of this Node).
    pub fn site_status(&self) -> SiteStatus {
        site_status(&self.core)
    }

    /// The Site Manager this program runs beside the Node (`idn_site_manager::host`):
    /// its folder (`dir`) and the address this machine reaches its Discovery Server on
    /// (`server`, `HOST[:PORT]`), the Site Manager started with this machine as its host
    /// (its `Config::host`: [`Handle::device_spki_hex`] and a name). This machine is then
    /// that site's own: in it with no code or approval (the certificate the Site Manager
    /// issues it at its first start), never counted against a restore, and after a
    /// restore in the restored site at the next start, with the same key; leaving it,
    /// switching away from it and joining another by token are refused. Said at each
    /// start ([`Config::own_site_manager`]), or here for a Site Manager started later;
    /// `None`: none. (The local MQTT endpoint keeps the port it took at the Node's start: one
    /// started before its Site Manager is said has `[mqtt] loopback` set, or the site's
    /// broker another port.)
    pub fn set_own_site_manager(&self, sm: Option<(&std::path::Path, &str)>) {
        self.core
            .set_own_site_manager(sm.map(|(d, s)| (d.to_owned(), s.to_owned())));
    }

    /// This machine's key (its SPKI, hex): what a Site Manager this program runs with
    /// this machine as its host is given (its `Config::host`). [`device_spki_hex`] reads
    /// it before the Node is started.
    pub fn device_spki_hex(&self) -> String {
        self.core.device_spki_hex()
    }

    /// Changes this Node's settings as an administrator on this machine does in its panel:
    /// `settings` is the panel's settings body (`POST settings`, the keys its `GET
    /// settings` gives), only the keys to change; a key present changes the setting, ""
    /// clears an optional one. A name, server or passphrase changed starts the membership
    /// again with it, as `idn-node set` does. Refused with why: a value out of range, or a
    /// machine its site locked (its settings come from the Site Manager then).
    pub fn set_settings(&self, settings: &serde_json::Value) -> Result<(), NodeError> {
        let c = crate::server::change_from_panel(settings, false)?;
        self.core.set(c).map_err(NodeError::from)
    }

    /// Names this machine (the Node's `name`, what its site and the network see), as
    /// `idn-node set name=…` does: [`set_settings`](Self::set_settings) with `{"name"}`.
    pub fn set_name(&self, name: &str) -> Result<(), NodeError> {
        self.set_settings(&serde_json::json!({ "name": name }))
    }

    /// This Node's settings: the Node's keys of its settings document (idn-node.md §N.45,
    /// `node.toml`) as JSON, as the local API's `GET /settings` shows them, the secrets
    /// left out (the site's passphrase key, the LAN password's and the PIN's hashes); a
    /// key not in the document has its default. The shape
    /// [`set_document`](Self::set_document) takes. Refused with why: a document that
    /// doesn't read.
    pub fn settings(&self) -> Result<serde_json::Value, NodeError> {
        crate::link::settings::node_settings(self.core.state_dir()).map_err(NodeError::from)
    }

    /// Changes this Node's settings given in the shape [`settings`](Self::settings) reads
    /// (one key, a few, or all of them; the others as they are), as the local API's `PUT
    /// /settings/node` does: checked as a whole first, nothing taken when one is wrong;
    /// null or "" clears an optional one; a key that isn't the Node's is refused. Refused
    /// with why too on a machine its site locked.
    pub fn set_document(&self, settings: &serde_json::Value) -> Result<(), NodeError> {
        let node: &dyn crate::link::sites::SiteStore = &*self.core;
        crate::link::settings::set_node(self.core.state_dir(), settings, Some(node))
            .map(drop)
            .map_err(NodeError::from)
    }

    /// This machine's offline desk (idn-mixer.md §M.33): a desk on a recording, started
    /// by the Node as its own process, stopped, or told. `ask`: `{"recording": NAME |
    /// library item id | "path": FOLDER, "start": true, "card_out"?, "block"?, "name"?}`
    /// starts it, `{"start": false}` stops it, `{"discard": FOLDER | "all"}` removes for
    /// good the work the answer's `unsent` lists, `{}` tells how it is. The answer:
    /// `{"state": "none" | "fetching" | "starting" | "running" | "failed", …}`: a start is
    /// answered at once, `starting` until the desk's API answers (ask again); running: its API's
    /// `port` on this machine, and `lan_port`, `address` and `key` for another machine
    /// (the key is that run's password for `POST /api/v1/login`; the site's desk tokens
    /// are taken too). One per machine. (A program hosting the desk itself has
    /// `Console::start_offline` instead: no process.)
    pub fn offline_desk(&self, ask: &serde_json::Value) -> Result<serde_json::Value, NodeError> {
        self.core.offline_desk(ask, true)
    }

    /// As [`offline_desk`](Self::offline_desk), on machine `machine` of the site (its
    /// name or fingerprint): that machine's Node starts, stops or tells its own. A
    /// recording it doesn't hold is fetched from the site's library first (`state:
    /// "fetching"` with `done` and `size` bytes: ask again).
    pub fn offline_desk_on(
        &self,
        machine: &str,
        ask: &serde_json::Value,
    ) -> Result<serde_json::Value, NodeError> {
        self.core.offline_desk_on(machine, ask)
    }

    /// The Node itself (its internal interface: not a stable API).
    #[doc(hidden)]
    pub fn core(&self) -> &Arc<NodeCore> {
        &self.core
    }

    /// Stops it and the services it runs; returns once they have. A program's request still
    /// being worked on then (a large file taken into the library) is waited for 5 s at most,
    /// and goes on by itself after that.
    pub fn stop(mut self) -> std::io::Result<()> {
        self.end()
    }

    fn end(&mut self) -> std::io::Result<()> {
        if let Some(s) = self.stop.take() {
            let _ = s.send(());
        }
        match self.thread.take() {
            Some(t) => t
                .join()
                .unwrap_or_else(|_| Err(std::io::Error::other("the Node's thread panicked"))),
            None => Ok(()),
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        let _ = self.end();
    }
}

/// How long a stop waits for the programs' requests still being worked on.
const STOP_WAIT: Duration = Duration::from_secs(5);

/// Ends the Node's runtime, waiting at most `wait` for the requests under way: one that
/// takes longer (a large file taken into the library, a share that no longer answers) goes
/// on by itself, with the library it holds. (Waited for without a limit, the host's exit
/// hung with it.) Whether all had ended.
fn end_runtime(rt: tokio::runtime::Runtime, wait: Duration) -> bool {
    let began = std::time::Instant::now();
    rt.shutdown_timeout(wait);
    let ended = began.elapsed() < wait;
    if !ended {
        idn_open_protocol::log::log(&format!(
            "stopped, but a program's request is still being worked on after {} s: it goes on by itself, and holds the media library until it ends",
            wait.as_secs()
        ));
    }
    ended
}

/// Starts the Node in this process, on a thread of its own, and returns once it is up
/// (its endpoint listening, its panel served) with the services its settings name being
/// started. The program's way to host the Node (the server and libraries model: the hosting
/// program is the UI).
pub fn start(cfg: Config) -> std::io::Result<Handle> {
    // The local API on loopback only (it answers this machine's programs).
    if let Some(a) = cfg.local_api {
        crate::link::service::check_listen(a)?;
    }
    // A release product that isn't a name would be dropped later (no carrier): refused
    // here, where the host sees it.
    if let Some(p) = cfg.product.as_deref()
        && !idn_open_protocol::release::valid_product(p)
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("the host's product {p:?} isn't a release product's name (a-z, 0-9, -)"),
        ));
    }
    if let Some(d) = &cfg.programs_dir {
        idn_common::paths::take_programs_dir(d)?;
    }
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let endpoint = cfg.place.endpoint.clone();
    let thread = std::thread::Builder::new()
        .name("idn-node-host".into())
        .spawn(move || {
            let rt = idn_common::runtime::Builder::workers(2)
                .name("idn-node")
                .build()?;
            let r = rt.block_on(serve_with(cfg, Some(stop_rx), Some(ready_tx)));
            end_runtime(rt, STOP_WAIT);
            r
        })?;
    match ready_rx.recv() {
        Ok((core, panel_port, link)) => Ok(Handle {
            core,
            endpoint,
            panel_port,
            link,
            stop: Some(stop_tx),
            thread: Some(thread),
        }),
        // Ended before it was up: why.
        Err(_) => Err(match thread.join() {
            Ok(Err(e)) => e,
            Ok(Ok(())) => std::io::Error::other(
                "the Node ended at its start (an update staged for it was installed: start it again)",
            ),
            Err(_) => std::io::Error::other("the Node's thread panicked at its start"),
        }),
    }
}

/// The machine's site membership as the hosting program (the Launcher) shows it
/// (idn-node.md §N.42), typed: read with [`site_status`].
#[derive(Debug, Clone, PartialEq, Default, serde::Serialize)]
pub struct SiteStatus {
    /// `none` (no site), `pending` (waiting for approval, `code` shown), `enrolled`,
    /// `code_needed`, `code_accepted`, `wrong_code`, `code_expired`, `denied`, `revoked`,
    /// `no_authority`, `error`, …
    pub state: String,
    /// In the site and connected to its authority now.
    pub connected: bool,
    /// The site's address, when set.
    pub server: Option<String>,
    /// The code shown while waiting for approval.
    pub code: Option<String>,
    /// A typed code's tries left (`wrong_code`).
    pub code_left: Option<u32>,
    /// How the site takes machines: `approval`, `code_or_approval`, `code_and_approval`.
    pub join_mode: Option<String>,
    /// The site's device count.
    pub site_devices: Option<u32>,
    /// Why, for `error`.
    pub error: Option<String>,
}

/// The membership now, typed (from the Node's status's parts).
pub fn site_status(core: &NodeCore) -> SiteStatus {
    let p = core.status_parts();
    let t = p.trust;
    let set = |v: Option<String>| v.filter(|v| !v.is_empty());
    SiteStatus {
        state: t.state,
        connected: t.connected == Some(true),
        server: set(p.settings.server),
        code: set(t.code),
        code_left: t.code_left,
        join_mode: t.join_mode.map(str::to_owned),
        site_devices: t.site_devices.and_then(|n| u32::try_from(n).ok()),
        error: set(t.error),
    }
}

/// How much a notice matters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    Error,
    Warning,
    Info,
    /// A problem over.
    Ok,
}

/// One of the Node's typed events (idn-node.md §N.41), for the hosting program's notices.
///
/// Remembered sites' events (§N.43), their `fields`:
/// - `site_switched`: `from` and `to` (site ids, the `site` of their tokens; `from` null
///   when none was active), `from_name` and `to_name` (their names), `why`: exactly
///   `"hand"` (`switch_site`, the panel, the CLI) or `"auto"` (the auto-switch).
/// - `site_revoked`: the site removed this machine, said once: `site` (the site's id, as in
///   `RememberedSite::id`) and `server` (its address as set); the site's name is in
///   [`Handle::sites`]. Let in again: once more, with `over: true` beside them.
/// - `site_record_damaged`: `site` (its id, empty when not known) and `slot`: what the
///   machine kept of a remembered site was damaged (`RememberedSite::damaged`).
/// - `too_many_sites`: `max` (the `sites.max` setting).
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Notice {
    /// Its name (`clock_lost`, `site_manager_unreachable`, `site_revoked`, …).
    pub event: String,
    pub level: Level,
    /// Words for people.
    pub text: String,
    /// When (seconds since 1970).
    pub at: u64,
    /// Everything it carries (the fields above among them).
    pub fields: serde_json::Value,
}

impl Notice {
    fn of(v: serde_json::Value) -> Notice {
        let level = match v["level"].as_str().unwrap_or("") {
            "error" => Level::Error,
            "warning" => Level::Warning,
            "ok" => Level::Ok,
            _ => Level::Info,
        };
        Notice {
            event: v["event"].as_str().unwrap_or("").to_owned(),
            level,
            text: v["text"].as_str().unwrap_or("").to_owned(),
            at: v["at"].as_u64().unwrap_or(0),
            fields: v,
        }
    }
}

/// The Node's notices after place `seq` (0: those kept), oldest first, and the place now
/// to ask from next time.
pub fn notices_since(core: &NodeCore, seq: u64) -> (Vec<Notice>, u64) {
    let (l, now) = core.problem_events.since(seq);
    (l.into_iter().map(Notice::of).collect(), now)
}

/// The problems now (each `{problem, level, text, …}`), as notices.
pub fn problems_now(core: &NodeCore) -> Vec<Notice> {
    core.problems()
        .into_iter()
        .map(|mut p| {
            p["event"] = p["problem"].clone();
            Notice::of(p)
        })
        .collect()
}

#[cfg(test)]
mod start_tests {
    /// Beside the hosting program's Site Manager the Node's own isn't among what it runs,
    /// whatever its settings say.
    #[test]
    fn no_site_manager_of_its_own_beside_a_hosted_one() {
        let dir = idn_common::testing::TempDir::new("idn-node-services-hosted");
        let file = dir.join(crate::server::SETTINGS_FILE);
        std::fs::write(&file, "[sitemanager]\non = true\n").unwrap();
        let s = crate::server::Settings::peek(&file);
        assert!(s.sitemanager.on);
        let has = |hosted: bool| {
            super::services_here(&s, hosted)
                .iter()
                .any(|x| x.kind == "sitemanager")
        };
        assert!(has(false) && !has(true));
    }

    #[test]
    fn a_product_that_is_not_a_name_is_refused_at_start() {
        let mut cfg = super::Config::hosted(super::Place {
            state: std::env::temp_dir().join("idn-node-never-made"),
            endpoint: "unused".into(),
            system: false,
        });
        cfg.link = false;
        cfg.product = Some("Not A Name".into());
        let e = super::start(cfg).err().expect("refused");
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput);
    }
}

#[cfg(test)]
mod stop_tests {
    use super::*;

    /// A request that doesn't end doesn't hold up the stop; one runtime with nothing under
    /// way ends at once.
    #[test]
    fn a_request_without_end_doesnt_hold_up_the_stop() {
        let rt = || {
            idn_common::runtime::Builder::workers(1)
                .name("stop-test")
                .build()
                .unwrap()
        };
        assert!(end_runtime(rt(), Duration::from_secs(60)));
        let (started, is_started) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let busy = rt();
        busy.spawn_blocking(move || {
            let _ = started.send(());
            let _ = released.recv();
        });
        is_started.recv().unwrap();
        assert!(!end_runtime(busy, Duration::from_millis(50)));
        drop(release);
    }
}

#[cfg(test)]
mod notice_tests {
    #[test]
    fn notices_are_typed() {
        let n = super::Notice::of(serde_json::json!({
            "type": "event", "event": "clock_lost", "level": "warning",
            "text": "the site clock is lost", "at": 5, "gm": "x"}));
        assert_eq!(n.event, "clock_lost");
        assert_eq!(n.level, super::Level::Warning);
        assert_eq!(n.at, 5);
        assert_eq!(n.fields["gm"], "x");
    }
}
