//! A program hosting a whole site by itself: an IDN Site Manager and this machine's IDN
//! Node, both in one process, as a product that embeds the two libraries does
//! (docs/HOSTING.md, "A Site Manager and a Node in one program"):
//!
//!   cargo run -p idn-node --example hosted_site -- STATE_DIR
//!
//! The Site Manager is started first, told this machine's key; then the Node, told which
//! Site Manager is its own. The Node is in the site with no code and no approval. Both
//! are stopped on Ctrl+C or SIGTERM, the Node first. `--restart N` stops both and starts
//! them again N times in the same process.
//!
//! With `--voice-elsewhere` IDN Voice runs in a program of its own, started beside this one:
//!
//!   idn-voice-server --data STATE_DIR/site-manager
//!
//! Two of a host's calls can be made by hand while it runs, a line each on standard input,
//! answered by one line on standard output:
//!
//! - `token NAME`: a site token for Voice (`app:voice`, scope `control`), as a host issues one
//!   to a phone of its own. NAME need not be one of the site's users (`phone:7`).
//! - `withdraw NAME`: all tokens issued for NAME until now are good no more.
//!
//! The end of standard input ends nothing. (Started in the background of a terminal's shell:
//! give it `</dev/null`, or that shell stops it as it reads.) A token is a secret: whoever has
//! this program's output can sign in with it.
//!
//! Every call that waits is made on a plain thread: neither library needs a runtime of
//! the program's (each brings its own). A program that is async itself makes these calls
//! with `tokio::task::spawn_blocking`.

use idn_common::err::{invalid_input, other};
use idn_node::host as node_host;
use idn_open_protocol::trust::token::VOICE_APP;
use idn_site_manager::host as site_host;
use idn_site_manager::typed::TokenAud;
use std::io::{self, BufRead as _};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

/// What `--help` prints.
const USAGE: &str = "\
usage: hosted_site STATE_DIR [OPTIONS]

  Runs an IDN Site Manager and this machine's IDN Node in this one process until Ctrl+C
  or SIGTERM. The exit code is 1 when either failed to start or to stop in time.

  STATE_DIR             the state folder (made if missing): the Site Manager's in
                        site-manager, the Node's in node
  --discovery-port P    the Site Manager's Discovery Server (default 5959; 0: a free one)
  --api-port P          the Site Manager's HTTPS API (default 29202; 0: a free one)
  --http-port P         also the link component, on 127.0.0.1:P (default: none)
  --voice               also IDN Voice (its HTTPS port: IDN_VOICE_HTTPS, default 29203)
  --voice-elsewhere     also IDN Voice, in a program of its own: start idn-voice-server
                        --data STATE_DIR/site-manager beside this one
  --programs DIR        IDN's programs folder (default: this program's own)
  --announce            announce the site on the network (mDNS)
  --clock               the Node runs the site clock (PTP); for a new state folder
  --restart N           stop both and start them again N times in this process
  --up-for SECONDS      how long both stay up before each restart (default 10)
  --then-exit           end after the last round's time instead of waiting for Ctrl+C
  --status-every SECONDS  a status line this often (default 5)
  --start-within SECONDS  the longest each step of the start may take (default 60)
  --stop-within SECONDS   the longest each part's stop may take (default 45)
  --backup-to FILE      once up the first time: the site's backup written to FILE
  --restore-from FILE   once up the first time: the site backup FILE staged, to take the
                        site's place at the next start (use with --restart 1)
  --join-service NAME   once up the first time: a service of this program's own joins the
                        site (its folder: service-NAME); after a staging, unless
                        --join-first
  --join-first          the service joins before the backup is staged
  --join-wait SECONDS   how long after the staging the service joins (default 0)

  IDN_SITE_PASSWORD     the site password, set at each start (default: none set)
  IDN_API_KEY           the link component's API key (default: one made and kept)
  HOSTED_SITE_BACKUP_PASSPHRASE  the passphrase of --backup-to and --restore-from

  While it runs, a line each on standard input:
  token NAME            a site token for IDN Voice (app:voice, control) for NAME
  withdraw NAME         NAME's tokens issued until now withdrawn";

/// What the line said once both parts are up starts with.
pub const BOTH_UP: &str = "both up:";
/// What the line said once both parts have stopped starts with.
pub const BOTH_STOPPED: &str = "both stopped";
/// How often the two parts are looked at, and the commands taken.
const LOOK: Duration = Duration::from_millis(100);
/// What a line that is no command is answered with.
const COMMANDS: &str = "commands: token NAME | withdraw NAME";

/// Where the program's lines go.
pub type Say = Arc<dyn Fn(&str) + Send + Sync>;

/// What to run ([`run`]).
#[derive(Debug, Clone)]
pub struct Options {
    /// The state folder: each part has a folder of its own in it.
    pub state: PathBuf,
    /// The Node's endpoint. A product uses the machine's
    /// (`idn_open_protocol::node::system_endpoint()`), so that IDN's other programs find
    /// its Node; here one of this process's own, beside any Node the machine has.
    pub endpoint: String,
    pub discovery_port: u16,
    pub api_port: u16,
    pub http_port: Option<u16>,
    pub voice: bool,
    /// Voice too, in a program of its own.
    pub voice_elsewhere: bool,
    /// IDN's programs folder, given to both parts.
    pub programs_dir: Option<PathBuf>,
    pub announce: bool,
    pub clock: bool,
    pub restarts: u32,
    pub up_for: Duration,
    pub then_exit: bool,
    pub status_every: Duration,
    pub start_within: Duration,
    pub stop_within: Duration,
    /// Once up the first time: the site's backup written here.
    pub backup_to: Option<PathBuf>,
    /// Once up the first time: this site backup staged for the next start.
    pub restore_from: Option<PathBuf>,
    /// Once up the first time: a service of this program's own joined to the site.
    pub join_service: Option<String>,
    /// The service joins before the staging, not after.
    pub join_first: bool,
    /// How long after the staging the service joins.
    pub join_wait: Duration,
    /// The passphrase of the backup written or staged.
    pub backup_passphrase: String,
}

impl Options {
    /// The defaults, with the state in `state`.
    pub fn new(state: PathBuf) -> Options {
        Options {
            state,
            endpoint: own_endpoint(),
            discovery_port: idn_open_protocol::discovery::ds::DEFAULT_PORT,
            api_port: idn_site_manager::PANEL_PORT,
            http_port: None,
            voice: false,
            voice_elsewhere: false,
            programs_dir: None,
            announce: false,
            clock: false,
            restarts: 0,
            up_for: Duration::from_secs(10),
            then_exit: false,
            status_every: Duration::from_secs(5),
            start_within: Duration::from_secs(60),
            stop_within: Duration::from_secs(45),
            backup_to: None,
            restore_from: None,
            join_service: None,
            join_first: false,
            join_wait: Duration::ZERO,
            backup_passphrase: String::new(),
        }
    }

    /// The command line's; `None`: help asked for.
    pub fn read(mut args: impl Iterator<Item = String>) -> Result<Option<Options>, String> {
        let mut o = Options::new(PathBuf::new());
        // (From the environment: a command line is seen by every program.)
        o.backup_passphrase = std::env::var("HOSTED_SITE_BACKUP_PASSPHRASE").unwrap_or_default();
        while let Some(a) = args.next() {
            if a == "--programs" {
                let d = args.next().filter(|d| !d.is_empty());
                o.programs_dir = Some(d.ok_or("--programs: a folder after it")?.into());
                continue;
            }
            let mut number = |most: u64| -> Result<u64, String> {
                let v = args.next().ok_or(format!("{a}: a number after it"))?;
                v.parse::<u64>()
                    .ok()
                    .filter(|n| *n <= most)
                    .ok_or(format!("{a} {v}: a number, 0 to {most}"))
            };
            let port = u64::from(u16::MAX);
            let day = 86_400;
            match a.as_str() {
                "-h" | "--help" => return Ok(None),
                "--discovery-port" => o.discovery_port = number(port)? as u16,
                "--api-port" => o.api_port = number(port)? as u16,
                "--http-port" => o.http_port = Some(number(port)? as u16),
                "--voice" => o.voice = true,
                "--voice-elsewhere" => o.voice_elsewhere = true,
                "--announce" => o.announce = true,
                "--clock" => o.clock = true,
                "--restart" => o.restarts = number(1_000_000)? as u32,
                "--up-for" => o.up_for = Duration::from_secs(number(day)?),
                "--then-exit" => o.then_exit = true,
                "--status-every" => o.status_every = Duration::from_secs(number(day)?.max(1)),
                "--start-within" => o.start_within = Duration::from_secs(number(day)?.max(1)),
                "--stop-within" => o.stop_within = Duration::from_secs(number(day)?.max(1)),
                "--backup-to" => {
                    o.backup_to = Some(args.next().ok_or("--backup-to: a file")?.into())
                }
                "--restore-from" => {
                    o.restore_from = Some(args.next().ok_or("--restore-from: a file")?.into());
                }
                "--join-service" => {
                    o.join_service = Some(args.next().ok_or("--join-service: a name")?);
                }
                "--join-first" => o.join_first = true,
                "--join-wait" => o.join_wait = Duration::from_secs(number(day)?),
                // (An option mistyped isn't a state folder.)
                s if s.starts_with('-') => return Err(format!("{s}: no such option")),
                s if o.state.as_os_str().is_empty() => o.state = s.into(),
                s => return Err(format!("{s}: one state folder only")),
            }
        }
        if o.state.as_os_str().is_empty() {
            return Err("no state folder given".into());
        }
        Ok(Some(o))
    }
}

/// An endpoint of this process's own for its Node. (A socket's path is short: in the
/// runtime folder, not the state folder.)
fn own_endpoint() -> String {
    let pid = std::process::id();
    if cfg!(windows) {
        return format!(r"\\.\pipe\idn-hosted-site-{pid}");
    }
    let dir = std::env::var("XDG_RUNTIME_DIR")
        .ok()
        .filter(|d| !d.is_empty())
        .unwrap_or_else(|| "/tmp".into());
    format!("{dir}/idn-hosted-site-{pid}.sock")
}

fn main() -> ExitCode {
    // First, before any thread: memory freed over days given back to the system.
    let _ = idn_common::memory::tune();
    // (Arguments that aren't UTF-8 are read lossily.)
    let args = std::env::args_os()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned());
    let o = match Options::read(args) {
        Ok(Some(o)) => o,
        Ok(None) => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            eprintln!("hosted_site: {e}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    // The one logger of the process: both libraries' own lines come here.
    idn_open_protocol::log::set_logger(|m| {
        idn_open_protocol::log::to_stderr(&format!("library: {m}"));
    });
    if let Some(e) = node_host::running_node() {
        println!(
            "a Node answers on {e} already: a product would be its client; this one runs beside it"
        );
    }
    let say: Say = Arc::new(|l: &str| println!("{l}"));
    let r = signals().and_then(|stop| run(&o, &stop, &typed()?, &say));
    // (A part that didn't stop in time ends with the process, here.)
    match r {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("hosted_site: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Something comes at each Ctrl+C or SIGTERM. The program's own to watch: a hosted Site
/// Manager and a hosted Node take no signals.
fn signals() -> io::Result<Receiver<()>> {
    let (tx, rx) = channel();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    std::thread::Builder::new()
        .name("signals".into())
        .spawn(move || {
            while rt.block_on(one_signal()).is_ok() {
                if tx.send(()).is_err() {
                    return;
                }
            }
        })?;
    Ok(rx)
}

/// The lines of standard input as they come. At its end no more do, and that is all.
fn typed() -> io::Result<Receiver<String>> {
    let (tx, rx) = channel();
    // (A thread of its own: reading waits, also when the program stops, which it doesn't
    // hold up.)
    std::thread::Builder::new()
        .name("commands".into())
        .spawn(move || {
            let mut from = io::stdin().lock();
            let mut line = Vec::new();
            // (Text that isn't UTF-8 is read lossily.)
            while from.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
                let text = String::from_utf8_lossy(&line).trim().to_owned();
                if tx.send(text).is_err() {
                    return;
                }
                line.clear();
            }
        })?;
    Ok(rx)
}

#[cfg(unix)]
async fn one_signal() -> io::Result<()> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate())?;
    tokio::select! {
        r = tokio::signal::ctrl_c() => r,
        _ = term.recv() => Ok(()),
    }
}

#[cfg(not(unix))]
async fn one_signal() -> io::Result<()> {
    tokio::signal::ctrl_c().await
}

/// Runs both parts as `o` says until something comes on `stop` (or its sender is gone),
/// or the last round's time is over with [`Options::then_exit`]. The `commands` that come
/// meanwhile are done as they come (their sender gone: none come any more), one between two
/// rounds once the site is there again. The error: a part that failed to start or stop, or not
/// in time; whatever ran was told to stop first.
pub fn run(
    o: &Options,
    stop: &Receiver<()>,
    commands: &Receiver<String>,
    say: &Say,
) -> io::Result<()> {
    let mut seen = Seen::default();
    let mut commands = Commands {
        lines: commands,
        issued: Vec::new(),
    };
    for round in 0..=o.restarts {
        if round > 0 {
            // (Asked to stop while the round before was stopping.)
            if stop.try_recv().is_ok() {
                return Ok(());
            }
            say(&format!("starting again ({round} of {})", o.restarts));
        }
        let parts = Parts::start(o, say)?;
        // (Kept until the round's stop: its membership ends with it.)
        let _service = if round == 0 {
            match first_round(&parts.site, o, say) {
                Ok(s) => s,
                Err(e) => {
                    let _ = parts.stop(o.stop_within);
                    return Err(e);
                }
            }
        } else {
            None
        };
        let last = round == o.restarts;
        let up_for = (!last || o.then_exit).then_some(o.up_for);
        let stayed = stay(&parts, o, up_for, stop, &mut commands, &mut seen, say);
        let stopped = parts.stop(o.stop_within);
        if stopped.is_ok() {
            say(BOTH_STOPPED);
        }
        match (stayed, stopped) {
            (Ok(End::TimeOver), Ok(())) => {}
            (Ok(End::Asked), Ok(())) => return Ok(()),
            (Err(e), Ok(())) | (Ok(_), Err(e)) => return Err(e),
            (Err(a), Err(b)) => return Err(other(format_args!("{a}; {b}"))),
        }
    }
    Ok(())
}

/// What the first round does once the Site Manager is started, as the options say: a
/// backup written, a service of this program's own joined, a backup staged for the next
/// start. The joined service's membership.
fn first_round(
    site: &site_host::Handle,
    o: &Options,
    say: &Say,
) -> io::Result<Option<Arc<idn_open_protocol::trust::Enrollment>>> {
    let passphrase = &o.backup_passphrase;
    let join = || -> io::Result<Option<Arc<idn_open_protocol::trust::Enrollment>>> {
        let Some(name) = &o.join_service else {
            return Ok(None);
        };
        let e = site.join_own_site(
            &o.state.join(format!("service-{name}")),
            name,
            idn_open_protocol::trust::DeviceRole::App,
        )?;
        say(&format!("service {name} joined the site"));
        Ok(Some(e))
    };
    if let Some(file) = &o.backup_to {
        std::fs::write(file, site.backup(passphrase)?)?;
        say(&format!("backup written to {}", file.display()));
    }
    let mut service = None;
    if o.join_first {
        service = join()?;
    }
    if let Some(file) = &o.restore_from {
        let m = site.stage_restore(&std::fs::read(file)?, passphrase, false, false)?;
        say(&format!(
            "backup of {} staged for the next start",
            m.created
        ));
        if let Some(first) = &m.stop_first {
            say(first);
        }
        std::thread::sleep(o.join_wait);
    }
    if !o.join_first {
        service = join()?;
    }
    Ok(service)
}

/// The commands typed, and what became of them.
struct Commands<'a> {
    lines: &'a Receiver<String>,
    /// The tokens issued here and not withdrawn: for whom, and when each ends (Unix seconds).
    issued: Vec<(String, u64)>,
}

impl Commands<'_> {
    /// Those that came since the last time done on `site`, each answered with one line.
    fn take(&mut self, site: &site_host::Handle, say: &Say) {
        while let Ok(line) = self.lines.try_recv() {
            let words: Vec<&str> = line.split_whitespace().collect();
            match words[..] {
                [] => {}
                ["token", name] => say(&self.token(site, name)),
                ["withdraw", name] => say(&self.withdraw(site, name)),
                _ => say(COMMANDS),
            }
        }
    }

    /// `token NAME TOKEN`. (A host asks its own rules first whether NAME may have it: the
    /// Site Manager checks no role here.)
    fn token(&mut self, site: &site_host::Handle, name: &str) -> String {
        let aud = TokenAud {
            engine: VOICE_APP.to_owned(),
            machine: None,
        };
        match site.issue_token(name, &aud, "control", None) {
            Ok(made) => {
                let ends = made["exp"].as_u64().unwrap_or(0);
                self.issued.push((name.to_owned(), ends));
                format!(
                    "token {name} {}",
                    made["token"].as_str().unwrap_or_default()
                )
            }
            Err(e) => format!("token {name}: refused: {}: {e}", e.code.as_str()),
        }
    }

    /// `withdraw NAME: N token(s) …`, `N` those issued here that hadn't ended: the site
    /// withdraws all there are by their time, and keeps no count.
    fn withdraw(&mut self, site: &site_host::Handle, name: &str) -> String {
        if let Err(e) = site.withdraw_tokens(name) {
            return format!("withdraw {name}: refused: {}: {e}", e.code.as_str());
        }
        let now = idn_common::epoch::secs();
        let good = |(n, ends): &&(String, u64)| n == name && *ends > now;
        let count = self.issued.iter().filter(good).count();
        self.issued.retain(|(n, _)| n != name);
        format!("withdraw {name}: {count} token(s) of this run withdrawn, and any issued before it")
    }
}

/// Why both parts are to stop.
enum End {
    /// The program was asked to stop.
    Asked,
    /// The round's time is over.
    TimeOver,
}

/// Waits until both parts are up (an error when they aren't in time), then until they
/// are to stop, with a status line now and then.
fn stay(
    parts: &Parts,
    o: &Options,
    up_for: Option<Duration>,
    stop: &Receiver<()>,
    commands: &mut Commands<'_>,
    seen: &mut Seen,
    say: &Say,
) -> io::Result<End> {
    let began = Instant::now();
    let mut up: Option<Instant> = None;
    let mut told: Option<Instant> = None;
    loop {
        let now = parts.look(seen);
        match up {
            None if now.up() => {
                up = Some(Instant::now());
                say(&format!(
                    "{BOTH_UP} the Site Manager on port {}, the Node in its site, after {:.1} s",
                    parts.site.discovery_port(),
                    began.elapsed().as_secs_f32()
                ));
            }
            None if began.elapsed() >= o.start_within => {
                return Err(timed_out(format!(
                    "the Node wasn't in its site within {:?} ({})",
                    o.start_within,
                    now.line()
                )));
            }
            Some(at) if up_for.is_some_and(|t| at.elapsed() >= t) => return Ok(End::TimeOver),
            _ => {}
        }
        if told.is_none_or(|t| t.elapsed() >= o.status_every) {
            told = Some(Instant::now());
            say(&format!("status: {}", now.line()));
        }
        commands.take(&parts.site, say);
        match stop.recv_timeout(LOOK) {
            Err(RecvTimeoutError::Timeout) => {}
            Ok(()) | Err(RecvTimeoutError::Disconnected) => return Ok(End::Asked),
        }
    }
}

/// The site's events read so far.
#[derive(Default)]
struct Seen {
    /// The place to read on from. (Kept over a restart: the site's events are kept in its
    /// folder, their numbers go on.)
    next: u64,
    count: usize,
}

/// How the two parts do now.
struct Now {
    membership: node_host::SiteStatus,
    /// The Site Manager has the Node's machine online.
    online: bool,
    machines: usize,
    events: usize,
}

impl Now {
    /// Both sides say so: the Node is in the site, and the site has it online.
    fn up(&self) -> bool {
        self.membership.state == "enrolled" && self.membership.connected && self.online
    }

    fn line(&self) -> String {
        let m = &self.membership;
        let why = m
            .error
            .as_ref()
            .map_or(String::new(), |e| format!(" ({e})"));
        format!(
            "site {}{}{why}, Node {}, {} machine(s), {} event(s)",
            m.state,
            if m.connected { ", connected" } else { "" },
            if self.online { "online" } else { "offline" },
            self.machines,
            self.events
        )
    }
}

/// The Site Manager and the Node running in this process.
struct Parts {
    site: site_host::Handle,
    node: node_host::Handle,
    /// The Node's machine, as the site lists it.
    fingerprint: String,
}

impl Parts {
    /// Starts the Site Manager, then the Node beside it. An error: nothing of the two runs
    /// on (but one that is late, which the error names).
    fn start(o: &Options, say: &Say) -> io::Result<Parts> {
        let (site_dir, node_dir) = (o.state.join("site-manager"), o.state.join("node"));
        std::fs::create_dir_all(&site_dir)?;
        std::fs::create_dir_all(&node_dir)?;
        first_settings(&node_dir, o.clock)?;
        if o.voice_elsewhere {
            say(&format!(
                "Voice runs in a program of its own: idn-voice-server --data {}",
                site_dir.display()
            ));
        }
        let place = node_host::Place {
            state: node_dir,
            endpoint: o.endpoint.clone(),
            system: false,
        };
        // This machine's key, made the first time: with it the Site Manager issues the
        // Node its certificate at the first start, and never counts it as another machine.
        let spki = node_host::device_spki_hex(&place)?;
        let key = idn_common::hex::unhex(&spki).ok_or_else(|| other("the Node's key: not hex"))?;
        let fingerprint = idn_open_protocol::trust::pki::key_fingerprint(&key);

        let (opts, dir, lines) = (o.clone(), site_dir.clone(), say.clone());
        let site = within("the Site Manager's start", o.start_within, move || {
            start_site(&opts, dir, spki, lines)
        })??;
        // (The site runs on without its API or its link when a port is taken. A host
        // decides what that means to it; here it is a failed start.)
        let missing = [
            ("API", site.api_error()),
            ("link component", site.link_error()),
        ]
        .into_iter()
        .find_map(|(part, why)| Some(format!("the Site Manager's {part}: {}", why?)));
        if let Some(why) = missing {
            return Err(and_stop(other(why), site, o.stop_within));
        }

        // The port it got: the Node reaches the site there, whatever it was at the start
        // before.
        let server = format!("127.0.0.1:{}", site.discovery_port());
        let cfg = node_host::Config {
            own_site_manager: Some((site_dir, server)),
            programs_dir: o.programs_dir.clone(),
            ..node_host::Config::hosted(place)
        };
        let node = within("the Node's start", o.start_within, move || {
            node_host::start(cfg)
        })
        .flatten();
        match node {
            Ok(node) => Ok(Parts {
                site,
                node,
                fingerprint,
            }),
            Err(e) => {
                let e = io::Error::new(e.kind(), format!("the Node didn't start: {e}"));
                Err(and_stop(e, site, o.stop_within))
            }
        }
    }

    /// How both do now, the site's new events read.
    fn look(&self, seen: &mut Seen) -> Now {
        loop {
            // (A page at a time.)
            let got = self.site.events(seen.next);
            seen.next = got.next;
            seen.count += got.events.len();
            if got.events.is_empty() {
                break;
            }
        }
        let machines = self.site.device_health();
        Now {
            membership: self.node.site_status(),
            online: machines
                .iter()
                .any(|d| d.fingerprint == self.fingerprint && d.online),
            machines: machines.len(),
            events: seen.count,
        }
    }

    /// Stops the Node, then the Site Manager (also when the Node's stop failed), each
    /// within `limit`.
    fn stop(self, limit: Duration) -> io::Result<()> {
        let Parts { site, node, .. } = self;
        let node = within("the Node's stop", limit, move || node.stop())
            .flatten()
            .map_err(|e| io::Error::new(e.kind(), format!("stopping the Node: {e}")));
        match (node, stop_site(site, limit)) {
            (Err(a), Err(b)) => Err(other(format_args!("{a}; {b}"))),
            (a, b) => a.and(b),
        }
    }
}

/// The Site Manager started in `dir`, for this machine with the key `spki` (hex).
fn start_site(o: &Options, dir: PathBuf, spki: String, say: Say) -> io::Result<site_host::Handle> {
    use idn_site_manager::link::server;
    let link = match o.http_port {
        Some(port) => Some(site_host::LinkComponent {
            http: ([127, 0, 0, 1], port).into(),
            api_key: idn_site_manager::link::api_key(&dir, None)?,
            server: server::Config {
                // (Nobody on the internet asked for this machine's address.)
                off_site: server::OffSite {
                    stun: Vec::new(),
                    ..Default::default()
                },
                ..Default::default()
            },
        }),
        None => None,
    };
    site_host::start(
        site_host::Config {
            dir,
            passphrase: None,
            discovery_port: o.discovery_port,
            discovery_public: Vec::new(),
            api_port: Some(o.api_port),
            announce: o.announce,
            open_new_site: None,
            password: idn_common::switches::value("IDN_SITE_PASSWORD"),
            restored: false,
            host: Some((spki, idn_open_protocol::discovery::hostname())),
            node: Some(o.endpoint.clone()),
            voice: o.voice || o.voice_elsewhere,
            voice_elsewhere: o.voice_elsewhere,
            voice_https: None,
            messaging: None,
            programs_dir: o.programs_dir.clone(),
            log_name: None,
            link,
        },
        move |line| say(&format!("site manager: {line}")),
    )
}

fn stop_site(site: site_host::Handle, limit: Duration) -> io::Result<()> {
    within("the Site Manager's stop", limit, move || site.stop())
}

/// The Site Manager stopped after `e`, which is given back (with what went wrong then).
fn and_stop(e: io::Error, site: site_host::Handle, limit: Duration) -> io::Error {
    match stop_site(site, limit) {
        Ok(()) => e,
        Err(late) => other(format_args!("{e}; {late}")),
    }
}

/// A new Node's settings: it never looks for a site on the network (a new one joins the
/// one it finds), and takes no PTP ports unless `clock`. Settings there already stay.
fn first_settings(node_dir: &std::path::Path, clock: bool) -> io::Result<()> {
    let file = node_dir.join(idn_node::server::SETTINGS_FILE);
    if file.exists() {
        return Ok(());
    }
    std::fs::write(
        file,
        format!("auto_site = false\n\n[clock]\non = {clock}\n"),
    )
}

/// `f` run on a thread of its own and waited for, `limit` at most. One that is late goes
/// on by itself; what it gives is dropped (a part's handle dropped stops that part).
fn within<T: Send + 'static>(
    what: &str,
    limit: Duration,
    f: impl FnOnce() -> T + Send + 'static,
) -> io::Result<T> {
    if limit.is_zero() {
        return Err(invalid_input(format_args!("{what}: no time given")));
    }
    let (tx, rx) = channel();
    std::thread::Builder::new()
        .name("host-call".into())
        .spawn(move || {
            let _ = tx.send(f());
        })?;
    rx.recv_timeout(limit).map_err(|e| match e {
        RecvTimeoutError::Timeout => timed_out(format!("{what} took over {limit:?}")),
        RecvTimeoutError::Disconnected => other(format_args!("{what} panicked")),
    })
}

fn timed_out(text: String) -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, text)
}
