//! IDN Voice's server as a program of its own, beside a Site Manager started with
//! `IDN_VOICE=elsewhere` (its endpoint option `voice: "elsewhere"`): talks, calls and the
//! phones connected go on while that Site Manager restarts or is updated.
//!
//!   idn-voice-server [--data DIR]
//!
//! `DIR` is the Site Manager's folder (else `IDN_DATA`, else `/var/lib/idn-site-manager`, on
//! Windows `%ProgramData%\IDN Site Manager`); both run as the same account. Its settings are
//! environment variables; the Site Manager's `settings.env` isn't read. (Voice, messaging or
//! both: as the Site Manager is started.)
//!
//! - `IDN_VOICE_HTTPS`: Voice's HTTPS port for handsets (`ADDR:PORT`, a port or `off`;
//!   default 29203 on every address).
//! - `IDN_VOICE_LINK`: IDN's link for handsets, UDP (the same forms; default the HTTPS port's
//!   number). `IDN_VOICE_LINK_PUBLIC`: where it is reached from outside (`HOST:PORT`, comma
//!   separated; default: the site's outside names with that port).
//! - `IDN_VOICE_LOCAL_PORT`: its port on 127.0.0.1 for programs on this machine (default 29205,
//!   a free one while another program has that; 0: a free one), told by the Site Manager's
//!   `GET /api/v1/voice` as `local`.
//! - `IDN_VOICE_URLS`: more addresses for handsets (a tunnel to this program), comma separated;
//!   the Site Manager's own are told without it.
//! - `IDN_VOICE_SITE_AWAY_S`: how long what the Site Manager last said of the site's users is
//!   believed while it is away (default 600 seconds; 0: for ever).
//!   `IDN_VOICE_SITE_REFRESH_S`: how often it is asked (default 5).
//!   `IDN_VOICE_SITE_RECORD_TRIES`: how often a record it can't take is tried before the ones
//!   after it are (default 10).
//! - `IDN_VOICE_START_TOLD_S`: how long Voice may take to start, tried again meanwhile, before the
//!   site's event log says that it couldn't (default 30 seconds; 0: at once).
//! - `IDN_STORE` and what goes with it: as the Site Manager's, when its store is in Postgres.
//! - `IDN_VOICE_TRANSCRIPT_MODELS`, `_WORKER`, `_IN_PROCESS`, `_THREADS`: transcripts of its
//!   recordings, as at the Site Manager, in a build with them.
//! - `IDN_NODE`: the Node its channels' programs use. `IDN_TRUST_PROXY`: proxies in front, the
//!   same as the Site Manager's.
//! - `IDN_LOG_JSON`: log lines as JSON.

use std::path::PathBuf;
use std::process::ExitCode;

/// The program's name, in its lines and its JSON log lines.
const NAME: &str = "idn-voice-server";

const USAGE: &str = "idn-voice-server [--data DIR]\n\
    IDN Voice beside a Site Manager started with IDN_VOICE=elsewhere; DIR is that Site\n\
    Manager's folder (else IDN_DATA, else its usual one). Also: idn-voice-server version";

fn fatal(msg: &str) {
    idn_open_protocol::log::line_at("error", &format!("{NAME}: {msg}"));
}

/// The Site Manager's folder when nothing names one.
fn default_dir() -> PathBuf {
    if let Some(d) = idn_common::switches::value("IDN_DATA").filter(|d| !d.trim().is_empty()) {
        return d.trim().into();
    }
    #[cfg(windows)]
    {
        idn_common::service::program_data("IDN Site Manager")
    }
    #[cfg(not(windows))]
    {
        "/var/lib/idn-site-manager".into()
    }
}

fn main() -> ExitCode {
    // Freed memory given back to the system, not held by glibc (idn_common::memory).
    let _ = idn_common::memory::tune();
    idn_open_protocol::cli::set_tool(NAME, 1);
    idn_open_protocol::log::set_format(if idn_common::switches::on("IDN_LOG_JSON") {
        idn_open_protocol::log::Format::Json {
            name: NAME.to_owned(),
        }
    } else {
        idn_open_protocol::log::Format::Plain
    });
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let dir = match args[..] {
        [] => default_dir(),
        ["--data", dir] if !dir.is_empty() => dir.into(),
        ["version" | "--version"] => {
            println!(
                "{NAME} {} - {}",
                env!("CARGO_PKG_VERSION"),
                idn_open_protocol::build_line()
            );
            return ExitCode::SUCCESS;
        }
        ["help" | "--help" | "-h"] => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::FAILURE;
        }
    };
    match serve(dir) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            fatal(&e.to_string());
            ExitCode::FAILURE
        }
    }
}

/// Voice until a stop is asked for (Ctrl+C, SIGTERM).
fn serve(dir: PathBuf) -> std::io::Result<()> {
    let rt = idn_common::runtime::build(NAME, Some(1))?;
    // (Listened for from before the start: a stop that comes meanwhile is acted on after it.)
    let stop = {
        let _g = rt.enter();
        stop_asked()?
    };
    let server = idn_voice_server::run(idn_voice_server::Config::from_env(&dir)?)?;
    idn_common::log::log(&format!(
        "{NAME} {}: beside the Site Manager in {}",
        env!("CARGO_PKG_VERSION"),
        dir.display()
    ));
    rt.block_on(stop);
    idn_common::log::log(&format!("{NAME}: stopping"));
    server.stop();
    Ok(())
}

type Stop = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

/// Ends when a stop is asked for. (On the runtime.)
fn stop_asked() -> std::io::Result<Stop> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate())?;
        let mut int = signal(SignalKind::interrupt())?;
        Ok(Box::pin(async move {
            tokio::select! {
                _ = int.recv() => {}
                _ = term.recv() => {}
            }
        }))
    }
    #[cfg(not(unix))]
    Ok(Box::pin(async {
        let _ = tokio::signal::ctrl_c().await;
    }))
}
