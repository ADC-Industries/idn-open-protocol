//! The link, its modules and the local API for programs run inside the Node's service
//! (idn-node.md §N.44): started by [`crate::host`] with the Node, stopped with it.
//!
//! - The link client ([`LinkClient`]) always starts; it follows the Node's active
//!   remembered site (§N.43) and keeps the link up while that site has link addresses (a
//!   token join, `idn-node join --token` or `POST /join`, gives it some).
//! - The modules ([`Supervisor`]) run on every Node, each only when on (§N.47).
//! - The local API (§N.46) on [`listen_default`] (`idn-node run --api-listen`), with the
//!   API token (`api.token`): a token that is there but can't be read leaves the API off
//!   (never replaced on its own), and the rest runs.
//! - The local MQTT endpoint when `[mqtt] enabled = true` (§N.47.5).
//! - On Windows, as the service: the per-user helper's desktop worker
//!   (`idn-session --desktop`, §N.12.2) kept running on the interactive desktop for remote
//!   support, each launch with a one-time secret in its environment
//!   ([`crate::link::worker::Launches`]). Not as the service (a Node a program hosts, a
//!   user's Node, in the person's own session): the Node asks the person and shows the
//!   notice itself ([`crate::link::remote::Remote::set_interactive`]).
//!
//! Their files are in the Node's state folder, beside its own (§N.2.1): `outbox.redb`
//! (and `outbox.site`), the module settings (`node.toml`, `modules/`, `pushed/`,
//! `secrets.toml`), the SQL module's cursors (`sql/`), `api.token`, `mqtt.redb` and,
//! off Windows, `session/worker.token`. The link's site is a slot under `sites/` with the
//! Node's one `device.key` ([`crate::link::sites`]).

use crate::cloud::CloudCopy;
use crate::link::client::{LinkClient, LinkConfig};
use crate::link::modules::Supervisor;
use crate::link::sites::SiteStore;
use idn_common::sync::LockOk as _;
use std::collections::BTreeMap;
use std::io;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;

/// The local API's default address (§N.2, §N.46): loopback, port
/// [`idn_common::ports::NODE_API`].
pub fn listen_default() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], idn_common::ports::NODE_API))
}

/// The local API's address must be a loopback one (`127.x.y.z`, `::1`): `idn-node run
/// --api-listen` and [`crate::host::Config::link`] refuse any other.
pub fn check_listen(a: SocketAddr) -> io::Result<()> {
    if a.ip().to_canonical().is_loopback() {
        Ok(())
    } else {
        Err(idn_common::err::invalid_input(format!(
            "{a}: the local API listens on a loopback address only (127.0.0.1, ::1)"
        )))
    }
}

/// Whether the Node runs in the person's own desktop session (not as the service, and
/// with a desktop to show things on): it then asks before remote support and shows its
/// notice itself when no desktop worker is connected.
fn interactive(service: bool) -> bool {
    !service && has_desktop()
}

/// This process is in a desktop session: not session 0, the services' (a program hosting
/// the Node as a service).
#[cfg(windows)]
fn has_desktop() -> bool {
    let mut session = 0u32;
    // SAFETY: `session` is ours to fill.
    let ok = unsafe {
        windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId(
            std::process::id(),
            &mut session,
        )
    } != 0;
    ok && session != 0
}

/// This process has a display (X11 or Wayland).
#[cfg(not(windows))]
fn has_desktop() -> bool {
    std::env::var_os("DISPLAY").is_some() || std::env::var_os("WAYLAND_DISPLAY").is_some()
}

/// The machine's name with none set: the computer's.
pub fn default_machine_name() -> String {
    sysinfo::System::host_name()
        .ok()
        .unwrap_or_else(|| "machine".into())
}

/// How long a [`Running`] dropped waits for a start still under way.
const START_ENDS: std::time::Duration = std::time::Duration::from_secs(5);

/// What [`start`] runs, once it has started; everything stops when it is dropped, a start
/// still under way too (waited for, at most [`START_ENDS`]).
pub struct Running {
    slot: Arc<std::sync::Mutex<Slot>>,
    /// The start's thread.
    starting: Option<std::thread::JoinHandle<()>>,
}

/// The link's parts once started, and whether the Node stopped meanwhile.
#[derive(Default)]
pub(crate) struct Slot {
    pub(crate) started: Option<Started>,
    stopped: bool,
}

/// What [`start_now`] started.
pub(crate) struct Started {
    node: LinkClient,
    supervisor: Arc<Supervisor>,
    api_stop: Option<tokio::sync::oneshot::Sender<()>>,
    /// With no local API (a hosted Node, idn-link.md §L.9.1): the Site Manager's
    /// commands for the program hosting it ([`crate::link::handle::LinkHandle`]).
    host_commands: Option<crate::link::handle::HostCommands>,
    #[cfg(windows)]
    _desktop: Option<crate::link::session::HelperSupervisor>,
}

impl Started {
    pub(crate) fn client(&self) -> &LinkClient {
        &self.node
    }

    pub(crate) fn host_commands(&self) -> Option<crate::link::handle::HostCommands> {
        self.host_commands.clone()
    }
}

impl Running {
    /// The link in-process, for the program hosting the Node (idn-link.md §L.9.1).
    pub fn handle(&self) -> crate::link::handle::LinkHandle {
        crate::link::handle::LinkHandle(Arc::downgrade(&self.slot))
    }

    /// The link client, once started.
    pub fn client(&self) -> Option<LinkClient> {
        self.slot.lock_ok().started.as_ref().map(|s| s.node.clone())
    }

    /// Closes the link to the Site Manager now, properly ([`LinkClient::stop`]): the first
    /// thing a stopping Node does, so the machine is offline there at once even if the
    /// rest of the stop takes a while. The modules and the local API stop when this is
    /// dropped. A start still under way gives up from here on.
    pub fn close_link(&self) {
        self.slot.lock_ok().stopped = true;
        if let Some(c) = self.client() {
            c.stop();
        }
    }

    /// The modules, once started.
    pub fn supervisor(&self) -> Option<Arc<Supervisor>> {
        self.slot
            .lock_ok()
            .started
            .as_ref()
            .map(|s| s.supervisor.clone())
    }

    /// Reads the SQL module's queries and their states (idn-node.md §N.47.6.4) for the
    /// Node's status: reached through the slot, so the Node's core keeps no module alive;
    /// empty while the modules aren't running.
    pub fn sql_reader(&self) -> SqlStates {
        let weak = Arc::downgrade(&self.slot);
        Arc::new(move || {
            let Some(slot) = weak.upgrade() else {
                return BTreeMap::new();
            };
            let sup = slot
                .lock_ok()
                .started
                .as_ref()
                .map(|s| s.supervisor.clone());
            sup.map(|s| s.sql_states()).unwrap_or_default()
        })
    }
}

/// Reads the SQL module's queries and their states ([`Running::sql_reader`]).
pub type SqlStates = Arc<dyn Fn() -> BTreeMap<String, crate::link::sql::QueryState> + Send + Sync>;

impl Drop for Running {
    fn drop(&mut self) {
        // (Stopped outside the lock; a start still under way stops what it made.)
        let started = {
            let mut g = self.slot.lock_ok();
            g.stopped = true;
            g.started.take()
        };
        drop(started);
        // Waited for: a Node started again at once on the same folder found its outbox
        // still open, and ran without its link until the next start.
        let Some(t) = self.starting.take() else {
            return;
        };
        let end = std::time::Instant::now() + START_ENDS;
        while !t.is_finished() && std::time::Instant::now() < end {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        if t.is_finished() {
            let _ = t.join();
        } else {
            say(&format!(
                "its start still runs {} s after the stop (a slow disk?): it ends by itself; a \
                 Node started on this folder before then runs without its link",
                START_ENDS.as_secs()
            ));
        }
    }
}

impl Drop for Started {
    fn drop(&mut self) {
        if let Some(s) = self.api_stop.take() {
            let _ = s.send(());
        }
        // The modules first (each ends at its next look), then the link, then its outbox
        // let go: parts of a stopped Node may live a little longer in the process (a
        // module's thread in its wait), and the outbox they share kept open made a Node
        // started again in the process run without its link.
        self.supervisor.stop();
        self.node.stop();
        self.node.close_outbox();
        // What holds the client and what the client holds, let go of each other: the
        // Node's sites took the pushed settings through the client (which holds the
        // sites), and the client hands settings to the modules (which hold the client).
        // Left as they were, a stopped Node stayed in memory for the life of the process.
        self.node.sites().set_pushed_settings(Arc::new(|_| {}));
        self.node.let_go();
    }
}

/// The link client in `slot`, once started and while the link runs.
fn client_of(slot: &std::sync::Weak<std::sync::Mutex<Slot>>) -> Option<LinkClient> {
    let slot = slot.upgrade()?;
    let g = slot.lock_ok();
    g.started.as_ref().map(|s| s.node.clone())
}

fn say(m: &str) {
    idn_open_protocol::log::log(&format!("link: {m}"));
}

/// Starts the link on the Node's remembered sites `sites` (its core), the modules, the
/// local MQTT endpoint (when on) and the local API on `listen` (`None`: no local API),
/// their files in the Node's state folder `state`. `name`: the Node's name. `service`:
/// the Node runs as the machine's service (updates stop and start it so; on Windows the
/// desktop worker is kept running). `cloud`: the Node's part of the site's cloud backup,
/// which runs with the modules.
///
/// Started on a thread of its own: the Node's endpoint takes its programs meanwhile. The
/// link's start opens its outbox database and writes the API's tokens; on a busy disk that
/// took seconds, and programs connecting to a Node starting (or starting again) waited
/// past their 5-second answer for it. A start that fails is logged; the Node runs on
/// without the link. A `listen` that isn't a loopback address is refused at once.
pub fn start(
    state: &Path,
    sites: Arc<dyn SiteStore>,
    name: Option<String>,
    listen: Option<SocketAddr>,
    service: bool,
    cloud: Arc<CloudCopy>,
) -> io::Result<Running> {
    if let Some(a) = listen {
        check_listen(a)?;
    }
    std::fs::create_dir_all(state)?;
    let slot: Arc<std::sync::Mutex<Slot>> = Arc::default();
    // The link's whole status and its token join, for the Node's status and its one join
    // (§N.46): reached through the slot, so the Node's core keeps no link alive.
    {
        let weak = Arc::downgrade(&slot);
        sites.set_link_status(Arc::new(move || {
            client_of(&weak).map(|c| serde_json::to_value(c.status()).unwrap_or_default())
        }));
        let weak = Arc::downgrade(&slot);
        sites.set_token_join(Arc::new(move |token: &str| {
            client_of(&weak).map(|c| c.enrol(token).map(|_| ()))
        }));
    }
    let (to, state) = (slot.clone(), state.to_owned());
    let starting = std::thread::Builder::new()
        .name("idn-link-start".into())
        .spawn(move || {
            let stopped = || to.lock_ok().stopped;
            let r = start_now(&state, sites, name, listen, service, cloud, &stopped);
            let mut g = to.lock_ok();
            match r {
                Ok(Some(s)) if !g.stopped => g.started = Some(s),
                // The Node stopped meanwhile: stopped again at once (outside the lock).
                Ok(s) => {
                    drop(g);
                    drop(s);
                }
                Err(e) => say(&format!("not started, the Node runs on without it: {e}")),
            }
        })?;
    Ok(Running {
        slot,
        starting: Some(starting),
    })
}

/// [`start`]'s work; `None` when `stopped` said, between two steps, that the Node stopped
/// meanwhile (what was started is stopped again).
fn start_now(
    state: &Path,
    sites: Arc<dyn SiteStore>,
    name: Option<String>,
    listen: Option<SocketAddr>,
    service: bool,
    cloud: Arc<CloudCopy>,
    stopped: &dyn Fn() -> bool,
) -> io::Result<Option<Started>> {
    if stopped() {
        return Ok(None);
    }
    let node = LinkClient::start(LinkConfig {
        state_dir: state.to_owned(),
        // (The Node's, not its settings file's: the store says it at each hello.)
        name: name.unwrap_or_else(default_machine_name),
        version: env!("CARGO_PKG_VERSION").into(),
        sites: Some(sites.clone()),
        settings: Some(crate::link::modules::load(state).settings),
        carrier: Some({
            let state = state.to_owned();
            Arc::new(move || crate::update::managed_by(&state).map(|m| m.product))
        }),
    })?;
    let give_up = |node: &LinkClient| {
        node.stop();
        node.close_outbox();
        node.let_go();
    };
    if stopped() {
        give_up(&node);
        return Ok(None);
    }
    // The local MQTT endpoint first, before the modules: a message the Site Manager kept
    // while the Node was stopped comes as soon as the link connects and waits for it, and
    // the modules' start (every module a `module on node` turned on: SQL, remote
    // support, polls) mustn't hold it back.
    let mqtt = crate::link::modules::load(state)
        .settings
        .mqtt
        .unwrap_or_default();
    if mqtt.enabled {
        // Never fatal: the link, the outbox and the modules run without it (a Site
        // Manager on the same machine has the MQTT port, say).
        match crate::link::bridge::start(&node, state, &mqtt) {
            Ok(addr) => say(&format!("local MQTT on {addr}")),
            Err(e) => {
                // What is sent down isn't held for it any longer.
                node.no_downlink();
                let at = mqtt
                    .loopback
                    .as_deref()
                    .unwrap_or(crate::link::bridge::default_loopback(
                        state,
                        sites.site_manager_beside(),
                    ));
                // Another port than the one taken (it said 1885 when 1885 was taken).
                let instead = match crate::link::bridge::other_loopback(at) {
                    Some(p) => format!("set [mqtt] loopback = \"127.0.0.1:{p}\" (free now)"),
                    None => "set [mqtt] loopback = \"127.0.0.1:PORT\", a port no other \
                             program uses,"
                        .to_owned(),
                };
                say(&format!(
                    "no local MQTT endpoint: {at} ({e}). Another program has the port (a Site \
                 Manager on this machine?): {instead} in node.toml, or turn the module off"
                ))
            }
        }
    } else {
        // (Off as read now: nothing is held for an endpoint that won't start.)
        node.no_downlink();
    }
    if stopped() {
        give_up(&node);
        return Ok(None);
    }
    // The modules, restarted when their settings change; their commands taken first, the
    // rest to the local API.
    let sup = Supervisor::start_as(node.clone(), state.to_owned(), service, cloud);
    sup.remote().set_interactive(interactive(service));
    // Remote support over the trust connection too, for a machine with no link
    // (idn-site-manager.md §SM.10.7).
    let remote: Arc<dyn std::any::Any + Send + Sync> = sup.remote().clone();
    sites.set_remote_support(Arc::downgrade(&remote));
    // The site's settings over the trust connection too, for a machine its Site Manager
    // doesn't reach by the link now: taken as the link's are (idn-site-manager.md §SM.5.3).
    sites.set_pushed_settings({
        let node = node.clone();
        Arc::new(move |cfg: serde_json::Value| node.take_settings(cfg))
    });
    let Some(listen) = listen else {
        // A hosted Node (idn-link.md §L.9.1): the program hosting it takes the commands,
        // once it asks for them ("unknown" until then).
        let taking = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let commands = crate::link::modules::dispatch_hosted(&node, sup.clone(), taking.clone());
        say("no local API: the program hosting the Node uses the link in-process");
        return Ok(Some(Started {
            node,
            supervisor: sup,
            api_stop: None,
            host_commands: Some(Arc::new(crate::link::handle::HostQueue {
                rx: tokio::sync::Mutex::new(commands),
                taking,
            })),
            #[cfg(windows)]
            _desktop: None,
        }));
    };
    let commands = crate::link::modules::dispatch(&node, sup.clone());
    // The programs' token: one that is there but can't be read is never replaced on its
    // own (the programs have it); the link, the modules and MQTT run, the local API
    // doesn't, and the log says how to mend it.
    let token = match crate::link::local_api::token(state) {
        Ok(t) => Some(t),
        Err(e) => {
            say(&format!(
                "local API OFF: the API token {} can't be read (or, the first time, made) \
                 ({e}); one there is never replaced on its own. Mend the file's access, or \
                 make a new one on purpose with `idn-node token --new` (programs then need \
                 the new one), then restart the Node",
                state.join("api.token").display()
            ));
            None
        }
    };
    // Off Windows, the desktop worker's own token for the session agent, which opens
    // only its endpoint (§N.48.2). (Windows: the service hands the worker it launches a
    // secret of its own.)
    #[cfg(not(windows))]
    if let Some(token) = &token
        && let Err(e) = crate::link::local_api::write_worker_token(state, token)
    {
        say(&format!("the desktop worker's token: {e}"));
    }
    let mut api_stop = None;
    match token {
        Some(t) => {
            let router =
                crate::link::local_api::router_with(node.clone(), t, commands, Some(sup.clone()));
            let (tx, rx) = tokio::sync::oneshot::channel::<()>();
            api_stop = Some(tx);
            crate::link::client::runtime().spawn(serve_api(listen, router, rx));
        }
        // Without the API, the commands for programs are answered "unknown" as they come.
        None => drop(commands),
    }
    // As a Windows service, the desktop worker on the interactive desktop so remote
    // support can see and drive it (it reaches the local API on `listen`).
    #[cfg(windows)]
    let desktop = (service && !stopped())
        .then(|| start_desktop_worker(state, listen, sup.remote().launches().clone()));
    #[cfg(not(windows))]
    let _ = service;
    Ok(Some(Started {
        node,
        supervisor: sup,
        api_stop,
        host_commands: None,
        #[cfg(windows)]
        _desktop: desktop,
    }))
}

/// The local API on `listen` until `stop`: a port that can't be had now (another program
/// holds it, the network isn't up yet) is tried again, 1 s doubling to a minute, logged
/// once when it fails and once when it is had.
async fn serve_api(
    listen: SocketAddr,
    router: axum::Router,
    mut stop: tokio::sync::oneshot::Receiver<()>,
) {
    let mut waits = idn_common::backoff::Backoff::new(
        std::time::Duration::from_secs(1),
        std::time::Duration::from_secs(60),
    );
    let mut failed = false;
    let l = loop {
        match tokio::net::TcpListener::bind(listen).await {
            Ok(l) => break l,
            Err(e) => {
                if !failed {
                    say(&format!(
                        "local API OFF for now: {listen}: {e}; tried again until it can be had"
                    ));
                    failed = true;
                }
                tokio::select! {
                    _ = tokio::time::sleep(waits.next()) => {}
                    _ = &mut stop => return,
                }
            }
        }
    };
    say(&format!(
        "local API on http://{listen}{}",
        if failed {
            " (the port was had at last)"
        } else {
            ""
        }
    ));
    let stopped = async move {
        let _ = stop.await;
    };
    if let Err(e) = crate::link::local_api::serve(l, router, stopped).await {
        say(&format!("local API ended: {e}"));
    }
}

/// How `idn-session` is started: `idn-session.exe` in IDN's programs folder, or the one
/// program a host set for its helpers (`idn_common::paths::helper`).
pub fn session_helper() -> idn_common::paths::Helper {
    idn_common::paths::helper("idn-session")
}

/// `helper`'s program and the arguments before its own as the start of a Windows command
/// line: the program always in quotes, each argument quoted as the C runtime reads it
/// back.
#[cfg(any(windows, test))]
pub fn command_line(helper: &idn_common::paths::Helper) -> String {
    let mut line = format!("\"{}\"", helper.program.display());
    for a in &helper.before {
        line.push(' ');
        line.push_str(&quote_arg(a));
    }
    line
}

/// One argument for a Windows command line: as it is when nothing in it needs quotes,
/// else in quotes with its quotes and the backslashes before them (or before the closing
/// quote) escaped.
#[cfg(any(windows, test))]
fn quote_arg(a: &str) -> String {
    if !a.is_empty() && !a.contains([' ', '\t', '\n', '\x0b', '"']) {
        return a.to_owned();
    }
    let mut q = String::from('"');
    let mut slashes = 0usize;
    for c in a.chars() {
        match c {
            '\\' => slashes += 1,
            '"' => {
                q.extend(std::iter::repeat_n('\\', slashes * 2 + 1));
                q.push('"');
                slashes = 0;
            }
            _ => {
                q.extend(std::iter::repeat_n('\\', slashes));
                q.push(c);
                slashes = 0;
            }
        }
    }
    q.extend(std::iter::repeat_n('\\', slashes * 2));
    q.push('"');
    q
}

/// The process name and command-line pattern of a desktop worker started as `helper`
/// (`idn-session.exe` and `*--desktop*` by default), for ending one left running; `None`
/// when the program's file name has characters that can't go into the query as they are.
#[cfg(any(windows, test))]
fn leftover_worker_match(helper: &idn_common::paths::Helper) -> Option<(String, String)> {
    let name = helper.program.file_name()?.to_str()?.to_owned();
    let plain = |s: &str| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ' '))
    };
    if !plain(&name) || !helper.before.iter().all(|a| plain(a)) {
        return None;
    }
    let mut like = String::from("*");
    for a in &helper.before {
        like.push_str(a);
        like.push('*');
    }
    like.push_str("--desktop*");
    Some((name, like))
}

/// Keeps the desktop worker (`idn-session.exe --desktop`, [`session_helper`]) running
/// in the active console session, each launch with a one-time secret in its environment
/// noted in `launches` (the local API takes that worker only, from that process); it
/// stops when the returned supervisor is dropped (the service ends). Nothing of the
/// worker's is in a file other users may read.
#[cfg(windows)]
fn start_desktop_worker(
    state: &Path,
    listen: SocketAddr,
    launches: Arc<crate::link::worker::Launches>,
) -> crate::link::session::HelperSupervisor {
    let helper = session_helper();
    let cmdline = format!(
        "{} --desktop --state \"{}\" --node http://{listen}",
        command_line(&helper),
        state.display()
    );
    // A desktop worker left by a service that ended without stopping it (a crash, a
    // kill): ended first, not run twice beside the new one. (Only the desktop workers:
    // the session agents, `idn-session` without `--desktop`, keep running.) At most ten
    // seconds: a stalled query doesn't hold the link and the local API from starting.
    if let Some((name, like)) = leftover_worker_match(&helper) {
        use idn_common::cmd::RunWithin;
        use std::os::windows::process::CommandExt;
        let query = format!(
            "Get-CimInstance Win32_Process -Filter \"Name='{name}'\" | \
             Where-Object {{ $_.CommandLine -like '{like}' }} | \
             Invoke-CimMethod -Name Terminate | Out-Null"
        );
        let ended = std::process::Command::new(crate::service::powershell())
            .args(["-NoProfile", "-NonInteractive", "-Command", &query])
            .creation_flags(idn_common::supervisor::CREATE_NO_WINDOW)
            .output_within(std::time::Duration::from_secs(10));
        if let Err(e) = ended {
            say(&format!(
                "the desktop workers left running weren't ended: {e}"
            ));
        }
    }
    crate::link::session::HelperSupervisor::start_desktop(cmdline, helper.env, launches)
}

#[cfg(test)]
mod tests {
    use idn_common::paths::Helper;
    use std::path::PathBuf;

    /// The session helper's program and arguments on a Windows command line, and how a
    /// desktop worker left running is told apart.
    #[test]
    fn the_session_helper_is_started_with_its_arguments() {
        // (Paths with `/`: a separator on every system the tests run on.)
        let own = Helper {
            program: PathBuf::from("C:/Program Files/IDN/idn-session.exe"),
            before: Vec::new(),
            env: Vec::new(),
        };
        assert_eq!(
            super::command_line(&own),
            r#""C:/Program Files/IDN/idn-session.exe""#
        );
        assert_eq!(
            super::leftover_worker_match(&own),
            Some(("idn-session.exe".into(), "*--desktop*".into()))
        );
        let hosted = Helper {
            program: PathBuf::from("C:/App/app.exe"),
            before: vec!["--idn-helper".into(), "idn-session".into()],
            env: vec![("IDN_HELPER_PROGRAM".into(), "C:/App/app.exe".into())],
        };
        assert_eq!(
            super::command_line(&hosted),
            r#""C:/App/app.exe" --idn-helper idn-session"#
        );
        assert_eq!(
            super::leftover_worker_match(&hosted),
            Some((
                "app.exe".into(),
                "*--idn-helper*idn-session*--desktop*".into()
            ))
        );
        // Arguments with spaces, quotes and backslashes, as the C runtime reads them.
        assert_eq!(super::quote_arg("a b"), r#""a b""#);
        assert_eq!(super::quote_arg(r#"say "hi""#), r#""say \"hi\"""#);
        assert_eq!(super::quote_arg(r"C:\a b\"), r#""C:\a b\\""#);
        assert_eq!(super::quote_arg(""), r#""""#);
        // Nothing odd goes into the query.
        let odd = Helper {
            before: vec!["it's".into()],
            ..hosted
        };
        assert_eq!(super::leftover_worker_match(&odd), None);
    }

    /// A link stopped while it starts is gone from its folder once the stop returns: the
    /// next one opens the outbox at once (it found it still open, and wasn't started).
    #[test]
    fn a_link_stopped_while_it_starts_lets_its_folder_go() {
        use crate::link::client::{LinkClient, LinkConfig};
        use std::sync::Arc;
        let d = idn_common::testing::TempDir::new("idn-node-link-start-stop");
        for ms in [0, 1, 5, 20, 100] {
            let sites = Arc::new(crate::link::sites::Standalone::open(d.path()).unwrap());
            let cloud = crate::cloud::CloudCopy::new(d.path());
            let r = super::start(d.path(), sites, Some("PC".into()), None, false, cloud).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(ms));
            drop(r);
            let again = LinkClient::start(LinkConfig {
                state_dir: d.to_path_buf(),
                name: "PC".into(),
                version: "0".into(),
                sites: None,
                settings: None,
                carrier: None,
            })
            .unwrap_or_else(|e| panic!("stopped after {ms} ms: {e}"));
            again.stop();
            again.close_outbox();
            again.let_go();
        }
    }

    /// The local API listens on loopback only.
    #[test]
    fn the_api_listens_on_loopback_only() {
        for ok in [
            "127.0.0.1:29208",
            "127.0.0.2:1",
            "[::1]:29208",
            "[::ffff:127.0.0.1]:9",
        ] {
            assert!(super::check_listen(ok.parse().unwrap()).is_ok(), "{ok}");
        }
        for bad in [
            "0.0.0.0:29208",
            "192.168.1.5:29208",
            "[::]:29208",
            "[fe80::1]:1",
        ] {
            assert!(super::check_listen(bad.parse().unwrap()).is_err(), "{bad}");
        }
    }
}
