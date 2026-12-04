//! `idn-session`: the IDN Node's per-user helper (idn-node.md §N.12.2), with no window and
//! no icon. One program, two roles:
//!
//! - `idn-session`: the session agent ([`idn_open_protocol::node::session::Agent`]), one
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
//!   desktop that has the input ([`idn_node::link::worker::run_worker`]). On Windows the
//!   service starts it on the interactive desktop, the login screen and the secure desktop
//!   included (winlogon's token there), and starts it again on the new desktop when the
//!   input desktop switches: this process sees the switch and ends with the code that
//!   names the desktop ([`idn_node::link::session::EXIT_TO_WINLOGON`]). It proves itself to
//!   the Node with the one-time secret the service put in its environment
//!   ([`idn_node::link::worker::SECRET_ENV`]); off Windows with the worker's token.

// No console window on Windows (started by the service, or at log-on).
#![cfg_attr(windows, windows_subsystem = "windows")]

use std::path::PathBuf;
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

struct Args {
    desktop: bool,
    state: PathBuf,
    node: String,
}

fn args() -> Args {
    let mut a = Args {
        desktop: false,
        state: idn_node::service::system_state_dir(),
        node: format!("http://{}", idn_node::link::service::listen_default()),
    };
    // (A missing value stops it with the usage; flags it doesn't know are let pass: a
    // newer Node may start an older helper with more.)
    let mut it = idn_open_protocol::cli::Args::new(USAGE);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--help" | "-h" => it.help(),
            "--desktop" => a.desktop = true,
            "--state" => a.state = it.value::<PathBuf>(&arg),
            "--node" => a.node = it.value(&arg),
            _ => {}
        }
    }
    a
}

fn main() {
    // Freed memory given back to the system, not held by glibc (idn_common::memory).
    let _ = idn_common::memory::tune();
    let a = args();
    if a.desktop {
        desktop_worker(&a);
    } else {
        agent(&a);
    }
}

/// The session agent; off Windows the desktop worker beside it.
fn agent(a: &Args) {
    // Its log file and crash reports (§N.16), and the library's lines to stderr (so into
    // that file): off Windows the desktop worker runs here, and its lines (remote
    // support's notice among them) went nowhere without a logger.
    idn_open_protocol::diag::init("idn-session");
    idn_open_protocol::log::set_logger(|m| eprintln!("{m}"));
    let agent = match idn_open_protocol::node::session::Agent::start(
        idn_open_protocol::node::session::Config {
            app: "IDN session".into(),
            notice: std::sync::Arc::new(|(title, text): (String, String)| {
                eprintln!("{title}: {text}");
                // Windows: no console (a windows-subsystem program), so a message box, on
                // a thread of its own (the agent goes on).
                #[cfg(windows)]
                drop(message_box(&title, &text));
                #[cfg(target_os = "linux")]
                let _ = std::process::Command::new("notify-send")
                    .args(["-a", "IDN", &title, &text])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn();
            }),
            ..Default::default()
        },
    ) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("idn-session: {e}");
            std::process::exit(1)
        }
    };
    // Off Windows, the desktop worker runs here, in the user's session: when the
    // worker's token can be read (the Node's state folder lets this user in), else
    // remote support has no worker on this machine (sessions are refused unless the site
    // allows unattended support, and the Node captures itself).
    #[cfg(not(windows))]
    {
        match idn_node::link::local_api::worker_token(&a.state) {
            Ok(token) => {
                let node = a.node.clone();
                let _ = std::thread::Builder::new()
                    .name("idn-desktop-worker".into())
                    .spawn(move || {
                        idn_node::link::client::runtime().block_on(
                            idn_node::link::worker::run_worker(
                                &node,
                                &token,
                                Arc::new(AtomicBool::new(false)),
                            ),
                        )
                    });
            }
            Err(e) => eprintln!(
                "idn-session: no desktop worker for remote support (the worker's token in {}: {e})",
                a.state.join("session").display()
            ),
        }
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
    idn_open_protocol::log::set_logger(|m| eprintln!("{m}"));
    // What proves this is the worker (loopback only; it opens the worker's endpoint and
    // nothing else): the one-time secret the service launched it with, else (off Windows,
    // or by hand) the worker's token, else the API token (the service's and
    // administrators' only).
    let token = std::env::var(idn_node::link::worker::SECRET_ENV)
        .ok()
        .filter(|s| !s.is_empty())
        .map(Ok)
        .unwrap_or_else(|| idn_node::link::local_api::worker_token(&a.state))
        .or_else(|_| idn_node::link::local_api::token(&a.state))
        .unwrap_or_default();
    eprintln!(
        "idn-session: desktop worker for {} (state {})",
        a.node,
        a.state.display()
    );
    // This process on the desktop with the input, so its capture, injected input and
    // questions land where the person is looking (the service starts it again on a
    // switch).
    #[cfg(windows)]
    if let Err(e) = idn_node::link::session::attach_to_input_desktop() {
        eprintln!("idn-session: attach to desktop: {e}");
    }
    let stop = Arc::new(AtomicBool::new(false));
    {
        let stop = stop.clone();
        idn_node::link::client::runtime().spawn(async move {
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
        let started = idn_node::link::session::input_desktop_name();
        let _ = std::thread::Builder::new()
            .name("idn-desktop-watch".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(std::time::Duration::from_millis(500));
                    let now = idn_node::link::session::input_desktop_name();
                    if now.is_some() && now != started {
                        let code = if now.as_deref() == Some("Winlogon") {
                            idn_node::link::session::EXIT_TO_WINLOGON
                        } else {
                            idn_node::link::session::EXIT_TO_DEFAULT
                        };
                        std::process::exit(code as i32);
                    }
                }
            });
    }
    idn_node::link::client::runtime()
        .block_on(idn_node::link::worker::run_worker(&a.node, &token, stop));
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
