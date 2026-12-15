//! A Cloudflare Tunnel run by the Site Manager (idn-site-manager.md §SM.17, part 4):
//! `cloudflared` (installed separately) started, kept running by the shared rules
//! (`idn_common::supervisor::Keeper`) and ended with it, its address added to the ones
//! machines are given (idn-link.md §L.4.5).

use idn_common::supervisor::{ChildSpec, Event, Keeper};
use idn_common::sync::LockOk as _;
use serde::Serialize;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The program not found: looked for again this often.
const LOOK_AGAIN: Duration = Duration::from_secs(60);
/// cloudflared's own error lines: at most one to the log this often.
const ERR_EVERY: Duration = Duration::from_secs(10);
/// The link's WebSocket path on the HTTP port.
const LINK_PATH: &str = "/idn/link";

/// Which tunnel.
#[derive(Clone, PartialEq, Eq)]
pub enum Mode {
    /// One made in Cloudflare's dashboard: its token, and the public name it serves (if
    /// given: added to the machines' addresses).
    Token { token: String, host: Option<String> },
    /// A throwaway `trycloudflare.com` name, for trying.
    Quick,
}

impl Mode {
    pub fn name(&self) -> &'static str {
        match self {
            Mode::Token { .. } => "token",
            Mode::Quick => "quick",
        }
    }
}

/// The tunnel's settings (`IDN_TUNNEL…`, `IDN_CLOUDFLARED`).
#[derive(Clone)]
pub struct Settings {
    pub mode: Mode,
    /// `IDN_CLOUDFLARED`; `None`: looked for on the `PATH` (on Windows also
    /// `cloudflared\cloudflared.exe` under `%ProgramFiles(x86)%` and `%ProgramFiles%`),
    /// every minute until it is there.
    pub program: Option<PathBuf>,
    /// Where a quick tunnel sends its requests: the Site Manager's HTTP port on loopback.
    pub target: String,
}

impl std::fmt::Debug for Settings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let host = match &self.mode {
            Mode::Token { host, .. } => host.clone(),
            Mode::Quick => None,
        };
        f.debug_struct("Settings")
            .field("mode", &self.mode.name())
            .field("host", &host)
            .field("program", &self.program)
            .field("target", &self.target)
            .finish()
    }
}

fn bad(m: impl std::fmt::Display) -> io::Error {
    idn_common::err::invalid_input(m.to_string())
}

impl Settings {
    /// From `IDN_TUNNEL`, `IDN_TUNNEL_TOKEN`, `IDN_TUNNEL_HOST`, `IDN_CLOUDFLARED` and
    /// `IDN_HTTP` (the port a quick tunnel reaches); `None` when `IDN_TUNNEL` is unset or
    /// off.
    pub fn from_env() -> io::Result<Option<Settings>> {
        use idn_common::switches::value;
        Settings::parse(
            value("IDN_TUNNEL").as_deref(),
            value("IDN_TUNNEL_TOKEN").as_deref(),
            value("IDN_TUNNEL_HOST").as_deref(),
            value("IDN_CLOUDFLARED").as_deref(),
            value("IDN_HTTP")
                .as_deref()
                .unwrap_or(crate::config::DEFAULT_HTTP),
        )
    }

    pub(crate) fn parse(
        mode: Option<&str>,
        token: Option<&str>,
        host: Option<&str>,
        program: Option<&str>,
        http: &str,
    ) -> io::Result<Option<Settings>> {
        let Some(mode) = mode.map(str::trim).filter(|m| !m.is_empty()) else {
            return Ok(None);
        };
        if idn_common::switches::says_off(mode) {
            return Ok(None);
        }
        let mode = match mode.to_ascii_lowercase().as_str() {
            "token" => {
                let token = token.map(str::trim).unwrap_or("");
                if token.is_empty() {
                    return Err(bad("IDN_TUNNEL=token: IDN_TUNNEL_TOKEN isn't set"));
                }
                let host = host
                    .map(|h| h.trim().trim_end_matches('.').to_ascii_lowercase())
                    .filter(|h| !h.is_empty());
                if let Some(h) = &host
                    && !host_name(h)
                {
                    return Err(bad(format!("IDN_TUNNEL_HOST: {h}: a DNS name")));
                }
                Mode::Token {
                    token: token.to_owned(),
                    host,
                }
            }
            "quick" => Mode::Quick,
            other => return Err(bad(format!("IDN_TUNNEL: {other}: token, quick or off"))),
        };
        let http: SocketAddr = http
            .trim()
            .parse()
            .map_err(|e| bad(format!("IDN_HTTP: {http}: {e}")))?;
        Ok(Some(Settings {
            mode,
            program: program
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .map(PathBuf::from),
            target: target_of(http),
        }))
    }
}

impl Settings {
    /// The Site Manager's HTTP address as it finally is (a port given on the command line
    /// after `IDN_HTTP` was read: the Node's `--http-port`): a quick tunnel reaches it.
    pub fn set_http(&mut self, http: SocketAddr) {
        self.target = target_of(http);
    }
}

/// A DNS name (letters, digits, `-`, dots; two labels at least).
fn host_name(h: &str) -> bool {
    h.len() <= 253
        && h.split('.').count() >= 2
        && h.split('.').all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

/// The HTTP address on loopback (a wildcard address is reached at loopback).
fn target_of(http: SocketAddr) -> String {
    let ip = match http.ip() {
        std::net::IpAddr::V4(v) if v.is_unspecified() => std::net::Ipv4Addr::LOCALHOST.into(),
        std::net::IpAddr::V6(v) if v.is_unspecified() => std::net::Ipv6Addr::LOCALHOST.into(),
        ip => ip,
    };
    format!("http://{}", SocketAddr::new(ip, http.port()))
}

/// The link's address at `host` through the tunnel.
fn link_url(host: &str) -> String {
    format!("wss://{host}{LINK_PATH}")
}

/// cloudflared's arguments and the environment it is given (the token there, never on
/// its command line: other users can read that).
pub(crate) fn command(s: &Settings) -> (Vec<String>, Vec<(String, String)>) {
    match &s.mode {
        Mode::Token { token, .. } => (
            vec!["tunnel".into(), "--no-autoupdate".into(), "run".into()],
            vec![("TUNNEL_TOKEN".into(), token.clone())],
        ),
        Mode::Quick => (
            vec![
                "tunnel".into(),
                "--no-autoupdate".into(),
                "--url".into(),
                s.target.clone(),
            ],
            Vec::new(),
        ),
    }
}

/// The name a quick tunnel says it got: only cloudflared's banner line, the address
/// alone between `|` bars (`… INF |  https://<words>.trycloudflare.com  |`). Any other
/// line naming such an address (an error, a request) is not taken.
pub(crate) fn quick_name(line: &str) -> Option<String> {
    let inner = line.trim_end().strip_suffix('|')?;
    let (_, inner) = inner.rsplit_once('|')?;
    let url = inner.trim();
    let host = url.strip_prefix("https://")?;
    let host = host.strip_suffix('/').unwrap_or(host);
    if host.is_empty()
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
    {
        return None;
    }
    let host = host.to_ascii_lowercase();
    (host.ends_with(".trycloudflare.com") && host_name(&host) && host != "api.trycloudflare.com")
        .then_some(host)
}

/// A line saying a connection to Cloudflare's edge is up.
fn connected_line(line: &str) -> bool {
    line.contains("Registered tunnel connection")
}

/// One of cloudflared's error lines.
fn error_line(line: &str) -> bool {
    line.contains(" ERR ") || line.starts_with("ERR ")
}

/// The program to run: `IDN_CLOUDFLARED` if set (and there), else `cloudflared` on the
/// `PATH` (Windows: also its installer's folder).
fn find_program(s: &Settings) -> Option<PathBuf> {
    if let Some(p) = &s.program {
        return p.is_file().then(|| p.clone());
    }
    let exe = if cfg!(windows) {
        "cloudflared.exe"
    } else {
        "cloudflared"
    };
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    if cfg!(windows) {
        for v in ["ProgramFiles(x86)", "ProgramFiles"] {
            if let Some(d) = std::env::var_os(v) {
                dirs.push(Path::new(&d).join("cloudflared"));
            }
        }
    }
    dirs.into_iter().map(|d| d.join(exe)).find(|p| p.is_file())
}

/// The tunnel's state for the API (`GET /api/reach`, `tunnel`).
#[derive(Debug, Clone, Default, Serialize)]
pub struct Status {
    pub mode: String,
    /// The link's address through it (`wss://…/idn/link`), once known.
    pub address: Option<String>,
    /// cloudflared says it is connected to Cloudflare.
    pub connected: bool,
    /// Times it was started again after it ended.
    pub restarts: u32,
    /// Why it isn't running, or its last error line.
    pub error: Option<String>,
    /// Which run of [`run`] this is: an ended run's last lines (read after its task was
    /// ended) change no other run's status, nor bring back one taken away.
    #[serde(skip)]
    run: u64,
}

/// One run of cloudflared, as its lines are read.
struct RunNow {
    /// It was started before (the next start is a restart).
    started_once: bool,
    /// A quick tunnel's name may still come: the first banner only, and only before the
    /// first registered connection (a later line naming an address isn't the tunnel's).
    may_name: bool,
    /// When an error line last went to the log.
    last_err: Option<Instant>,
}

/// Changes the tunnel's status with `f` when it is run `run`'s; else (off, another run's)
/// leaves it as it is.
fn set_for(status: &Mutex<Option<Status>>, run: u64, f: &mut dyn FnMut(&mut Status)) {
    if let Some(st) = status.lock_ok().as_mut().filter(|st| st.run == run) {
        f(st);
    }
}

/// Runs the tunnel until the task is ended (cloudflared ends with it: its keeper dropped).
/// `on_address`: the link's address through it, when it is known or changes.
pub(crate) async fn run(
    s: Settings,
    status: Arc<Mutex<Option<Status>>>,
    on_address: impl Fn(String) + Send + Sync + 'static,
) {
    let fixed = match &s.mode {
        Mode::Token { host: Some(h), .. } => Some(link_url(h)),
        _ => None,
    };
    static RUNS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let this = RUNS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    *status.lock_ok() = Some(Status {
        mode: s.mode.name().to_owned(),
        address: fixed.clone(),
        run: this,
        ..Default::default()
    });
    if let Some(a) = &fixed {
        on_address(a.clone());
    }
    // Only this run's status: cloudflared's output is read on after its task is ended
    // (turned off, replaced), and its last error line showed a tunnel that was off, or
    // the old run's error on the new one.
    let set = {
        let status = status.clone();
        move |f: &mut dyn FnMut(&mut Status)| set_for(&status, this, f)
    };
    let mut said_missing = false;
    let prog = loop {
        if let Some(p) = find_program(&s) {
            break p;
        }
        let why = match &s.program {
            Some(p) => format!(
                "cloudflared not found at {} (IDN_CLOUDFLARED, or where its host said)",
                p.display()
            ),
            None => "cloudflared not found: install it, or set IDN_CLOUDFLARED to it".to_owned(),
        };
        if !said_missing {
            idn_open_protocol::log::log(&format!("tunnel: {why}"));
            said_missing = true;
        }
        set(&mut |st| {
            st.connected = false;
            st.error = Some(why.clone());
        });
        tokio::time::sleep(LOOK_AGAIN).await;
    };
    let (args, env) = command(&s);
    // The Site Manager's own secrets aren't cloudflared's business: no `IDN_*`, and its
    // token only when it is this tunnel's.
    let mut spec = ChildSpec::new(prog)
        .args(args)
        .foreign()
        .env_remove("TUNNEL_TOKEN");
    for (k, v) in &env {
        spec = spec.env(k, v);
    }
    let quick = matches!(s.mode, Mode::Quick);
    let mode = s.mode.name();
    let run = Mutex::new(RunNow {
        started_once: false,
        may_name: quick,
        last_err: None,
    });
    let spec = spec.watch(move |_, e| match e {
        Event::Started => {
            let again = {
                let mut r = run.lock_ok();
                r.may_name = quick;
                std::mem::replace(&mut r.started_once, true)
            };
            if again {
                set(&mut |st| st.restarts += 1);
            }
            idn_open_protocol::log::log(&format!("tunnel: cloudflared started ({mode} tunnel)"));
        }
        Event::Line { text: line, .. } => {
            let name = {
                let mut r = run.lock_ok();
                let n = if r.may_name { quick_name(line) } else { None };
                if n.is_some() || connected_line(line) {
                    r.may_name = false;
                }
                n
            };
            if let Some(host) = name {
                let a = link_url(&host);
                let mut new = true;
                set(&mut |x| {
                    new = x.address.as_deref() != Some(a.as_str());
                    x.address = Some(a.clone());
                    x.connected = true;
                    x.error = None;
                });
                if new {
                    idn_open_protocol::log::log(&format!("tunnel: machines reach it at {a}"));
                    on_address(a);
                }
            }
            if connected_line(line) {
                set(&mut |x| {
                    x.connected = true;
                    x.error = None;
                });
            }
            if error_line(line) {
                let l = line.chars().take(200).collect::<String>();
                set(&mut |x| x.error = Some(l.clone()));
                let mut r = run.lock_ok();
                if r.last_err.is_none_or(|t| t.elapsed() >= ERR_EVERY) {
                    idn_open_protocol::log::log(&format!("tunnel: cloudflared: {l}"));
                    r.last_err = Some(Instant::now());
                }
            }
        }
        Event::Ended { why } => {
            let why = format!("cloudflared {why}");
            set(&mut |st| {
                st.connected = false;
                st.error = Some(why.clone());
            });
            idn_open_protocol::log::log(&format!("tunnel: {why}"));
        }
    });
    let _keeper = Keeper::start(spec);
    std::future::pending::<()>().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(mode: &str, token: Option<&str>, host: Option<&str>) -> io::Result<Option<Settings>> {
        Settings::parse(Some(mode), token, host, None, "0.0.0.0:8080")
    }

    /// An ended run's late lines (cloudflared stopping) neither bring back a status taken
    /// away nor change the next run's.
    #[test]
    fn an_ended_runs_lines_change_no_status() {
        let status = Mutex::new(None);
        set_for(&status, 1, &mut |st| {
            st.error = Some("context canceled".into())
        });
        assert!(status.lock_ok().is_none(), "off stays off");
        *status.lock_ok() = Some(Status {
            mode: "quick".into(),
            run: 2,
            ..Default::default()
        });
        set_for(&status, 1, &mut |st| {
            st.error = Some("context canceled".into())
        });
        assert_eq!(
            status.lock_ok().as_ref().unwrap().error,
            None,
            "not the new run's"
        );
        set_for(&status, 2, &mut |st| st.connected = true);
        assert!(
            status.lock_ok().as_ref().unwrap().connected,
            "its own run's"
        );
    }

    #[test]
    fn settings_are_read_and_checked() {
        assert!(
            Settings::parse(None, None, None, None, "0.0.0.0:8080")
                .unwrap()
                .is_none()
        );
        assert!(parse("off", None, None).unwrap().is_none());
        let s = parse("token", Some("eyJ-secret"), Some("IDN.Example.org"))
            .unwrap()
            .unwrap();
        assert!(matches!(&s.mode, Mode::Token { host: Some(h), .. } if h == "idn.example.org"));
        assert!(!format!("{s:?}").contains("eyJ"), "the token isn't shown");
        assert!(parse("token", None, None).is_err());
        assert!(parse("token", Some("t"), Some("not a name")).is_err());
        assert!(parse("sometimes", None, None).is_err());
        let q = parse("quick", None, None).unwrap().unwrap();
        assert_eq!(q.target, "http://127.0.0.1:8080");
        let q = Settings::parse(Some("quick"), None, None, None, "[::]:9000")
            .unwrap()
            .unwrap();
        assert_eq!(q.target, "http://[::1]:9000");
        let q = Settings::parse(Some("quick"), None, None, None, "10.1.2.3:80")
            .unwrap()
            .unwrap();
        assert_eq!(q.target, "http://10.1.2.3:80");
    }

    #[test]
    fn the_token_goes_in_the_environment_only() {
        let s = parse("token", Some("eyJ-secret"), None).unwrap().unwrap();
        let (args, env) = command(&s);
        assert_eq!(args, ["tunnel", "--no-autoupdate", "run"]);
        assert!(!args.iter().any(|a| a.contains("eyJ")));
        assert_eq!(env, [("TUNNEL_TOKEN".to_owned(), "eyJ-secret".to_owned())]);
        let (args, env) = command(&parse("quick", None, None).unwrap().unwrap());
        assert_eq!(
            args,
            [
                "tunnel",
                "--no-autoupdate",
                "--url",
                "http://127.0.0.1:8080"
            ]
        );
        assert!(env.is_empty());
    }

    #[test]
    fn a_quick_tunnels_name_is_read_from_its_output() {
        let l = "2026-12-05T10:00:00Z INF |  https://brave-lion-sea-moon.trycloudflare.com                    |";
        assert_eq!(
            quick_name(l).as_deref(),
            Some("brave-lion-sea-moon.trycloudflare.com")
        );
        assert_eq!(
            quick_name("INF Requesting new quick Tunnel on trycloudflare.com..."),
            None
        );
        assert_eq!(
            quick_name("INF see https://developers.cloudflare.com/x"),
            None
        );
        assert_eq!(
            quick_name("ERR https://api.trycloudflare.com/tunnel failed"),
            None
        );
        // Only the banner form: an address elsewhere in a line (an error, a request's
        // path) is never the tunnel's name.
        assert_eq!(
            quick_name("ERR request to https://evil-x.trycloudflare.com failed"),
            None
        );
        assert_eq!(
            quick_name("INF |  https://a.trycloudflare.com/https://b.trycloudflare.com  |"),
            None
        );
        assert_eq!(quick_name("INF |  https://evil.example.org  |"), None);
        assert_eq!(
            quick_name("INF |  https://x.trycloudflare.com.evil.org  |"),
            None
        );
        assert_eq!(
            quick_name("INF |  https://bad_name.trycloudflare.com  |"),
            None
        );
        assert_eq!(quick_name("INF |  http://plain.trycloudflare.com  |"), None);
        assert_eq!(
            quick_name("|  https://Upper-Case.trycloudflare.com/  |\r").as_deref(),
            Some("upper-case.trycloudflare.com")
        );
        assert!(connected_line(
            "2026-12-05T10:00:01Z INF Registered tunnel connection connIndex=0"
        ));
        assert!(error_line("2026-12-05T10:00:02Z ERR failed to connect"));
        assert!(!error_line("2026-12-05T10:00:02Z INF fine"));
    }

    /// A stand-in cloudflared: a script that keeps its arguments and `TUNNEL_TOKEN` in
    /// files, prints a quick tunnel's lines and either waits or ends at once.
    #[cfg(unix)]
    fn stand_in(dir: &Path, end_at_once: bool) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join("cloudflared");
        let tail = if end_at_once { "exit 3" } else { "sleep 30" };
        std::fs::write(
            &p,
            format!(
                "#!/bin/sh\necho \"$@\" > \"{d}/args\"\nprintf '%s' \"$TUNNEL_TOKEN\" > \"{d}/token\"\nenv | grep -c '^IDN_' > \"{d}/idn_vars\"\n\
                 echo '2026-12-05T10:00:00Z INF |  https://brave-lion.trycloudflare.com  |' >&2\n\
                 echo '2026-12-05T10:00:01Z INF Registered tunnel connection connIndex=0' >&2\n{tail}\n",
                d = dir.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_quick_tunnel_is_run_and_its_address_given() {
        let d = idn_common::testing::TempDir::new("tunnel-quick");
        let mut s = parse("quick", None, None).unwrap().unwrap();
        s.program = Some(stand_in(&d, false));
        let status = Arc::new(Mutex::new(None));
        let got = Arc::new(Mutex::new(Vec::<String>::new()));
        let g = got.clone();
        let task = tokio::spawn(run(s, status.clone(), move |a| g.lock_ok().push(a)));
        let until = Instant::now() + Duration::from_secs(10);
        while status
            .lock_ok()
            .as_ref()
            .is_none_or(|st: &Status| !st.connected)
        {
            assert!(Instant::now() < until, "not connected");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(
            *got.lock_ok(),
            ["wss://brave-lion.trycloudflare.com/idn/link"]
        );
        let args = std::fs::read_to_string(d.join("args")).unwrap();
        assert_eq!(
            args.trim(),
            "tunnel --no-autoupdate --url http://127.0.0.1:8080"
        );
        assert_eq!(
            std::fs::read_to_string(d.join("idn_vars")).unwrap().trim(),
            "0"
        );
        task.abort();
    }

    /// Only the first banner of a run, before the first registered connection, names a
    /// quick tunnel; a later one (or bytes that aren't UTF-8) changes nothing.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_quick_tunnels_name_is_its_first_banner_only() {
        use std::os::unix::fs::PermissionsExt;
        let d = idn_common::testing::TempDir::new("tunnel-first");
        let p = d.join("cloudflared");
        std::fs::write(
            &p,
            "#!/bin/sh\n\
             printf 'INF \\377\\376 not UTF-8\\n' >&2\n\
             echo 'INF |  https://first-one.trycloudflare.com  |' >&2\n\
             echo 'INF |  https://second-one.trycloudflare.com  |' >&2\n\
             echo 'INF Registered tunnel connection connIndex=0' >&2\n\
             echo 'INF |  https://third-one.trycloudflare.com  |' >&2\n\
             echo 'INF done' >&2\n\
             sleep 30\n",
        )
        .unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut s = parse("quick", None, None).unwrap().unwrap();
        s.program = Some(p);
        let status = Arc::new(Mutex::new(None));
        let got = Arc::new(Mutex::new(Vec::<String>::new()));
        let g = got.clone();
        let task = tokio::spawn(run(s, status.clone(), move |a| g.lock_ok().push(a)));
        let until = Instant::now() + Duration::from_secs(10);
        while status
            .lock_ok()
            .as_ref()
            .is_none_or(|st: &Status| !st.connected)
        {
            assert!(Instant::now() < until, "not connected");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        // (The lines after it read too.)
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            *got.lock_ok(),
            ["wss://first-one.trycloudflare.com/idn/link"]
        );
        task.abort();
    }

    #[test]
    fn the_target_follows_the_final_http_address() {
        let mut s = parse("quick", None, None).unwrap().unwrap();
        s.set_http("0.0.0.0:29210".parse().unwrap());
        assert_eq!(s.target, "http://127.0.0.1:29210");
        assert_eq!(command(&s).0[3], "http://127.0.0.1:29210");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_token_tunnel_gets_its_token_and_is_started_again() {
        let d = idn_common::testing::TempDir::new("tunnel-token");
        let mut s = parse("token", Some("eyJ-secret"), Some("idn.example.org"))
            .unwrap()
            .unwrap();
        s.program = Some(stand_in(&d, true));
        let status = Arc::new(Mutex::new(None));
        let got = Arc::new(Mutex::new(Vec::<String>::new()));
        let g = got.clone();
        let task = tokio::spawn(run(s, status.clone(), move |a| g.lock_ok().push(a)));
        let until = Instant::now() + Duration::from_secs(10);
        // Why it ended, as said while it waited to start again (the new run's connected
        // line clears it).
        let mut said_ended = false;
        loop {
            let st = status.lock_ok().clone();
            said_ended |= st
                .as_ref()
                .and_then(|st| st.error.as_ref())
                .is_some_and(|e| e.contains("ended"));
            if st.is_some_and(|st| st.restarts >= 1) {
                break;
            }
            assert!(Instant::now() < until, "not started again");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            *got.lock_ok(),
            ["wss://idn.example.org/idn/link"],
            "the host's, not the quick name"
        );
        assert_eq!(
            std::fs::read_to_string(d.join("token")).unwrap(),
            "eyJ-secret"
        );
        assert_eq!(
            std::fs::read_to_string(d.join("args")).unwrap().trim(),
            "tunnel --no-autoupdate run"
        );
        assert!(said_ended, "said why");
        task.abort();
    }

    #[tokio::test]
    async fn a_missing_program_is_said() {
        let mut s = parse("quick", None, None).unwrap().unwrap();
        s.program = Some(PathBuf::from("/nonexistent/cloudflared"));
        let status = Arc::new(Mutex::new(None));
        let task = tokio::spawn(run(s, status.clone(), |_| {}));
        let until = Instant::now() + Duration::from_secs(5);
        while status
            .lock_ok()
            .as_ref()
            .is_none_or(|st: &Status| st.error.is_none())
        {
            assert!(Instant::now() < until);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let e = status.lock_ok().clone().unwrap().error.unwrap();
        assert!(
            e.contains("not found") && e.contains("IDN_CLOUDFLARED"),
            "{e}"
        );
        task.abort();
    }
}
