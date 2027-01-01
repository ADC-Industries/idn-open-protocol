//! A whole IDN site in the test's own process, in one call: a Site Manager
//! (`idn_site_manager::host`), IDN Nodes joined to it (`idn_node::host`) and the site's
//! media library (`idn_library`), each on ports the system picks, in a folder of the
//! site's own that is removed when the site is dropped. For tests of programs that embed
//! IDN's crates; take it as a `[dev-dependencies]` path dependency.
//!
//! ```no_run
//! use idn_test_site::TestSite;
//!
//! let site = TestSite::builder("my-test").nodes(1).library(true).start()?;
//! let node = site.node(0);
//! let program = node.connect("my-program")?; // as a program on that machine
//! let token = site.token("desk", Some(node.fingerprint()), "control")?;
//! let catalog = site.library()?.catalog()?;
//! # drop((program, token, catalog));
//! drop(site); // everything stopped, the folder removed
//! # Ok::<(), std::io::Error>(())
//! ```
//!
//! [`TestSite::start`] returns once the site is ready: every Node in the site, connected
//! and reporting, and the library answering (polled, never a fixed sleep). The Nodes join
//! only this site's Site Manager: their site address is set before they start and their
//! search for sites on the network is off. Nothing is announced on mDNS, no fixed port is
//! taken, and the environment is neither read for the site's ports nor changed.

use idn_authority::{Authority, EnrolledDevice, NodeReport};
use idn_common::sync::LockOk as _;
use idn_common::testing::TempDir;
use idn_library::Library;
use idn_library::server::LibraryServer;
use idn_open_protocol::channel::Channel;
use idn_open_protocol::node::Node;
use idn_open_protocol::trust::{DeviceRole, Enrollment};
use idn_site_manager::typed::{SiteCommand, TokenAud};
use std::io;
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The TOML crate the Nodes' settings are given in ([`Builder::node_settings`]).
pub use toml;

/// The library's own name (`Library::find_named` finds it by it).
pub const LIBRARY_NAME: &str = "Test library";
/// How long [`Builder::start`] waits for the site to be ready, unless
/// [`Builder::ready_within`] says otherwise.
pub const READY_WITHIN: Duration = Duration::from_secs(60);
/// How long [`TestSite::library`] looks for the library.
pub const LIBRARY_WITHIN: Duration = Duration::from_secs(20);
/// The life of the tokens [`TestSite`] issues.
pub const TOKEN_LIFE: Duration = Duration::from_secs(3600);

/// The Site Manager's lines kept for [`TestSite::log`] (the older half dropped past it).
const LOG_KEPT: usize = 2000;
/// How often a readiness condition is looked at.
const POLL: Duration = Duration::from_millis(20);
/// How long a stopped Node may take to let go of its last piece.
const NODE_GONE_WITHIN: Duration = Duration::from_secs(5);
/// How long the folder's removal is tried (a file still being let go of).
const REMOVE_WITHIN: Duration = Duration::from_secs(10);
/// The longest Unix socket path used as it is (the system's limit is about 108 bytes).
const SOCKET_PATH_MAX: usize = 100;

/// Each site's and endpoint's number in this process (with the process id: unique).
static NEXT: AtomicU64 = AtomicU64::new(0);

/// A change to the Site Manager's configuration before it starts ([`Builder::site_config`]).
type SiteConfigure = Box<dyn FnOnce(&mut idn_site_manager::host::Config)>;

/// How a [`TestSite`] is made: [`TestSite::builder`], then [`start`](Self::start).
pub struct Builder {
    name: String,
    nodes: usize,
    library: bool,
    library_files: Vec<(PathBuf, Vec<u8>)>,
    https_api: bool,
    http_api: bool,
    node_settings: toml::Table,
    site_config: Vec<SiteConfigure>,
    ready_within: Duration,
}

impl Builder {
    /// How many Nodes join the site (default 1; 0: none).
    pub fn nodes(mut self, n: usize) -> Self {
        self.nodes = n;
        self
    }

    /// The media library, served by a member of the site of its own (default on).
    pub fn library(mut self, on: bool) -> Self {
        self.library = on;
        self
    }

    /// A file put in the library's folder before it opens: `path` relative to the folder
    /// (folders made as needed; no `..`), so the catalog lists it from the start.
    pub fn library_file(mut self, path: impl AsRef<Path>, bytes: impl Into<Vec<u8>>) -> Self {
        self.library_files
            .push((path.as_ref().to_owned(), bytes.into()));
        self
    }

    /// The Site Manager's API over HTTPS, its own certificate ([`TestSite::https_api`]
    /// gives its SHA-256 to pin; default on). [`TestSite::admin_token`] and
    /// [`TestSite::token`] need it.
    pub fn https_api(mut self, on: bool) -> Self {
        self.https_api = on;
        self
    }

    /// The link component's `/api/…` over plain HTTP on loopback, with an API key
    /// ([`TestSite::http_api`]; default off).
    pub fn http_api(mut self, on: bool) -> Self {
        self.http_api = on;
        self
    }

    /// Settings for every Node, laid over the ones the site writes in its `node.toml`
    /// (tables merged key by key). The site's own keep each Node in this site only: change
    /// `server`, `auto_site` or `clock` only knowing that.
    pub fn node_settings(mut self, settings: toml::Table) -> Self {
        merge(&mut self.node_settings, settings);
        self
    }

    /// A change to the Site Manager's configuration before it starts (several are made in
    /// order): its join mode, Voice, its link component's settings. Whatever is turned on
    /// here on a fixed port or on mDNS is no longer the site's alone.
    pub fn site_config(
        mut self,
        change: impl FnOnce(&mut idn_site_manager::host::Config) + 'static,
    ) -> Self {
        self.site_config.push(Box::new(change));
        self
    }

    /// How long [`start`](Self::start) waits for the site to be ready (default
    /// [`READY_WITHIN`]).
    pub fn ready_within(mut self, within: Duration) -> Self {
        self.ready_within = within;
        self
    }

    /// Starts the site and returns once it is ready: the Site Manager's listeners bound,
    /// every Node in the site, connected and its first report in, the library answering.
    /// What wasn't ready in time is the error, with the Site Manager's last lines.
    pub fn start(self) -> io::Result<TestSite> {
        for (p, _) in &self.library_files {
            if p.as_os_str().is_empty()
                || p.components().any(|c| !matches!(c, Component::Normal(_)))
            {
                return Err(idn_common::err::invalid_input(format!(
                    "{}: a library file's path is relative, without `..`",
                    p.display()
                )));
            }
        }
        let until = Instant::now() + self.ready_within;
        let dir = TempDir::new(&format!("site-{}", self.name));
        let root = dir.to_path_buf();
        let mut cfg = idn_site_manager::host::Config {
            dir: root.join("site-manager"),
            passphrase: None,
            discovery_port: 0,
            discovery_public: Vec::new(),
            api_port: self.https_api.then_some(0),
            announce: false,
            open_new_site: None,
            password: Some(idn_open_protocol::random::token_hex(16)),
            restored: false,
            host: None,
            node: None,
            voice: false,
            voice_elsewhere: false,
            voice_https: None,
            messaging: None,
            programs_dir: None,
            log_name: None,
            link: self
                .http_api
                .then(|| idn_site_manager::host::LinkComponent {
                    http: SocketAddr::from(([127, 0, 0, 1], 0)),
                    api_key: idn_open_protocol::random::token_hex(24),
                    server: idn_site_manager::link::server::Config {
                        off_site: idn_site_manager::link::server::OffSite {
                            stun: Vec::new(),
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                }),
        };
        for change in self.site_config {
            change(&mut cfg);
        }
        let (want_https, want_http) = (cfg.api_port.is_some(), cfg.link.is_some());
        let password = cfg.password.clone();
        let api_key = cfg.link.as_ref().map(|l| l.api_key.clone());
        let lines: Arc<Mutex<Vec<String>>> = Arc::default();
        let sm = {
            let lines = lines.clone();
            idn_site_manager::host::start(cfg, move |l| keep_line(&lines, l)).map_err(|e| {
                io::Error::new(e.kind(), format!("the Site Manager didn't start: {e}"))
            })?
        };
        let loopback = |port: u16| SocketAddr::from(([127, 0, 0, 1], port));
        let discovery = loopback(sm.discovery_port());
        let https = sm.api().map(|(port, cert)| (loopback(port), cert));
        let http = sm.link_http();
        let mut site = TestSite {
            sm: Some(sm),
            nodes: Vec::new(),
            library: None,
            members: Mutex::default(),
            next_member: AtomicUsize::new(0),
            lines,
            password,
            api_key,
            https,
            http,
            discovery,
            dir: Some(dir),
            root,
            ready_within: self.ready_within,
        };
        // (From here, an error drops `site`: what started is stopped, the folder removed.)
        if want_https && site.https.is_none() {
            return Err(io::Error::other(format!(
                "the Site Manager's HTTPS API didn't start: {}",
                site.site_manager().api_error().unwrap_or("no reason given")
            )));
        }
        if want_http && site.http.is_none() {
            return Err(io::Error::other(format!(
                "the Site Manager's HTTP API didn't start: {}",
                site.site_manager()
                    .link_error()
                    .unwrap_or("no reason given")
            )));
        }
        // The window for machines open before the Nodes ask (one that finds it closed
        // asks again only every few seconds); closed again once they are in.
        let window = site
            .authority()
            .open_pairing_until(self.ready_within.max(Duration::from_secs(60)));
        let server = site.discovery_address();
        for i in 1..=self.nodes {
            let n = TestNode::start(&site.root, i, &server, &self.node_settings)?;
            site.nodes.push(n);
        }
        if self.library {
            let parts = LibraryParts::start(site.site_manager(), &site.root, &self.library_files)?;
            site.library = Some(parts);
        }
        site.wait_for_nodes(until)?;
        site.wait_for_library(until)?;
        site.authority().close_pairing_opened(window);
        Ok(site)
    }
}

/// A site running in this process ([`TestSite::builder`]); stopped, and its folder
/// removed, by [`stop`](Self::stop) or when dropped.
pub struct TestSite {
    sm: Option<idn_site_manager::host::Handle>,
    nodes: Vec<TestNode>,
    library: Option<LibraryParts>,
    /// The memberships [`member`](Self::member) made, closed at the stop.
    members: Mutex<Vec<Arc<Enrollment>>>,
    next_member: AtomicUsize,
    lines: Arc<Mutex<Vec<String>>>,
    password: Option<String>,
    api_key: Option<String>,
    https: Option<(SocketAddr, String)>,
    http: Option<SocketAddr>,
    discovery: SocketAddr,
    dir: Option<TempDir>,
    root: PathBuf,
    ready_within: Duration,
}

impl TestSite {
    /// A site made as the [`Builder`] says; `name` is part of its folder's name (for
    /// finding it while a test runs). Defaults: one Node, the library, the HTTPS API.
    pub fn builder(name: &str) -> Builder {
        Builder {
            name: name.to_owned(),
            nodes: 1,
            library: true,
            library_files: Vec::new(),
            https_api: true,
            http_api: false,
            node_settings: toml::Table::new(),
            site_config: Vec::new(),
            ready_within: READY_WITHIN,
        }
    }

    /// A site with the defaults ([`builder`](Self::builder)), ready.
    pub fn start(name: &str) -> io::Result<TestSite> {
        Self::builder(name).start()
    }

    /// The site's folder: the Site Manager's (`site-manager`), each Node's state
    /// (`node-1`, …), the library (`library`), the memberships.
    pub fn dir(&self) -> &Path {
        &self.root
    }

    /// The Site Manager running in this process, for everything this type doesn't wrap.
    pub fn site_manager(&self) -> &idn_site_manager::host::Handle {
        self.sm
            .as_ref()
            .expect("the Site Manager runs until the site stops")
    }

    /// The site authority (machines, join requests, options, keys).
    pub fn authority(&self) -> &Authority {
        self.site_manager().authority()
    }

    /// The Discovery Server's address (`127.0.0.1:PORT`): a Node's `server`, an
    /// `EnrollmentConfig::discovery_server`.
    pub fn discovery_address(&self) -> String {
        self.discovery.to_string()
    }

    /// The Site Manager's HTTPS API (on loopback here) and its certificate's SHA-256 (hex)
    /// to pin; `None` when off ([`Builder::https_api`]).
    pub fn https_api(&self) -> Option<(SocketAddr, &str)> {
        self.https.as_ref().map(|(a, c)| (*a, c.as_str()))
    }

    /// The link component's HTTP API (`/api/…`, `Authorization: Bearer KEY`) and its API
    /// key; `None` when off ([`Builder::http_api`]).
    pub fn http_api(&self) -> Option<(SocketAddr, &str)> {
        Some((self.http?, self.api_key.as_deref()?))
    }

    /// The site password (the built-in administrator's), random for each site; `None`
    /// when a [`Builder::site_config`] took it away.
    pub fn admin_password(&self) -> Option<&str> {
        self.password.as_deref()
    }

    /// The built-in administrator's token for the Site Manager's own API
    /// (`idn_site_manager::SITE_API`, scope `control`, [`TOKEN_LIFE`]).
    pub fn admin_token(&self) -> io::Result<String> {
        self.token(idn_site_manager::SITE_API, None, "control")
    }

    /// A token as the built-in administrator asks for one (as `POST /api/v1/token` does):
    /// for `engine` (`desk`, `switcher`, `node`, `app:NAME`, …) on the machine with
    /// fingerprint `machine` (`None`: any of the site's), with `scope` (`read`,
    /// `control`, `bus:BUS`, `iem:MIX`), living [`TOKEN_LIFE`]. Needs the HTTPS API.
    pub fn token(&self, engine: &str, machine: Option<&str>, scope: &str) -> io::Result<String> {
        let ask = SiteCommand::Token {
            aud: aud(engine, machine),
            scope: scope.to_owned(),
            ttl_s: Some(TOKEN_LIFE.as_secs()),
        };
        let v = self
            .site_manager()
            .run(idn_site_manager::users::ADMIN, &ask)
            .map_err(idn_common::err::other)?;
        token_of(&v)
    }

    /// A token for `user`, one of the host program's own (not a site user: an operator
    /// at most, never an administrator), as `Handle::issue_token` makes it; arguments as
    /// [`token`](Self::token). Works without the HTTPS API.
    pub fn token_for(
        &self,
        user: &str,
        engine: &str,
        machine: Option<&str>,
        scope: &str,
    ) -> io::Result<String> {
        let v = self
            .site_manager()
            .issue_token(user, &aud(engine, machine), scope, Some(TOKEN_LIFE))
            .map_err(idn_common::err::other)?;
        token_of(&v)
    }

    /// The Nodes, in the order they were started (`TEST-NODE-1`, …).
    pub fn nodes(&self) -> &[TestNode] {
        &self.nodes
    }

    /// Node `i` (from 0). Panics when there is no such Node.
    pub fn node(&self, i: usize) -> &TestNode {
        &self.nodes[i]
    }

    /// A new member of the site, as a program on one of its machines has: its own
    /// identity in the site's folder, joined and approved at once (the Site Manager's
    /// `join_own_site`). Closed when the site stops.
    pub fn member(&self, name: &str) -> io::Result<Arc<Enrollment>> {
        let n = self.next_member.fetch_add(1, Ordering::Relaxed) + 1;
        let e = self.site_manager().join_own_site(
            &self.root.join(format!("member-{n}")),
            name,
            DeviceRole::App,
        )?;
        self.members.lock_ok().push(e.clone());
        Ok(e)
    }

    /// The library, found over the site's file channel by a member of the site's own
    /// (each call a new client). An error when the site has none ([`Builder::library`]).
    pub fn library(&self) -> io::Result<Library> {
        let l = self.library.as_ref().ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "this test site has no library")
        })?;
        Library::find_on(l.client.clone(), &l.member.fingerprint(), LIBRARY_WITHIN)
    }

    /// The library's server, for what only its host does (its name, its prober, closing
    /// it is the site's).
    pub fn library_server(&self) -> Option<&Arc<LibraryServer>> {
        self.library.as_ref().map(|l| &l.server)
    }

    /// The library's folder: a file put there is in the catalog after its next rescan.
    pub fn library_dir(&self) -> Option<&Path> {
        self.library.as_ref().map(|l| l.dir.as_path())
    }

    /// The Site Manager's lines so far (what it did, the authority's events).
    pub fn log(&self) -> Vec<String> {
        self.lines.lock_ok().clone()
    }

    /// Stops everything (the library, the memberships, the Nodes, the Site Manager, in
    /// that order, each waited for) and removes the folder: the first error, after doing
    /// all of it. Dropping the site does the same, errors left unsaid.
    pub fn stop(mut self) -> io::Result<()> {
        self.shutdown()
    }

    fn shutdown(&mut self) -> io::Result<()> {
        let mut first: Option<io::Error> = None;
        if let Some(l) = self.library.take() {
            keep_first(&mut first, l.stop());
        }
        for m in self.members.lock_ok().drain(..) {
            m.close();
        }
        for n in self.nodes.drain(..) {
            keep_first(&mut first, n.stop());
        }
        if let Some(sm) = self.sm.take() {
            sm.stop();
        }
        if let Some(dir) = self.dir.take() {
            keep_first(&mut first, remove_folder(dir));
        }
        first.map_or(Ok(()), Err)
    }

    /// Waits until every Node is ready ([`TestNode::ready`]), approving their join
    /// requests (only theirs) as they come.
    fn wait_for_nodes(&self, until: Instant) -> io::Result<()> {
        let a = self.authority();
        loop {
            for r in a.pending() {
                if self.nodes.iter().any(|n| n.fingerprint == r.fingerprint) {
                    // (A request ended meanwhile: the Node asks again, approved next time.)
                    let _ = a.approve(r.id, None);
                }
            }
            let (devices, reports) = (a.devices(), a.node_reports());
            let waiting: Vec<&TestNode> = self
                .nodes
                .iter()
                .filter(|n| !n.ready(&devices, &reports))
                .collect();
            if waiting.is_empty() {
                return Ok(());
            }
            if Instant::now() >= until {
                let what: Vec<String> = waiting
                    .iter()
                    .map(|n| format!("{} {:?}", n.name, n.handle.site_status()))
                    .collect();
                return Err(self.not_ready(&format!("Nodes not in the site: {}", what.join("; "))));
            }
            std::thread::sleep(POLL);
        }
    }

    /// Waits until the library answers its catalog to a member of the site.
    fn wait_for_library(&self, until: Instant) -> io::Result<()> {
        let Some(l) = &self.library else {
            return Ok(());
        };
        let left = until
            .saturating_duration_since(Instant::now())
            .max(Duration::from_secs(1));
        Library::find_on(l.client.clone(), &l.member.fingerprint(), left)
            .and_then(|lib| lib.catalog())
            .map(|_| ())
            .map_err(|e| self.not_ready(&format!("the library didn't answer ({e})")))
    }

    /// A readiness wait that ran out: what, and the Site Manager's last lines.
    fn not_ready(&self, what: &str) -> io::Error {
        let lines = self.lines.lock_ok();
        let tail = lines[lines.len().saturating_sub(20)..].join("\n  ");
        io::Error::new(
            io::ErrorKind::TimedOut,
            format!(
                "the test site wasn't ready within {:?}: {what}\nthe Site Manager's last lines:\n  {tail}",
                self.ready_within
            ),
        )
    }
}

impl Drop for TestSite {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

/// One of the site's Nodes, running in this process ([`TestSite::nodes`]).
pub struct TestNode {
    name: String,
    fingerprint: String,
    endpoint: String,
    state: PathBuf,
    handle: idn_node::host::Handle,
}

impl TestNode {
    /// Starts Node number `i` in `root/node-i`, its settings document written first: the
    /// site at `server` its only site, no search for others, no site clock, no links
    /// offered, no local MQTT endpoint; `extra` laid over that.
    fn start(root: &Path, i: usize, server: &str, extra: &toml::Table) -> io::Result<TestNode> {
        let state = root.join(format!("node-{i}"));
        std::fs::create_dir_all(&state)?;
        // Its device key made here, so the fingerprint whose join is approved is known
        // before it asks (the Node loads this key).
        let fingerprint =
            idn_open_protocol::trust::pki::KeyFile::load_or_create(&state.join("device.key"))?
                .fingerprint();
        let name = format!("TEST-NODE-{i}");
        let mut settings = node_settings(&name, server);
        merge(&mut settings, extra.clone());
        let text = toml::to_string(&settings).map_err(idn_common::err::other)?;
        std::fs::write(state.join(idn_node::server::SETTINGS_FILE), text)?;
        let endpoint = endpoint_for(root, i);
        let place = idn_node::host::Place {
            state: state.clone(),
            endpoint: endpoint.clone(),
            system: false,
        };
        let handle = idn_node::host::start(idn_node::host::Config {
            // Never moves to another site by itself.
            auto_switch: Some(false),
            // No link to a Site Manager over the internet, no local API port.
            link: false,
            local_api: None,
            ..idn_node::host::Config::hosted(place)
        })
        .map_err(|e| io::Error::new(e.kind(), format!("{name} didn't start: {e}")))?;
        Ok(TestNode {
            name,
            fingerprint,
            endpoint,
            state,
            handle,
        })
    }

    /// In the site, connected, online at the Site Manager, its first report there.
    fn ready(&self, devices: &[EnrolledDevice], reports: &[NodeReport]) -> bool {
        let st = self.handle.site_status();
        st.state == "enrolled"
            && st.connected
            && devices
                .iter()
                .any(|d| d.fingerprint == self.fingerprint && d.online && !d.revoked)
            && reports.iter().any(|r| r.fingerprint == self.fingerprint)
    }

    /// Stops it and waits until nothing of it is left running.
    fn stop(self) -> io::Result<()> {
        let core = Arc::downgrade(self.handle.core());
        let r = self.handle.stop();
        idn_common::testing::wait_until(NODE_GONE_WITHIN, || core.upgrade().is_none());
        r
    }

    /// Its name (`TEST-NODE-1`, …), as the site lists it.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Its device key's fingerprint (64 hex digits), as the site lists it.
    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    /// The endpoint programs on its machine reach it on (`Node::connect_to`).
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// A program's connection to it, as `Node::connect` gives one on a real machine.
    pub fn connect(&self, app: &str) -> io::Result<Node> {
        Node::connect_to(&self.endpoint, app)
    }

    /// Its state folder (keys, `node.toml`, its sites).
    pub fn state_dir(&self) -> &Path {
        &self.state
    }

    /// Its site membership now (`idn_node::host::Handle::enrollment`).
    pub fn enrollment(&self) -> Option<Arc<Enrollment>> {
        self.handle.enrollment()
    }

    /// The Node running in this process, for everything this type doesn't wrap.
    pub fn handle(&self) -> &idn_node::host::Handle {
        &self.handle
    }
}

/// The library and the two memberships around it: the one serving it, and a client's
/// that finds it.
struct LibraryParts {
    dir: PathBuf,
    server: Arc<LibraryServer>,
    channel: Arc<Channel>,
    member: Arc<Enrollment>,
    client: Arc<Enrollment>,
}

impl LibraryParts {
    /// The library in `root/library` with `files` put in it first, served with a
    /// membership of its own; a client's membership beside it.
    fn start(
        sm: &idn_site_manager::host::Handle,
        root: &Path,
        files: &[(PathBuf, Vec<u8>)],
    ) -> io::Result<LibraryParts> {
        let dir = root.join("library");
        std::fs::create_dir_all(&dir)?;
        for (p, bytes) in files {
            let to = dir.join(p);
            if let Some(parent) = to.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&to, bytes)?;
        }
        let member =
            sm.join_own_site(&root.join("library-member"), LIBRARY_NAME, DeviceRole::App)?;
        let server = LibraryServer::open(&dir, LIBRARY_NAME)?;
        let channel = match server.serve(member.clone()) {
            Ok(c) => c,
            Err(e) => {
                let _ = server.close();
                member.close();
                return Err(e);
            }
        };
        let client =
            match sm.join_own_site(&root.join("library-client"), "Test client", DeviceRole::App) {
                Ok(c) => c,
                Err(e) => {
                    let parts = LibraryParts {
                        dir,
                        server,
                        channel,
                        member: member.clone(),
                        client: member,
                    };
                    let _ = parts.stop();
                    return Err(e);
                }
            };
        Ok(LibraryParts {
            dir,
            server,
            channel,
            member,
            client,
        })
    }

    /// Its channel dropped (no longer served), the library closed (its work ended, its
    /// index saved), the memberships closed.
    fn stop(self) -> io::Result<()> {
        // (Its long requests end first: the channel's end doesn't wait for them.)
        self.server.stop();
        drop(self.channel);
        let r = self.server.close();
        self.client.close();
        self.member.close();
        r
    }
}

/// A Node's settings document: in the site at `server` only.
fn node_settings(name: &str, server: &str) -> toml::Table {
    let mut t = toml::Table::new();
    t.insert("name".into(), toml::Value::String(name.to_owned()));
    t.insert("server".into(), toml::Value::String(server.to_owned()));
    // Never looks for a site on the network (a fresh Node joins one it finds).
    t.insert("auto_site".into(), toml::Value::Boolean(false));
    // Nothing held awake, no computer links offered.
    t.insert("keep_awake".into(), toml::Value::Boolean(false));
    t.insert("link_requests".into(), toml::Value::Boolean(false));
    // No PTP on the host's network.
    let mut clock = toml::Table::new();
    clock.insert("on".into(), toml::Value::Boolean(false));
    t.insert("clock".into(), toml::Value::Table(clock));
    // No local MQTT endpoint (its port is fixed).
    let mut mqtt = toml::Table::new();
    mqtt.insert("enabled".into(), toml::Value::Boolean(false));
    t.insert("mqtt".into(), toml::Value::Table(mqtt));
    t
}

/// `from` laid over `into`: tables merged key by key, anything else replaced.
fn merge(into: &mut toml::Table, from: toml::Table) {
    for (k, v) in from {
        if let toml::Value::Table(sub) = v {
            if let Some(toml::Value::Table(have)) = into.get_mut(&k) {
                merge(have, sub);
                continue;
            }
            into.insert(k, toml::Value::Table(sub));
        } else {
            into.insert(k, v);
        }
    }
}

/// Node `i`'s endpoint: a socket in the site's folder (one under `/tmp` when that path
/// is too long for a socket), or a pipe of this process's own on Windows.
fn endpoint_for(root: &Path, i: usize) -> String {
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    if cfg!(windows) {
        return format!(r"\\.\pipe\idn-test-site-{pid}-{n}-{i}");
    }
    let inside = root.join(format!("node-{i}.sock"));
    let inside = inside.to_string_lossy();
    if inside.len() <= SOCKET_PATH_MAX {
        inside.into_owned()
    } else {
        format!("/tmp/idn-test-site-{pid}-{n}-{i}.sock")
    }
}

/// What a token is for.
fn aud(engine: &str, machine: Option<&str>) -> TokenAud {
    TokenAud {
        engine: engine.to_owned(),
        machine: machine.map(str::to_owned),
    }
}

/// The token of a token's answer (`{token, scope, aud, iat, exp, jti}`).
fn token_of(v: &serde_json::Value) -> io::Result<String> {
    v["token"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| idn_common::err::other(format!("no token in the answer {v}")))
}

/// A line of the Site Manager's kept.
fn keep_line(lines: &Mutex<Vec<String>>, line: String) {
    let mut v = lines.lock_ok();
    if v.len() >= LOG_KEPT {
        let newer = v.split_off(LOG_KEPT / 2);
        *v = newer;
    }
    v.push(line);
}

fn keep_first(first: &mut Option<io::Error>, r: io::Result<()>) {
    if let Err(e) = r {
        first.get_or_insert(e);
    }
}

/// Removes the site's folder, trying again while something still lets go of a file in
/// it (Windows keeps an open file), [`REMOVE_WITHIN`] at most.
fn remove_folder(dir: TempDir) -> io::Result<()> {
    let path = dir.to_path_buf();
    let end = Instant::now() + REMOVE_WITHIN;
    loop {
        let r = std::fs::remove_dir_all(&path);
        if !path.exists() {
            return Ok(());
        }
        if Instant::now() >= end {
            let why = r.err().map(|e| e.to_string()).unwrap_or_default();
            return Err(io::Error::other(format!(
                "{}: not removed ({why})",
                path.display()
            )));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_settings_are_merged_key_by_key() {
        let mut t = node_settings("TEST-NODE-1", "127.0.0.1:1");
        let extra: toml::Table =
            toml::from_str("keep_awake = true\n[clock]\ndomain = 3\n[video]\nthreads = 2\n")
                .unwrap();
        merge(&mut t, extra);
        assert_eq!(t["keep_awake"].as_bool(), Some(true));
        assert_eq!(t["auto_site"].as_bool(), Some(false));
        assert_eq!(t["clock"]["on"].as_bool(), Some(false), "the site's kept");
        assert_eq!(t["clock"]["domain"].as_integer(), Some(3));
        assert_eq!(t["video"]["threads"].as_integer(), Some(2));
        assert_eq!(t["server"].as_str(), Some("127.0.0.1:1"));
    }

    #[test]
    fn endpoints_differ_and_fit_a_socket_path() {
        let dir = TempDir::new("endpoints");
        let (a, b) = (endpoint_for(&dir, 1), endpoint_for(&dir, 1));
        if cfg!(windows) {
            assert_ne!(a, b);
            assert!(a.starts_with(r"\\.\pipe\"));
        } else {
            assert!(a.len() <= SOCKET_PATH_MAX && b.len() <= SOCKET_PATH_MAX);
            let long = dir.join("x".repeat(120));
            let c = endpoint_for(&long, 2);
            assert!(c.len() <= SOCKET_PATH_MAX && c.starts_with("/tmp/"), "{c}");
        }
    }

    #[test]
    fn a_library_file_outside_its_folder_is_refused() {
        for bad in ["../x.mp4", "/x.mp4", ""] {
            let e = TestSite::builder("bad-file")
                .nodes(0)
                .library_file(bad, b"x".to_vec())
                .start()
                .err()
                .expect("refused before anything starts");
            assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{bad:?}: {e}");
        }
    }
}
