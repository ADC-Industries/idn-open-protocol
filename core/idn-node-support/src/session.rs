//! The Node's side in a person's desktop session (IDN as a server and libraries; the
//! UI is the host program's): what the IDN tray did there besides its icon, as an [`Agent`] a host
//! embeds (a tray item of its own) or `idn session` runs with no window.
//!
//! - This session's services (`session_services`: the IDN Microphone and Speaker, X32,
//!   programs' sound, screens and webcams, the switcher and desk when set to run here),
//!   each an `idn` process kept running, their lines to the Node's log (at most ten a
//!   second), how each is doing reported.
//! - The programs with sound and the displays, when the Node's panel asks; the encoders
//!   that work here, when the Node hasn't them.
//! - Notices: another computer asking to link (its code to compare); this computer's site
//!   to confirm, or the computer waiting for approval.
//! - One agent a session (Linux: a lock file; Windows: a named mutex): a second one waits
//!   while the first runs.
//! - Windows: only the session in front runs the services; Setup's "when you log on" Node
//!   started as this user when none answers.

use crate::bridges::{AppsSetting, ReportServices, restart_event};
use idn_common::backoff::Backoff;
use idn_common::cmd::RunWithin as _;
use idn_common::supervisor::{Supervisor, Told};
use idn_common::sync::LockOk as _;
use idn_open_protocol::node::Node;
use idn_open_protocol::xml::Element;
use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How often the agent asks the Node how things are.
pub const POLL: Duration = Duration::from_secs(3);

/// A callback of the host's.
pub type Callback<T> = Arc<dyn Fn(T) + Send + Sync>;

/// How the host runs the agent ([`Agent::start`]).
#[derive(Clone)]
pub struct Config {
    /// The name it connects to the Node as.
    pub app: String,
    /// The Node's endpoint (a host's own Node, `idn_node::host`); default the machine's
    /// (`IDN_NODE`, else the service's, else this user's). The services and probes it runs
    /// use the same one (their `IDN_NODE`).
    pub endpoint: Option<String>,
    /// IDN's programs folder (where `idn` is), for a host not beside IDN's programs
    /// (default: this program's folder, or what the host set already).
    pub programs_dir: Option<PathBuf>,
    /// Whether this session runs the services now (default: Windows, the session in front;
    /// elsewhere always). Another session in front: what this one ran stops.
    pub runs_here: Arc<dyn Fn() -> bool + Send + Sync>,
    /// Called while no Node answers (default: Windows with Setup's "when you log on",
    /// this user's Node started; elsewhere nothing).
    pub no_node: Arc<dyn Fn() + Send + Sync>,
    /// A notice for the person (title, text): another computer asking to link, this
    /// computer's site to confirm, waiting for approval (default: printed).
    pub notice: Callback<(String, String)>,
    /// Each status the Node gave (a host's icon or menu follows it; default nothing).
    pub status: Callback<Element>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            app: "IDN session".into(),
            endpoint: None,
            programs_dir: None,
            runs_here: Arc::new(runs_here),
            no_node: Arc::new(no_node),
            notice: Arc::new(|(title, text)| {
                idn_common::log::log_or_stderr(&format!("{title}: {text}"))
            }),
            status: Arc::new(|_| {}),
        }
    }
}

/// The agent running ([`Agent::start`]); stopped (its services with it) by
/// [`Agent::stop`] or when dropped.
pub struct Agent {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Agent {
    /// Starts it on a thread of its own. One agent a session does the work: while another
    /// runs there (`idn-session` started at log-on, or a second program's), this one waits
    /// for it to end and calls none of `status`, `notice` and `no_node` meanwhile. A program
    /// that runs its own installs no log-on start of `idn-session` beside it.
    pub fn start(cfg: Config) -> std::io::Result<Agent> {
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let stop = stop.clone();
            std::thread::Builder::new()
                .name("idn-session".into())
                .spawn(move || run(cfg, &stop))?
        };
        Ok(Agent {
            stop,
            thread: Some(thread),
        })
    }

    /// Stops it and the services it ran. (Nobody asked for the stop of a service itself: the
    /// switcher goes back to what it did once an agent runs it again soon,
    /// [`idn_common::supervisor::stop_was_asked`].)
    pub fn stop(mut self) {
        self.end();
    }

    fn end(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // (Stopped from its own `notice` or `status` callback, on its thread: not waited
        // for, which would never end; it returns at its next look at `stop`.)
        if let Some(t) = self.thread.take()
            && t.thread().id() != std::thread::current().id()
        {
            let _ = t.join();
        }
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        self.end();
    }
}

fn run(cfg: Config, stop: &AtomicBool) {
    if let Some(d) = &cfg.programs_dir {
        idn_common::paths::set_programs_dir(d.clone());
    }
    // One agent a session runs the services: wait while another does.
    let Some(_guard) = session_guard(stop) else {
        return;
    };
    // The Node the services' lines go to, while there is one.
    let log_node: Arc<Mutex<Option<Arc<Node>>>> = Arc::default();
    // The desk: back with no wait after a crash.
    let mut sup = Supervisor::idn().at_once("mixer");
    if let Some(e) = &cfg.endpoint {
        sup = sup.env("IDN_NODE", e);
    }
    let mut sup = sup.log_to({
        let to_node = to_node(log_node.clone());
        move |args, l| {
            let line = format!("{}: {l}", args.join(" "));
            idn_common::log::log_or_stderr(&line);
            // Handed to one thread that passes them on (never waited for here: this is the
            // thread reading the service's output).
            let _ = to_node.try_send(line);
        }
    });
    let mut node: Option<Arc<Node>> = None;
    // The services by their arguments, and the restarts the Node hasn't been told yet.
    let mut ids: BTreeMap<Vec<String>, String> = BTreeMap::new();
    let mut untold: VecDeque<Told> = VecDeque::new();
    // The link code last told of: each told once.
    let mut told = String::new();
    // The Node's state last seen (`state`: "confirm", "pending", …): a notice when it
    // becomes one of those.
    let mut last_state: Option<String> = None;
    while !stop.load(Ordering::Relaxed) {
        if node.is_none() {
            node = match &cfg.endpoint {
                Some(e) => Node::connect_to(e, &cfg.app),
                None => Node::connect(&cfg.app),
            }
            .ok()
            .map(Arc::new);
        }
        *log_node.lock_ok() = node.clone();
        let status = node.as_ref().map(|n| n.status());
        let here = (cfg.runs_here)();
        match (&node, &status) {
            (Some(n), Some(Ok(s))) => {
                (cfg.status)(s.clone());
                if here {
                    let services = crate::bridges::session_services(s);
                    let want: Vec<Vec<String>> = services.iter().map(|(_, a)| a.clone()).collect();
                    ids.extend(services.iter().map(|(id, a)| (a.clone(), id.clone())));
                    let apps = s.child("apps").map(AppsSetting::from_element);
                    sup.set_window(apps.unwrap_or_default().window());
                    sup.supervise(&want);
                    untold.extend(sup.take_told());
                    tell_restarts(n, &ids, &mut untold);
                    let _ = sup.report(n, &services);
                    if s.child("audio_apps").and_then(|a| a.attr("wanted")) == Some("true") {
                        list_audio_apps(n.clone(), cfg.endpoint.clone());
                    }
                    if s.child("encoders").is_some_and(|e| e.attr("at").is_none()) {
                        report_encoders(n.clone(), cfg.endpoint.clone());
                    }
                } else {
                    sup.stop_all();
                    // Said, so the Node drops this runner's last states (all "up", they
                    // hid the states of the runner that has the services now).
                    let _ = n.request(Element::new("services_state").with_attr("here", "false"));
                }
                // Another computer asks to link (§N.32): who, and the code to compare
                // when the Node gives it (not while programs need approval: then who asks
                // only, the code shown in the Node's panel), answered in the panel.
                let asked = s
                    .child("pairs")
                    .and_then(|p| p.child("incoming"))
                    .and_then(|w| {
                        Some((w.attr("code").map(str::to_owned), w.attr("by")?.to_owned()))
                    });
                match asked {
                    Some((code, by)) => {
                        // (Told once a request: by its code, else by who asks.)
                        let key = code.clone().unwrap_or_else(|| format!("by {by}"));
                        if key != told {
                            (cfg.notice)(link_notice(&by, code.as_deref()));
                            told = key;
                        }
                    }
                    None => told.clear(),
                }
                let state = s.attr("state").unwrap_or("").to_owned();
                if last_state.as_deref() != Some(state.as_str()) {
                    if let Some(n) = state_notice(s) {
                        (cfg.notice)(n);
                    }
                    last_state = Some(state);
                }
            }
            _ => {
                // The Node gone (it may have restarted): connect again, keep what runs.
                node = None;
                (cfg.no_node)();
                if here {
                    sup.tend();
                } else {
                    sup.stop_all();
                }
                // (While no Node answers, the newest are kept.)
                untold.extend(sup.take_told());
                let over = untold.len().saturating_sub(UNTOLD_MOST);
                untold.drain(..over);
            }
        }
        let until = Instant::now() + POLL;
        while Instant::now() < until && !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(100));
            // (A program that ended is seen, and started when due, between the looks.)
            sup.tend();
        }
    }
    sup.stop_all();
}

/// Restarts kept for a Node that doesn't answer.
const UNTOLD_MOST: usize = 64;

/// Tells the Node of each restart, oldest first: a typed event, which it logs, puts on its
/// push channel and passes on. One it doesn't answer for stays for the next look.
fn tell_restarts(node: &Node, ids: &BTreeMap<Vec<String>, String>, untold: &mut VecDeque<Told>) {
    while let Some(t) = untold.front() {
        let id = ids
            .get(&t.args)
            .cloned()
            .unwrap_or_else(|| t.args.join(" "));
        let e = restart_event(&id, &id, t);
        if let Err(err) = node.event(e.level, e.name, &e.text, &e.fields) {
            // (Refused: told in this program's own log, and not again.)
            if !away(&err) {
                idn_common::log::log_or_stderr(&format!("{} (the Node: {err})", e.text));
                untold.pop_front();
                continue;
            }
            return;
        }
        untold.pop_front();
    }
}

/// Whether the Node gave no answer, rather than refusing.
fn away(e: &std::io::Error) -> bool {
    use std::io::ErrorKind as K;
    matches!(
        e.kind(),
        K::NotConnected
            | K::TimedOut
            | K::WouldBlock
            | K::BrokenPipe
            | K::ConnectionReset
            | K::ConnectionAborted
            | K::ConnectionRefused
            | K::UnexpectedEof
    )
}

/// The services' lines for the Node's log: at most ten a second, the rest counted and
/// said (a chatty service filled the Node's log; queued here, its output pipe filled and
/// a capture stalled).
fn to_node(node: Arc<Mutex<Option<Arc<Node>>>>) -> std::sync::mpsc::SyncSender<String> {
    let (tx, rx) = std::sync::mpsc::sync_channel::<String>(64);
    let _ = std::thread::Builder::new()
        .name("idn-session-log".into())
        .spawn(move || {
            let (mut second, mut sent, mut left_out) = (Instant::now(), 0u32, 0u32);
            let send = |text: &str| {
                let n = node.lock_ok().clone();
                if let Some(n) = n {
                    let _ = n.request(Element::new("log").with_attr("text", text));
                }
            };
            while let Ok(line) = rx.recv() {
                if second.elapsed() >= Duration::from_secs(1) {
                    if left_out > 0 {
                        send(&format!(
                            "… {left_out} more lines from the services not sent here"
                        ));
                    }
                    (second, sent, left_out) = (Instant::now(), 0, 0);
                }
                if sent < 10 {
                    sent += 1;
                    send(&line);
                } else {
                    left_out += 1;
                }
            }
        });
    tx
}

/// A notice for the Node's state, when it is one the person acts on: this computer's site
/// to confirm (its code compared with the Site Manager's), or waiting for approval.
fn state_notice(s: &Element) -> Option<(String, String)> {
    let code = idn_open_protocol::trust::show_code(s.attr("code").unwrap_or(""));
    let name = s.attr("name").filter(|n| !n.is_empty());
    let node = name.map_or_else(|| "IDN Node".to_owned(), |n| format!("IDN Node {n}"));
    match s.attr("state")? {
        "confirm" => Some((
            "Confirm this computer's site".into(),
            format!(
                "{node}: approved, code {code}. If the Site Manager shows the same code, confirm it in the IDN Node panel; otherwise say it doesn't."
            ),
        )),
        "pending" => Some((
            "This computer waits for approval".into(),
            format!("{node}: waiting for approval, code {code}. Approve it on the Site Manager."),
        )),
        _ => None,
    }
}

/// The right to run this session's services, held while the returned guard lives: waits
/// (saying so once) while another agent holds it; `None` when stopped meanwhile.
fn session_guard(stop: &AtomicBool) -> Option<SessionGuard> {
    let mut said = false;
    loop {
        if let Some(g) = SessionGuard::take() {
            return Some(g);
        }
        if !std::mem::replace(&mut said, true) {
            idn_common::log::log_or_stderr(
                "idn-session: another program runs this session's services; waiting while it does",
            );
        }
        let until = Instant::now() + POLL;
        while Instant::now() < until {
            if stop.load(Ordering::Relaxed) {
                return None;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// [`session_guard`]'s: Unix, the session lock file (`idn_common::supervisor::session_lock`,
/// shared with older programs); Windows, the named mutex `Local\IDN session` (owned by
/// the agent's thread, released when dropped or when the thread ends).
struct SessionGuard {
    #[cfg(unix)]
    _file: std::fs::File,
    #[cfg(windows)]
    mutex: windows_sys::Win32::Foundation::HANDLE,
}

impl SessionGuard {
    #[cfg(unix)]
    fn take() -> Option<SessionGuard> {
        idn_common::supervisor::session_lock().map(|f| SessionGuard { _file: f })
    }

    #[cfg(windows)]
    fn take() -> Option<SessionGuard> {
        use windows_sys::Win32::Foundation::{CloseHandle, WAIT_ABANDONED, WAIT_OBJECT_0};
        use windows_sys::Win32::System::Threading::{CreateMutexW, WaitForSingleObject};
        let name = idn_common::win::wide("Local\\IDN session");
        // SAFETY: a NUL-terminated name alive for the call; the handle is closed unless kept.
        unsafe {
            let m = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
            if m.is_null() {
                // No mutex to be had: run rather than wait forever.
                return Some(SessionGuard { mutex: m });
            }
            match WaitForSingleObject(m, 0) {
                WAIT_OBJECT_0 | WAIT_ABANDONED => Some(SessionGuard { mutex: m }),
                _ => {
                    CloseHandle(m);
                    None
                }
            }
        }
    }

    #[cfg(not(any(unix, windows)))]
    fn take() -> Option<SessionGuard> {
        Some(SessionGuard {})
    }
}

#[cfg(windows)]
impl Drop for SessionGuard {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::ReleaseMutex;
        if !self.mutex.is_null() {
            // SAFETY: the mutex this thread owns (taken and dropped on the agent's thread).
            unsafe {
                ReleaseMutex(self.mutex);
                CloseHandle(self.mutex);
            }
        }
    }
}

/// `idn …` with no window (Windows), its output within 10 s; the agent's Node, when set.
/// (`idn` as IDN's helper of that name: `idn_common::paths::helper`.)
fn idn_output(endpoint: Option<&str>, args: &[&str]) -> Option<std::process::Output> {
    let mut cmd = idn_common::paths::helper("idn").command();
    cmd.args(args);
    if let Some(e) = endpoint {
        cmd.env("IDN_NODE", e);
    }
    cmd.output_within(Duration::from_secs(10)).ok()
}

/// The programs with sound open in this session and the displays (the panel's "Programs'
/// sound" and "Local video sources"), told to the Node; at most every 5 s.
fn list_audio_apps(node: Arc<Node>, endpoint: Option<String>) {
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    {
        let mut last = LAST.lock_ok();
        if last.is_some_and(|t| t.elapsed() < Duration::from_secs(5)) {
            return;
        }
        *last = Some(Instant::now());
    }
    std::thread::spawn(move || {
        let Some(out) = idn_output(endpoint.as_deref(), &["audio", "apps", "--tsv"]) else {
            return;
        };
        let mut e = Element::new("audio_apps");
        for line in String::from_utf8_lossy(&out.stdout).lines().take(200) {
            let mut f = line.split('\t');
            let (Some(exe), Some(name), playing) = (f.next(), f.next(), f.next()) else {
                continue;
            };
            e = e.with_child(
                Element::new("app")
                    .with_attr("exe", exe)
                    .with_attr("name", name)
                    .with_attr(
                        "playing",
                        if playing == Some("1") {
                            "true"
                        } else {
                            "false"
                        },
                    ),
            );
        }
        let _ = node.request(e);
        let Some(out) = idn_output(endpoint.as_deref(), &["capture", "screens", "--tsv"]) else {
            return;
        };
        let mut e = Element::new("displays");
        for line in String::from_utf8_lossy(&out.stdout).lines().take(32) {
            let f: Vec<&str> = line.split('\t').collect();
            if f.len() < 8 {
                continue;
            }
            e = e.with_child(
                Element::new("display")
                    .with_attr("id", f[0])
                    .with_attr("name", f[1])
                    .with_attr("width", f[2])
                    .with_attr("height", f[3])
                    .with_attr("hz", f[4])
                    .with_attr("primary", if f[5] == "1" { "true" } else { "false" })
                    .with_attr("position", f[6])
                    .with_attr("connector", f[7])
                    .with_attr("adapter", f.get(8).copied().unwrap_or("0")),
            );
        }
        let _ = node.request(e);
    });
}

/// After a probe of the encoders that failed, the wait before the next: from the first,
/// doubled each time up to the most.
const PROBE_RETRY_FIRST: Duration = Duration::from_secs(3);
const PROBE_RETRY_MOST: Duration = Duration::from_secs(600);

/// When the encoders may be probed again after probes that failed: each one starts a
/// process that opens every encoder, too much for every [`POLL`] on a machine where it
/// always fails.
#[derive(Default)]
struct ProbePause(Option<(Backoff, Instant)>);

impl ProbePause {
    /// Whether a probe is due at `now`.
    fn due(&self, now: Instant) -> bool {
        self.0.as_ref().is_none_or(|(_, next)| now >= *next)
    }

    /// A probe failed at `now`.
    fn failed(&mut self, now: Instant) {
        let (waits, next) = self
            .0
            .get_or_insert_with(|| (Backoff::new(PROBE_RETRY_FIRST, PROBE_RETRY_MOST), now));
        *next = now + waits.next();
    }
}

/// The encoders that work in this session (`idn capture encoders --tsv`), told to the
/// Node: probed until it works once (each encoder opened; less often after each failure,
/// [`ProbePause`]), told again whenever the Node hasn't the list.
fn report_encoders(node: Arc<Node>, endpoint: Option<String>) {
    static LIST: Mutex<Option<Vec<(String, String, String)>>> = Mutex::new(None);
    static PAUSE: Mutex<ProbePause> = Mutex::new(ProbePause(None));
    static BUSY: AtomicBool = AtomicBool::new(false);
    if LIST.lock_ok().is_none() && !PAUSE.lock_ok().due(Instant::now()) {
        return;
    }
    if BUSY.swap(true, Ordering::Relaxed) {
        return;
    }
    std::thread::spawn(move || {
        let cached = LIST.lock_ok().clone();
        let list = cached.or_else(|| {
            let Some(out) = idn_output(endpoint.as_deref(), &["capture", "encoders", "--tsv"])
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            else {
                PAUSE.lock_ok().failed(Instant::now());
                return None;
            };
            let l: Vec<(String, String, String)> = out
                .lines()
                .take(32)
                .filter_map(|line| {
                    let f: Vec<&str> = line.split('\t').collect();
                    (f.len() >= 3).then(|| (f[0].to_owned(), f[1].to_owned(), f[2].to_owned()))
                })
                .collect();
            // Kept only from a probe that finished: a failed one is tried again later.
            *LIST.lock_ok() = Some(l.clone());
            Some(l)
        });
        // A failed probe isn't told as an empty list: the Node, still without one, goes
        // on asking (it took the empty list as the answer for good).
        if let Some(list) = list {
            let mut e = Element::new("encoders");
            for (p, c, by) in &list {
                e = e.with_child(
                    Element::new("encoder")
                        .with_attr("processor", p)
                        .with_attr("codec", c)
                        .with_attr("by", by),
                );
            }
            let _ = node.request(e);
        }
        BUSY.store(false, Ordering::Relaxed);
    });
}

/// Whether this session runs the services now: Windows, the session in use (connected,
/// at the console or by Remote Desktop), not one switched away from; elsewhere always.
pub fn runs_here() -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::RemoteDesktop::{
            WTS_CURRENT_SERVER_HANDLE, WTS_CURRENT_SESSION, WTSActive, WTSConnectState,
            WTSFreeMemory, WTSQuerySessionInformationW,
        };
        let mut buf: windows_sys::core::PWSTR = std::ptr::null_mut();
        let mut len = 0u32;
        // SAFETY: this session's connect state into a buffer the call allocates, read as
        // the WTS_CONNECTSTATE_CLASS it is and freed with WTSFreeMemory.
        unsafe {
            if WTSQuerySessionInformationW(
                WTS_CURRENT_SERVER_HANDLE,
                WTS_CURRENT_SESSION,
                WTSConnectState,
                &mut buf,
                &mut len,
            ) == 0
                || buf.is_null()
            {
                return true;
            }
            let state = *(buf as *const i32);
            WTSFreeMemory(buf as *mut _);
            state == WTSActive
        }
    }
    #[cfg(not(windows))]
    true
}

/// No Node answers: Windows with Setup's "when you log on" (HKLM\Software\ADC
/// Industries\IDN, NodeMode = logon), this user's Node started (`idn-node run --user`, no
/// window; at most every 10 s); elsewhere nothing.
pub fn no_node() {
    #[cfg(windows)]
    if at_logon() {
        start_user_node();
    }
}

/// Setup's choice "when you log on": no service; the Node runs as each user.
#[cfg(windows)]
pub fn at_logon() -> bool {
    use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
    static MODE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| {
        use idn_common::win::wide;
        let (key, value) = (wide("Software\\ADC Industries\\IDN"), wide("NodeMode"));
        let mut buf = [0u16; 16];
        let mut len = (buf.len() * 2) as u32;
        // SAFETY: NUL-terminated key and value names; `buf` holds the `len` bytes given.
        let r = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                key.as_ptr(),
                value.as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                buf.as_mut_ptr().cast(),
                &mut len,
            )
        };
        r == 0 && String::from_utf16_lossy(&buf[..(len as usize / 2).saturating_sub(1)]) == "logon"
    })
}

/// This user's Node (`idn-node run --user`, no window), at most every 10 s.
#[cfg(windows)]
pub fn start_user_node() -> bool {
    use std::os::windows::process::CommandExt;
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    {
        let mut last = LAST.lock_ok();
        if last.is_some_and(|t| t.elapsed() < Duration::from_secs(10)) {
            return false;
        }
        *last = Some(Instant::now());
    }
    // `idn-node` in IDN's programs folder, or the host program that carries it.
    let node = idn_common::paths::helper("idn-node");
    if !node.program.is_file() {
        return false;
    }
    let mut cmd = node.command();
    cmd.args(["run", "--user"])
        .creation_flags(idn_common::supervisor::CREATE_NO_WINDOW)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    // (It outlives this program: not owned, but none of IDN's secrets handed on.)
    idn_common::supervisor::scrub_secrets(&mut cmd);
    cmd.spawn().is_ok()
}

/// The desktop notice for a computer asking to link: with the code to compare when the
/// Node gave it, else pointing at the panel for it.
fn link_notice(by: &str, code: Option<&str>) -> (String, String) {
    let title = format!("{by} asks to link to this computer");
    let rest = "Linked computers may use this computer's screens with Remote control on.";
    let text = match code {
        Some(code) => {
            let cut = 3.min(code.len());
            format!(
                "Code {} {}. If {by} shows the same code, accept in the IDN Node panel (Linked computers); otherwise reject it. {rest}",
                &code[..cut],
                &code[cut..]
            )
        }
        None => format!(
            "Open the IDN Node panel (Linked computers): if the code there is the one {by} shows, accept; otherwise reject it. {rest}"
        ),
    };
    (title, text)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A probe that keeps failing is tried less and less often, never given up.
    #[test]
    fn failing_encoder_probes_are_spaced_out() {
        let mut p = ProbePause::default();
        let mut now = Instant::now();
        assert!(p.due(now), "the first at once");
        for wait_s in [3, 6, 12, 24, 48, 96, 192, 384, 600, 600] {
            p.failed(now);
            assert!(!p.due(now + Duration::from_secs(wait_s - 1)));
            now += Duration::from_secs(wait_s);
            assert!(p.due(now), "after {wait_s} s");
        }
    }
}
