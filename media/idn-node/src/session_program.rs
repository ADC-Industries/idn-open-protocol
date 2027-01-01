//! The `idn-session` program ([`main_with`]): the IDN Node's per-user helper
//! (idn-node.md §N.12.2), with no window and no icon. One program, two roles:
//!
//! - `idn-session`: the session agent ([`idn_node_support::session::Agent`]), one
//!   per desktop session, as that session's user: this session's services (sound,
//!   screens, webcams, the switcher and desk when set to run here), the lists the Node's
//!   API asks for, notices (link requests, the site to confirm, waiting for approval). On
//!   Windows the Node's service starts it in every session someone is logged on in; on
//!   Linux the session's autostart (or a systemd user unit) does, and there it runs the
//!   desktop worker too (below, on a thread of its own). On Windows the agent runs no
//!   worker: the service launches its own (below), and a Node not run as the service (a
//!   program hosting it, a user's Node) runs in the person's session and asks and shows
//!   the notice itself. `idn session` is the same in a
//!   terminal. One agent runs a session (the agent's own guard): a second waits while
//!   the first runs.
//! - `idn-session --desktop [--state DIR] [--node URL]`: the desktop worker for remote
//!   support (§N.48): it connects to the Node's local API as the worker and does the
//!   screen capture, input, chat and the question to the person at the machine on the
//!   desktop that has the input ([`crate::link::worker::run_worker`]). On Windows the
//!   service starts it on the interactive desktop, the login screen and the secure desktop
//!   included (winlogon's token there), and starts it again on the new desktop when the
//!   input desktop switches: this process sees the switch and ends with the code that
//!   names the desktop ([`crate::link::session::EXIT_TO_WINLOGON`]). It proves itself to
//!   the Node with the one-time secret the service put in its environment
//!   ([`crate::link::worker::SECRET_ENV`]); off Windows with the worker's token.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

/// What `--help` prints.
const USAGE: &str = "\
usage: idn-session [--desktop [--state DIR] [--node URL]]

The IDN Node's per-user helper (no window, no icon). Started for you: by the Node's
service in each logged-on session (Windows), by the desktop session's autostart (Linux).

  (no option)    the session agent for this desktop session: its services (sound,
                 screens, webcams), the lists the Node asks for, its notices; off
                 Windows also the desktop worker for remote support
  --desktop      the desktop worker for remote support only (screen capture, input,
                 chat, the question to the person at the machine)
  --state DIR    the Node's state folder (default: the service's)
  --node URL     the Node's local API (default: http://127.0.0.1 at the service's port)
  --help, -h     this text
  --version      the version";

#[derive(Debug, PartialEq)]
struct Args {
    desktop: bool,
    state: PathBuf,
    node: String,
}

/// Why the arguments end the program before it runs.
#[derive(Debug, PartialEq)]
enum Stop {
    Help,
    Version,
    /// A flag's value is missing: the message.
    Missing(String),
}

/// The arguments over `defaults`. (A missing value stops it with the usage; flags it
/// doesn't know are let pass: a newer Node may start an older helper with more.)
/// `--version` counts as the first argument only.
fn parse(args: impl IntoIterator<Item = String>, defaults: Args) -> Result<Args, Stop> {
    let mut a = defaults;
    let mut it = args.into_iter().peekable();
    if it.peek().is_some_and(|f| f == "--version") {
        return Err(Stop::Version);
    }
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--help" | "-h" => return Err(Stop::Help),
            "--desktop" => a.desktop = true,
            "--state" | "--node" => {
                let Some(v) = it.next() else {
                    return Err(Stop::Missing(format!("missing value for {arg}")));
                };
                if arg == "--state" {
                    a.state = PathBuf::from(v);
                } else {
                    a.node = v;
                }
            }
            _ => {}
        }
    }
    Ok(a)
}

/// The `idn-session` program's whole run, `args` without the program's name: the
/// session agent, or with `--desktop` the desktop worker. For a host program that
/// carries IDN's helpers in its own executable. Run it in a process of its own, started
/// for it: it runs until the session ends, and the desktop worker ends its process when
/// the input desktop switches. Never call it inside the Node's or another program's
/// process.
pub fn main_with(args: impl IntoIterator<Item = String>) -> ExitCode {
    // Freed memory given back to the system, not held by glibc (idn_common::memory).
    let _ = idn_common::memory::tune();
    let defaults = Args {
        desktop: false,
        state: crate::service::system_state_dir(),
        node: format!("http://{}", crate::link::service::listen_default()),
    };
    let a = match parse(args, defaults) {
        Ok(a) => a,
        Err(Stop::Help) => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(Stop::Version) => {
            println!(
                "idn-session {} - {}",
                idn_open_protocol::VERSION,
                idn_open_protocol::build_line()
            );
            return ExitCode::SUCCESS;
        }
        Err(Stop::Missing(msg)) => {
            idn_common::err_line!("{msg}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    if a.desktop {
        desktop_worker(&a);
        ExitCode::SUCCESS
    } else {
        agent(&a)
    }
}

/// [`main_with`] with this process's own arguments: the `idn-session` program's `main`.
/// Only in a process of its own, as for [`main_with`].
pub fn main() -> ExitCode {
    // (An argument that isn't UTF-8 read lossily.)
    main_with(
        std::env::args_os()
            .skip(1)
            .map(|a| a.to_string_lossy().into_owned()),
    )
}

/// The session agent; off Windows the desktop worker beside it. Returns only when it
/// can't start.
fn agent(a: &Args) -> ExitCode {
    // Its log file and crash reports (§N.16), and the library's lines to stderr (so into
    // that file): off Windows the desktop worker runs here, and its lines (remote
    // support's notice among them) went nowhere without a logger.
    idn_open_protocol::diag::init("idn-session");
    idn_open_protocol::log::set_logger(idn_open_protocol::log::eprint_logger);
    let agent = match idn_node_support::session::Agent::start(idn_node_support::session::Config {
        app: "IDN session".into(),
        notice: std::sync::Arc::new(|(title, text): (String, String)| {
            idn_common::err_line!("{title}: {text}");
            // Windows: no console (a windows-subsystem program), so a message box, on
            // a thread of its own (the agent goes on).
            #[cfg(windows)]
            drop(message_box(&title, &text));
            #[cfg(target_os = "linux")]
            let _ = idn_common::supervisor::spawn_owned(
                std::process::Command::new("notify-send")
                    .args(["-a", "IDN", &title, &text])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null()),
            );
        }),
        ..Default::default()
    }) {
        Ok(a) => a,
        Err(e) => {
            idn_common::err_line!("idn-session: {e}");
            return ExitCode::FAILURE;
        }
    };
    // Off Windows, the desktop worker runs here, in the user's session: when the
    // worker's token can be read (the Node's state folder lets this user in), else
    // remote support has no worker on this machine (sessions are refused unless the site
    // allows unattended support, and the Node captures itself). The token is read again
    // before each connect: the Node may write it after this log-on, or a new one at its
    // next start.
    #[cfg(not(windows))]
    {
        let (node, state) = (a.node.clone(), a.state.clone());
        let _ = std::thread::Builder::new()
            .name("idn-desktop-worker".into())
            .spawn(move || {
                crate::link::client::runtime().block_on(crate::link::worker::run_worker_with(
                    &node,
                    || crate::link::local_api::worker_token(&state),
                    Arc::new(AtomicBool::new(false)),
                ))
            });
    }
    #[cfg(windows)]
    let _ = a;
    // Stopped (log-off, Ctrl+C): the services stop too, removing what they made.
    let agent = std::sync::Arc::new(std::sync::Mutex::new(Some(agent)));
    idn_open_protocol::shutdown::install();
    let _stop = {
        let agent = agent.clone();
        idn_open_protocol::shutdown::register(move || {
            if let Some(a) = idn_common::sync::LockOk::lock_ok(&*agent).take() {
                a.stop();
            }
        })
    };
    loop {
        std::thread::park();
    }
}

/// The desktop worker (`--desktop`): started by the Node's service on the desktop that
/// has the input.
fn desktop_worker(a: &Args) {
    // Its log file and crash reports (§N.16).
    idn_open_protocol::diag::init("idn-session-desktop");
    // The library's own lines to stderr, beside this program's.
    idn_open_protocol::log::set_logger(idn_open_protocol::log::eprint_logger);
    // What proves this is the worker (loopback only; it opens the worker's endpoint and
    // nothing else): the one-time secret the service launched it with, else (off Windows,
    // or by hand) the worker's token, else the API token (the service's and
    // administrators' only).
    let token = std::env::var(crate::link::worker::SECRET_ENV)
        .ok()
        .filter(|s| !s.is_empty())
        .map(Ok)
        .unwrap_or_else(|| crate::link::local_api::worker_token(&a.state))
        .or_else(|_| crate::link::local_api::token(&a.state))
        .unwrap_or_default();
    idn_common::err_line!(
        "idn-session: desktop worker for {} (state {})",
        a.node,
        a.state.display()
    );
    // This process on the desktop with the input, so its capture, injected input and
    // questions land where the person is looking (the service starts it again on a
    // switch).
    #[cfg(windows)]
    if let Err(e) = crate::link::session::attach_to_input_desktop() {
        idn_common::err_line!("idn-session: attach to desktop: {e}");
    }
    let stop = Arc::new(AtomicBool::new(false));
    {
        let stop = stop.clone();
        crate::link::client::runtime().spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                stop.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        });
    }
    // The input desktop watched here (the service in session 0 can't see it): on a
    // switch (the login screen, UAC, a lock) this worker ends, telling the service which
    // desktop to start the next one on.
    #[cfg(windows)]
    {
        let started = crate::link::session::input_desktop_name();
        let _ = std::thread::Builder::new()
            .name("idn-desktop-watch".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(std::time::Duration::from_millis(500));
                    let now = crate::link::session::input_desktop_name();
                    if now.is_some() && now != started {
                        let code = if now.as_deref() == Some("Winlogon") {
                            crate::link::session::EXIT_TO_WINLOGON
                        } else {
                            crate::link::session::EXIT_TO_DEFAULT
                        };
                        idn_common::log::exit(code as i32);
                    }
                }
            });
    }
    crate::link::client::runtime().block_on(crate::link::worker::run_worker(&a.node, &token, stop));
}

/// A message box (OK, information) on a thread of its own; the handle joins it.
#[cfg(windows)]
fn message_box(title: &str, text: &str) -> std::thread::JoinHandle<()> {
    let (title, text) = (idn_common::win::wide(title), idn_common::win::wide(text));
    std::thread::spawn(move || {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            MB_ICONINFORMATION, MB_OK, MB_SETFOREGROUND, MessageBoxW,
        };
        // SAFETY: NUL-terminated strings alive for the call; no owner window.
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                text.as_ptr(),
                title.as_ptr(),
                MB_OK | MB_ICONINFORMATION | MB_SETFOREGROUND,
            );
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn defaults() -> Args {
        Args {
            desktop: false,
            state: PathBuf::from("/state"),
            node: "http://127.0.0.1:1".into(),
        }
    }

    fn of(args: &[&str]) -> Result<Args, Stop> {
        parse(args.iter().map(|a| a.to_string()), defaults())
    }

    #[test]
    fn the_arguments_are_read_as_the_program_read_them() {
        assert_eq!(of(&[]), Ok(defaults()));
        assert_eq!(
            of(&["--desktop", "--state", "/s", "--node", "http://x"]),
            Ok(Args {
                desktop: true,
                state: PathBuf::from("/s"),
                node: "http://x".into(),
            })
        );
        // Flags it doesn't know are let pass (a newer Node may give more).
        assert_eq!(of(&["--newer", "--desktop"]).map(|a| a.desktop), Ok(true));
        assert_eq!(of(&["-h"]), Err(Stop::Help));
        assert_eq!(of(&["--desktop", "--help"]), Err(Stop::Help));
        // `--version` first only.
        assert_eq!(of(&["--version"]), Err(Stop::Version));
        assert_eq!(of(&["--desktop", "--version"]).map(|a| a.desktop), Ok(true));
        assert_eq!(
            of(&["--state"]),
            Err(Stop::Missing("missing value for --state".into()))
        );
    }
}
