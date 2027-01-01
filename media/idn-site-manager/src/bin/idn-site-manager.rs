//! IDN Site Manager on its own (spec/extensions/idn-site-manager.md §SM.2): the site
//! authority, its API on the LAN (`/api/v1/…`, HTTPS 29202), the discovery server, and the
//! link component (machines from outside over QUIC and the WebSocket, the application's
//! API under `/api/…` on HTTP), for a server, a VPS, a mini PC or a container. Its LAN
//! options are `idn discovery-server`'s (`--panel-port`, `--no-announce`, `--passphrase`,
//! `--no-link` …); the folder is `--trust-dir DIR`, else `IDN_DATA`, else
//! `/var/lib/idn-site-manager` (Windows: `%ProgramData%\IDN Site Manager`).
//!
//!   idn-site-manager [--trust-dir /var/lib/idn-site-manager] [--panel-port 29202] …
//!
//! Each setting comes from the command line (`--http-port`, `--quic-port`), else the
//! environment, else `<folder>/settings.env` (`KEY=value` lines: a service's settings
//! where it has no environment, as on Windows), else its default; below them is what the
//! API saved (`mqtt.json`, the link's settings in the site's store). The start line says where each
//! came from (`idn_site_manager::config`, §SM.2.6).
//!
//! The link component is configured by these variables:
//!
//! - `IDN_HTTP`: its HTTP address (default `0.0.0.0:8080`): `/healthz`, the WebSocket
//!   link at `/idn/link`, the API, `/mqtt`, `/voice`. What a Cloudflare Tunnel points
//!   at.
//! - `IDN_QUIC`: the UDP address for QUIC links (default `[::]:29206`, IPv6 and IPv4; `off` for none).
//! - `IDN_PUBLIC_URLS`: the addresses tokens give machines, comma separated, e.g.
//!   `wss://hub.example.com/idn/link,idn://hub.example.com:29206`.
//! - `IDN_API_KEY`: the application's API key; without it one is made and kept in
//!   `<folder>/api.key`.
//! - `IDN_MQTT`: the broker's TCP address (e.g. `0.0.0.0:1883`): turns the site's broker
//!   on there (off until turned on, else on the API's MQTT settings). MQTT over the
//!   WebSocket at `/mqtt` always.
//! - `IDN_QUIC_PUBLIC` (public `host:port` addresses, comma separated, in the order
//!   machines try them), `IDN_STUN`, `IDN_PORTMAP`, `IDN_PORTMAP_GATEWAY`: how machines on
//!   the WebSocket reach QUIC (idn-link.md).
//!
//! Link-only modes, without the discovery server or the LAN's trust connections:
//!
//! - `IDN_SIDECAR`: an application's own endpoint in a container beside it
//!   (idn-site-manager-sidecar.md): the folder `IDN_DATA`, the inbox to the API's event
//!   stream (`/api/stream`), no MQTT, and, unless set otherwise below, no Voice, JSON log
//!   lines and machine links held until the application applies its revocations;
//!   `IDN_QUIC` defaults to `[::]:29206` here.
//! - `IDN_VOICE`: `off`: no IDN Voice at `/voice` (off with `IDN_SIDECAR`, else on);
//!   `elsewhere`: in a program of its own, `idn-voice-server`, on the same folder.
//! - `IDN_MESSAGING`: text messages in IDN Voice (unset: as `IDN_VOICE`); `on` with
//!   `IDN_VOICE` off: Voice runs with messages alone.
//! - `IDN_SITE_PASSWORD`: sets the site password at each start (8+ characters; the
//!   example's placeholder is refused): the administrator `admin`'s, for the LAN API and
//!   signing in to IDN Voice at `/voice` (§SM.3); also `admin-password`.
//! - `IDN_LOG_JSON`: log lines as JSON on stdout (`{"level","msg","name","time"}`; on with
//!   `IDN_SIDECAR` or `IDN_TENANTS`, else plain lines).
//! - `IDN_REVOCATIONS_FIRST`: machine links wait after a start for the application's
//!   `POST /api/revocations/apply` (on with `IDN_SIDECAR`).
//! - `IDN_SNAPSHOT_DIR`: the folders snapshots may be written into, comma separated
//!   (every Site Manager, the sidecar or not)
//!   (`POST /api/snapshot`).
//! - `IDN_STORAGE_FOLDERS`: the folders a storage location made over a sidecar's
//!   `/api/storage` may lie in, comma separated (unset: none may be a folder);
//!   `IDN_STORAGE_RAW_RCLONE`: `on`: one may be a raw rclone remote.
//! - `IDN_TENANTS`: a tenants file (JSON): one link-only Site Manager for each of an
//!   application's tenants in this process, each request routed by its `Host`
//!   (idn-site-manager-tenants.md). Each tenant is a sidecar with its own volume, CA, API
//!   key and (optionally) QUIC port; `IDN_DATA`, `IDN_QUIC`, `IDN_PUBLIC_URLS`,
//!   `IDN_API_KEY`, `IDN_MQTT`, `IDN_SNAPSHOT_DIR`, `IDN_STORAGE_FOLDERS`,
//!   `IDN_STORAGE_RAW_RCLONE`,
//!   `IDN_REVOCATIONS_FIRST` and `IDN_QUIC_PUBLIC` are the file's then, per tenant;
//!   `IDN_HTTP`, `IDN_STUN`, `IDN_LOG_JSON` (on) and `IDN_TRUST_PROXY` (the default of a
//!   tenant that names none) stay the process's. SIGHUP reads the file again: tenants
//!   gone from it are stopped, new ones started; one still there is left as it runs.
//!   The file's own `"quic"` (and `"quic_public"`) is a UDP port tenants share: a
//!   tenant's `"quic": "shared"` takes its machines' QUIC links there, each told apart
//!   by its site's name. The door's STUN and port mapping are the process's
//!   (`IDN_STUN`, `IDN_PORTMAP…`), its limits `IDN_DOOR_HANDSHAKES` and
//!   `IDN_DOOR_HANDSHAKES_PER_SITE`; it is read at the start only.
//!
//! Commands (the folder `IDN_DATA`, else the service's; the server stopped):
//!
//! - `healthcheck`: 0 if `/healthz` answers on `IDN_HTTP` (Docker's HEALTHCHECK: the image
//!   has no curl).
//! - `backup FILE` and `restore FILE [--replace] [--keep-api-keys] [--keep-login-tokens]` (idn-site-manager.md §SM.8): the folder in one
//!   file, locked with a passphrase (`IDN_BACKUP_PASSPHRASE`, else asked). A restore goes
//!   into an empty folder (`--replace` over one).
//! - `restore-snapshot DIR [--replace] [--keep-api-keys] [--keep-login-tokens]`: a sidecar's snapshot back into `IDN_DATA`
//!   (idn-site-manager-sidecar.md). `--replace` deletes nothing: what is there is moved into
//!   `restore-pending.before-DATE-TIME` in the folder, which the command names; Voice's
//!   recordings that the snapshot doesn't hold stay in place; a copy that fails puts it all
//!   back. With tenants, one tenant at a time, its folder as
//!   `IDN_DATA`; `backup` and `restore` too.
//! - `admin-password [--keep-tokens | --remove-tokens | --revoke-tokens ID,ID…]`: the site
//!   password (the administrator's) from `IDN_SITE_PASSWORD`, else the first line typed.
//!   The administrator's tokens are kept unless `--remove-tokens` (a person at a terminal
//!   is asked: keep, remove, or advanced: their live tokens listed, numbered, to choose
//!   which to revoke). `--revoke-tokens` revokes the administrator's tokens named, the rest
//!   kept; it and the advanced choice need the Site Manager stopped, and the tokens are
//!   revoked at its next start. A running Site Manager (with its panel or not, a sidecar
//!   or tenant too) follows a reset within 5 seconds, else its next start does. With the
//!   state in Postgres (`IDN_STORE`) the password and the choice go into the database too
//!   (a note the Site Manager takes at its start, or running within 5 seconds), and the
//!   advanced choice works while it runs. A flag not understood: the usage, nothing done.
//! - `tokens [--user NAME]`: the live login tokens (not expired, withdrawn or revoked) of
//!   every user, or of one: id, user, issued, expires, engine, machine, scope
//!   (idn-site-manager.md §SM.3.5).
//! - `revoke-token ID [ID…]`: those login tokens revoked, each on its own (ids from
//!   `tokens`; an id not in the record, or expired, is refused and nothing is written).
//!   Marked in the folder, revoked at the next start before anything is served; every
//!   machine refuses them from then on. With the built-in database (`site.redb`), `tokens`
//!   and `revoke-token` need the Site Manager stopped; with the state in Postgres
//!   (`IDN_STORE`, `IDN_STORE_SCHEMA`) they connect to its database as it does, running or
//!   not, and the marks are notes there: revoked at its next start, or by a running one
//!   within 5 seconds (a sidecar or tenant too). With tenants, one tenant at a time, its
//!   folder as `IDN_DATA` (its schema as `IDN_STORE_SCHEMA`). Run as root, the marks
//!   written in the folder are given the folder's owner (the service's), as `restore`
//!   gives the files it puts back.
//! - `service` (Windows): as the service.

use idn_common::switches;
use idn_site_manager::config::{self, SmConfig};
use idn_site_manager::link::on_off;
use idn_site_manager::link::server::{Config, Door, Listen, SidecarOptions, SiteManager};
use std::net::SocketAddr;
use std::process::ExitCode;

#[path = "idn-site-manager/commands.rs"]
mod commands;
use commands::*;

/// The program's name, in its lines, its JSON log lines and its Windows service.
const NAME: &str = "idn-site-manager";

/// What a password reset does with the administrator's login tokens.
enum TokensChoice {
    /// All kept.
    Keep,
    /// All withdrawn.
    Remove,
    /// These revoked (at the next start), the rest kept.
    Revoke(Vec<idn_site_manager::IssuedToken>),
}

/// When login tokens marked at the command line are revoked.
fn revoked_when() -> &'static str {
    if idn_store::Backend::env_is_postgres() {
        "by the running Site Manager within 5 seconds, else at its next start"
    } else {
        "at the Site Manager's next start"
    }
}

/// One line typed at the terminal (empty when none can be read).
fn typed_line() -> String {
    use std::io::{BufRead as _, Write as _};
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    let _ = std::io::stdin().lock().read_line(&mut line);
    line.trim().to_owned()
}

/// What a password reset by a person at a terminal does with the administrator's tokens:
/// asked, and keeping them is the answer when they just press Enter, or when nobody can be
/// asked. "Advanced" lists their live tokens in the stopped Site Manager's folder `data`,
/// numbered, and asks which to revoke (none: all kept). `Err`: the tokens can't be listed
/// (the Site Manager running on its built-in database, or a Postgres store that can't be
/// reached), or a number that isn't one listed; nothing is written then.
fn tokens_choice_asked(data: &std::path::Path) -> std::io::Result<TokensChoice> {
    use std::io::IsTerminal as _;
    if !std::io::stdin().is_terminal() {
        return Ok(TokensChoice::Keep);
    }
    print!(
        "The administrator's login tokens: keep them, remove them (everything signed in \
         as the administrator signs in again), or advanced (choose which to revoke)? \
         [K/r/a] "
    );
    match typed_line().to_ascii_lowercase().as_str() {
        "r" | "remove" => return Ok(TokensChoice::Remove),
        "a" | "advanced" => {}
        _ => return Ok(TokensChoice::Keep),
    }
    let live = idn_site_manager::live_tokens_stopped(data, Some(idn_site_manager::users::ADMIN))?;
    if live.is_empty() {
        println!("The administrator has no live login tokens: nothing to revoke.");
        return Ok(TokensChoice::Keep);
    }
    println!("The administrator's live login tokens:");
    for l in idn_site_manager::token_lines(&live, true) {
        println!("{l}");
    }
    print!("Revoke which? Numbers, separated by commas or spaces (Enter: none) ");
    let line = typed_line();
    let mut picks: Vec<idn_site_manager::IssuedToken> = Vec::new();
    for n in line
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|n| !n.is_empty())
    {
        let t = n
            .parse::<usize>()
            .ok()
            .and_then(|i| i.checked_sub(1))
            .and_then(|i| live.get(i))
            .ok_or_else(|| {
                idn_common::err::invalid_input(format!(
                    "{n:?}: not a number listed (1 to {}); nothing changed",
                    live.len()
                ))
            })?;
        if !picks.iter().any(|p| p.jti == t.jti) {
            picks.push(t.clone());
        }
    }
    Ok(if picks.is_empty() {
        TokensChoice::Keep
    } else {
        TokensChoice::Revoke(picks)
    })
}

/// `admin-password`'s flags: `--keep-tokens`, `--remove-tokens`, `--revoke-tokens
/// ID,ID…` (or `--revoke-tokens=ID,ID…`). `None` for anything else, and for
/// `--revoke-tokens` without its ids (the command's usage is said).
fn admin_password_flags(rest: &[String]) -> Option<(bool, bool, Option<Vec<String>>)> {
    let (mut keep, mut remove, mut revoke) = (false, false, None::<Vec<String>>);
    let mut i = 0;
    while i < rest.len() {
        let a = rest[i].as_str();
        let ids = if a == "--keep-tokens" {
            keep = true;
            None
        } else if a == "--remove-tokens" {
            remove = true;
            None
        } else if a == "--revoke-tokens" {
            i += 1;
            Some(rest.get(i)?.as_str())
        } else {
            Some(a.strip_prefix("--revoke-tokens=")?)
        };
        if let Some(ids) = ids {
            revoke.get_or_insert_with(Vec::new).extend(
                ids.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
            );
        }
        i += 1;
    }
    Some((keep, remove, revoke))
}

/// `restore`'s and `restore-snapshot`'s flags.
const RESTORE_FLAGS: &[&str] = &["--replace", "--keep-api-keys", "--keep-login-tokens"];

/// `backup`'s flags: none.
const NO_FLAGS: &[&str] = &[];

/// A folder command's arguments (`backup FILE`, `restore FILE …`, `restore-snapshot DIR
/// …`): its one path (not a flag), then only flags among `allowed`. `None` for anything
/// else (a path missing, a flag not understood: a typo isn't taken for no flag).
fn path_and_flags<'a>(rest: &'a [String], allowed: &[&str]) -> Option<(&'a str, Vec<&'a str>)> {
    let (path, flags) = rest.split_first()?;
    if path.is_empty() || path.starts_with("--") {
        return None;
    }
    let flags: Vec<&str> = flags.iter().map(String::as_str).collect();
    flags
        .iter()
        .all(|f| allowed.contains(f))
        .then_some((path.as_str(), flags))
}

/// Token ids as given on the command line: each argument, split at commas.
fn token_ids(args: &[String]) -> Vec<String> {
    args.iter()
        .flat_map(|a| a.split(','))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The folder: `IDN_DATA`, else the service's.
fn data_dir() -> std::path::PathBuf {
    idn_site_manager::link::default_data_dir()
}

/// Tells when the running link-only Site Managers (every tenant's) have closed (their
/// databases with them).
static CLOSED: std::sync::Mutex<Vec<idn_site_manager::link::server::sidecar::Closed>> =
    std::sync::Mutex::new(Vec::new());

fn closed_probe(sm: &SiteManager) {
    use idn_common::sync::LockOk as _;
    CLOSED.lock_ok().push(sm.closed_probe());
}

/// Waits up to `most` for the Site Managers' databases to close (a blocking task that
/// held one finishing); said when they didn't, and what was still open.
fn wait_closed(most: std::time::Duration) {
    use idn_common::sync::LockOk as _;
    let probes = std::mem::take(&mut *CLOSED.lock_ok());
    let until = std::time::Instant::now() + most;
    while !probes.iter().all(|c| c.is_closed()) {
        if std::time::Instant::now() >= until {
            let still: Vec<String> = probes
                .iter()
                .map(|c| c.still_open())
                .filter(|s| !s.is_none())
                .map(|s| s.to_string())
                .collect();
            if !still.is_empty() {
                say(&format!(
                    "stopped with something still open, checked at the next start: {}",
                    still.join(" | ")
                ));
            }
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// The link-only Site Manager's runtime: every core (a sidecar, or tenants, serves the
/// whole site's machines on it).
fn runtime() -> std::io::Result<idn_common::runtime::OwnedRuntime> {
    let cores = std::thread::available_parallelism().map_or(2, |n| n.get());
    idn_common::runtime::build("idn-site-link", Some(cores))
}

/// Link-only: a sidecar, set so, or with tenants (each of which is one).
fn sidecar() -> bool {
    switches::on("IDN_SIDECAR") || tenants_file().is_some()
}

/// The tenants file (`IDN_TENANTS`), if this process serves several tenants.
fn tenants_file() -> Option<std::path::PathBuf> {
    switches::value("IDN_TENANTS")
        .filter(|v| !v.trim().is_empty())
        .map(|v| v.trim().into())
}

/// This program's own lines, through the one logger (JSON or plain as it was set).
fn say(msg: &str) {
    idn_open_protocol::log::log(&format!("{NAME}: {msg}"));
}

/// A line that ends the program: as an error. (In its turn, by the log's own thread: written
/// here, a start that failed with its output not read never ended.)
fn fatal(msg: &str) {
    idn_common::log::hand(
        |line| idn_open_protocol::log::line_at("error", line),
        &format!("{NAME}: {msg}"),
    );
}

fn main() -> ExitCode {
    // Freed memory given back to the system, not held by glibc (idn_common::memory).
    let _ = idn_common::memory::tune();
    idn_open_protocol::cli::set_tool(NAME, 1);
    let args: Vec<String> = std::env::args().skip(1).collect();
    // `<folder>/settings.env` under the environment (idn_site_manager::config).
    // SAFETY: at the start, before any other thread runs.
    unsafe { config::load_settings_file(&config::folder_from_args(&args)) };
    // JSON log lines (a sidecar's, for the application's log collector), the library's
    // lines with them; else the console's plain lines.
    if on_off("IDN_LOG_JSON", sidecar()) {
        idn_open_protocol::log::set_format(idn_open_protocol::log::Format::Json {
            name: NAME.to_owned(),
        });
    } else if sidecar() {
        idn_open_protocol::log::set_format(idn_open_protocol::log::Format::Plain);
    }
    match args.as_slice() {
        [v] if v == "version" => {
            println!("{NAME} {}", idn_open_protocol::build_line());
            return ExitCode::SUCCESS;
        }
        [h] if h == "healthcheck" => {
            return if healthy() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            };
        }
        // A folder command's path and flags, or its usage: never a Site Manager started
        // in its place.
        [cmd, rest @ ..] if cmd == "backup" || cmd == "restore" => {
            return backup_or_restore_command(cmd, rest);
        }
        // The site password (the administrator's), once (an installer's step): from
        // IDN_SITE_PASSWORD, else the first line typed.
        // A flag not understood, or one without its value: the usage, never a Site Manager
        // started in its place.
        [cmd, rest @ ..] if cmd == "admin-password" => return admin_password_command(rest),
        // The live login tokens (§SM.3.5), of every user or of one; the Site Manager
        // stopped, or its state in Postgres.
        [cmd, rest @ ..] if cmd == "tokens" => return tokens_command(rest),
        // Login tokens revoked one by one (§SM.3.5): marked now, revoked at the next start
        // (the Site Manager stopped), or in Postgres by a running one too.
        [cmd, ids @ ..] if cmd == "revoke-token" => return revoke_token_command(ids),
        [cmd, rest @ ..] if cmd == "restore-snapshot" => return restore_snapshot_command(rest),
        // As a Windows service (registered by the carrying application's installer).
        #[cfg(windows)]
        [cmd, ..] if cmd == "service" => {
            return match service() {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    idn_common::err_line!("{NAME}: {e}");
                    ExitCode::FAILURE
                }
            };
        }
        _ => {}
    }
    let r = if sidecar() {
        link_only_main()
    } else {
        // The Site Manager with the link component inside: the LAN's options, the console.
        idn_site_manager::discovery_server::main_standalone()
    };
    match r {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            fatal(&e.to_string());
            ExitCode::FAILURE
        }
    }
}

/// A sidecar or tenants, until stopped.
fn link_only_main() -> std::io::Result<()> {
    link_only_run(None)
}

/// [`link_only`] on a runtime of its own, then stopped as a sidecar stops (from the
/// console or the Windows service alike).
fn link_only_run(stop: Option<tokio::sync::oneshot::Receiver<()>>) -> std::io::Result<()> {
    let rt = runtime()?;
    let r = rt.block_on(link_only(stop));
    // Tasks still blocked on the disk aren't waited for long: the stop is bounded
    // (`OwnedRuntime`'s wait). With the tasks go the last handles to the Site Manager, and
    // its database closes cleanly (left open, redb checks and repairs it at the next
    // start, slowly for a large one).
    drop(rt);
    wait_closed(std::time::Duration::from_millis(500));
    r
}

/// The Windows service: its folder (the site's CA and keys) SYSTEM's and
/// administrators' only, set right at each start; a failure Windows sees (its recovery
/// actions restart it) and `service-error.txt` ([`idn_common::service::run_service`]).
/// A sidecar or tenants as set; else the Site Manager with the link component in
/// `IDN_DATA` (or the service's folder), its LAN options the defaults.
#[cfg(windows)]
fn service() -> std::io::Result<()> {
    // (The logger is main's: the library's lines to stderr.)
    idn_open_protocol::diag::init(NAME);
    if sidecar() {
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        return idn_common::service::run_service(
            NAME,
            &data_dir(),
            move || {
                let _ = stop_tx.send(());
            },
            move || link_only_run(Some(stop_rx)),
        );
    }
    idn_open_protocol::log::set_format(idn_open_protocol::log::Format::Plain);
    let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
    idn_common::service::run_service(
        NAME,
        &data_dir(),
        move || {
            let _ = stop_tx.send(());
        },
        move || {
            let config = SmConfig::load(&data_dir(), &config::CommandLine::default(), false)?;
            idn_open_protocol::log::log(&config.describe());
            let link = Some(config.link_component()?);
            let site = idn_site_manager::host::start(config.host_config(link), |line| {
                idn_open_protocol::log::log(&line)
            })?;
            let _ = stop_rx.recv();
            site.stop();
            Ok(())
        },
    )
}

/// Link-only Site Managers: a sidecar (`IDN_SIDECAR`) or tenants (`IDN_TENANTS`).
async fn link_only(stop: Option<tokio::sync::oneshot::Receiver<()>>) -> std::io::Result<()> {
    // Listened for from before the start: a stop that comes while it starts is acted on
    // once it has, not lost (and not ignored, as a container's first process ignores a
    // signal nobody listens for).
    let stop = stop_asked(stop);
    let data = data_dir();
    let config = SmConfig::load(&data, &config::CommandLine::default(), true)?;
    let http = config.http.value;
    if let Some(file) = tenants_file() {
        return tenants::run(&file, http, stop).await;
    }
    let quic = config.quic.value;
    // A sidecar has no MQTT broker listening (its inbox goes to the event stream).
    let mqtt = config.mqtt_to_start();
    let public_urls = config.public_urls.value.clone();
    if public_urls.is_empty() {
        say("IDN_PUBLIC_URLS is empty: tokens won't tell machines where to connect");
    }
    idn_site_manager::link::private_volume(&data, None)?;
    let api_key = idn_site_manager::link::api_key(&data, None)?;
    let sidecar_options = SidecarOptions {
        revocations_first: on_off("IDN_REVOCATIONS_FIRST", true),
        voice: config.voice.value,
        voice_elsewhere: config.voice_elsewhere,
        messaging: config.messaging.value,
        voice_https: None,
    };
    let voice = sidecar_options.voice_options().runs();
    let sm = SiteManager::start(
        Config {
            data_dir: data.clone(),
            door: quic.map_or(Door::None, Door::Own),
            listen: Listen {
                public_urls: public_urls.clone(),
                mqtt,
                mqtt_commands: config.mqtt_commands.value,
                http: Some(config.http.value),
                ..Listen::default()
            },
            endpoint: Some(sidecar_options),
            ..Config::default()
        }
        .link_from_env()?,
    )
    .await?;
    // The site password set once the store has put the folder back (on Postgres, a
    // restored database's files would otherwise overwrite it), and sent to the store.
    // A password refused (too short) is said, not a reason to stop, as the full Site
    // Manager: a container would only start again and again.
    if let Some(pw) = idn_site_manager::env_site_password() {
        let replaced = idn_site_manager::users::replaces_another(sm.data_dir(), &pw);
        match sm.reset_admin_password(&pw) {
            Ok(()) => idn_open_protocol::log::log(idn_site_manager::users::env_password_set_line(
                replaced,
            )),
            Err(e) => idn_open_protocol::log::log(&format!("site password not taken: {e}")),
        }
    }
    closed_probe(&sm);
    idn_open_protocol::log::log(&format!(
        "IDN Site Manager {} (sidecar): site CA {}, HTTP {http}, QUIC {}, Voice {}, \
         machines reach it at {}",
        env!("CARGO_PKG_VERSION"),
        sm.ca_fingerprint(),
        quic.map_or("off".into(), |q| q.to_string()),
        match (voice, config.voice_elsewhere) {
            (true, true) => "elsewhere",
            (true, false) => "on",
            (false, _) => "off",
        },
        public_urls.join(", ")
    ));
    let listener = tokio::net::TcpListener::bind(http).await?;
    // A stop (SIGTERM, Ctrl+C, the Windows service's): no new links or streams, the
    // store's commit in progress finished, the links closed, then the HTTP server; all of
    // it within 10 s, the server's own wait for open connections cut short at 8.
    let (go, serve) = idn_site_manager::link::http::serve(
        listener,
        idn_site_manager::link::http::router_with(sm.clone(), api_key, voice),
    );
    let serve = async {
        serve
            .await
            .unwrap_or_else(|e| Err(std::io::Error::other(e)))
    };
    let stopping = async {
        stop.await;
        say("stopping");
        // (As a task of its own: a step that blocks holds up a worker, not this clock.)
        let ending = {
            let sm = sm.clone();
            tokio::spawn(async move { sm.shutdown().await })
        };
        let _ = tokio::time::timeout(std::time::Duration::from_secs(4), ending).await;
        let _ = go.send(true);
        tokio::time::sleep(std::time::Duration::from_secs(4)).await;
        say("stopped (connections still open were cut)");
    };
    tokio::select! {
        r = serve => r,
        () = stopping => Ok(()),
    }
}

/// Resolves when a stop is asked for.
type Stop = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

/// The stop asked for: the service's (`stop`), else Ctrl+C or SIGTERM (what `docker stop`
/// and Kubernetes send). The signals are listened for from this call on, not from the
/// first wait. (On the runtime.)
fn stop_asked(stop: Option<tokio::sync::oneshot::Receiver<()>>) -> Stop {
    if let Some(rx) = stop {
        return Box::pin(async move {
            let _ = rx.await;
        });
    }
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
        let mut int = signal(SignalKind::interrupt()).expect("SIGINT handler");
        Box::pin(async move {
            tokio::select! {
                _ = int.recv() => {}
                _ = term.recv() => {}
            }
        })
    }
    #[cfg(not(unix))]
    Box::pin(async {
        let _ = tokio::signal::ctrl_c().await;
    })
}

/// `healthcheck` (a container's): the link component's `GET /healthz` answers 200 on
/// `IDN_HTTP` (a wildcard address asked on loopback, IPv4 or IPv6); HTTP off: nothing to
/// ask, unhealthy (said why).
fn healthy() -> bool {
    /// The most the check waits.
    const WAIT: std::time::Duration = std::time::Duration::from_secs(3);
    let a = match idn_site_manager::link::address("IDN_HTTP", config::DEFAULT_HTTP) {
        Ok(Some(a)) => a,
        Ok(None) => {
            eprintln!("{NAME}: healthcheck: IDN_HTTP is off: no HTTP port to ask");
            return false;
        }
        Err(e) => {
            eprintln!("{NAME}: healthcheck: {e}");
            return false;
        }
    };
    let ip = match a.ip() {
        std::net::IpAddr::V4(v) if v.is_unspecified() => std::net::Ipv4Addr::LOCALHOST.into(),
        std::net::IpAddr::V6(v) if v.is_unspecified() => std::net::Ipv6Addr::LOCALHOST.into(),
        ip => ip,
    };
    let url = format!("http://{}/healthz", SocketAddr::new(ip, a.port()));
    matches!(
        idn_web::httpc::request("GET", &url, &[], None, false, WAIT),
        Ok((200, _))
    )
}

/// Refuses a folder command (`backup`, `restore`, `restore-snapshot`) when the Site
/// Manager's state is in Postgres (`IDN_STORE`): the folder then isn't the state, and a
/// running Site Manager can't be told from a stopped one by its file. Backups and
/// restores are the application's then (idn-store.md §ST.10.3).
fn folder_commands_only_on_redb(cmd: &str) -> std::io::Result<()> {
    if idn_store::Backend::env_is_postgres() {
        return Err(idn_common::err::invalid_input(format!(
            "{cmd}: the state is in Postgres (IDN_STORE): back up and restore the database \
             instead, then mark it restored (idn-store.md §ST.10.3)"
        )));
    }
    Ok(())
}

/// `backup FILE` / `restore FILE` (idn-site-manager.md §SM.8), with the server stopped: the
/// Site Manager's folder, as the console's `backup` and `--restore` make and take it.
fn backup_or_restore(
    backup: bool,
    file: &str,
    replace: bool,
    keep_keys: bool,
    keep_logins: bool,
) -> std::io::Result<String> {
    folder_commands_only_on_redb(if backup { "backup" } else { "restore" })?;
    let data = data_dir();
    let pass = switches::secret_or_ask(
        "IDN_BACKUP_PASSPHRASE",
        "the backup's passphrase (at least 8 characters):",
    )?;
    // The server holds its databases open while it runs; a copy then could be half-written.
    idn_store::snapshot::ensure_closed(&data.join("site.redb"))
        .map_err(|e| idn_common::err::other(format_args!("stop the Site Manager first ({e})")))?;
    if backup {
        // Not the releases kept for updates (each tens of MB: a backup over its limit) nor
        // the MQTT broker's queues, nor the logs and reports.
        // Its database copied table by table: the audit stays out (§SM.3.3).
        let b = idn_site_manager::backup_stopped(&data, &pass)?;
        std::fs::write(file, &b)?;
        Ok(format!(
            "backup of {} written to {file} ({} KB); keep it and its passphrase safe",
            data.display(),
            b.len() / 1024 + 1
        ))
    } else {
        let (m, files) = idn_open_protocol::backup::open(&std::fs::read(file)?, &pass)?;
        if m.kind != "site-manager" {
            return Err(idn_common::err::other(format_args!(
                "{file} is a backup of {:?}, not of a Site Manager",
                m.kind
            )));
        }
        // Asked before anything is written: the backup's API keys are switched off unless
        // the person keeps them (§SM.8).
        let keep_keys = idn_site_manager::keep_api_keys_asked(keep_keys);
        let keep_logins = idn_site_manager::keep_login_tokens_asked(keep_logins);
        // Refused for the files there: nothing written, no mark either.
        if !replace && files.iter().any(|(rel, _)| data.join(rel).exists()) {
            idn_open_protocol::backup::restore(&files, &data, false)?;
        }
        // Marked as being restored until the end: cut off before, the folder doesn't start
        // as a site with half of this done.
        idn_site_manager::restore_begins(
            &data,
            &idn_site_manager::restore_note(keep_keys, keep_logins),
        )?;
        idn_open_protocol::backup::restore(&files, &data, replace)?;
        // A new stream id and the tokens unused at the backup's moment voided, as after a
        // snapshot's restore (idn-site-manager-sidecar.md).
        let voided = idn_site_manager::link::server::sidecar::renew_after_restore(&data)?;
        let keys_off = if keep_keys {
            0
        } else {
            idn_site_manager::switch_off_api_keys(&data)?
        };
        // Every person's tokens too, at the next start (it needs the site authority).
        if !keep_logins {
            idn_site_manager::mark_logins_off(&data)?;
        }
        // Restored by root into a service's folder: the files belong to the folder's
        // owner, so the service can open them.
        #[cfg(unix)]
        same_owner_as_dir(&data)?;
        idn_site_manager::restore_ends(&data)?;
        Ok(format!(
            "restored {} files of the backup of {} into {}{}",
            files.len(),
            m.created,
            data.display(),
            if voided > 0 {
                format!("; {voided} enrolment tokens unused then voided (mint new ones)")
            } else {
                String::new()
            }
        ) + &if keys_off > 0 {
            format!("; its {keys_off} API keys switched off (make new ones)")
        } else {
            String::new()
        } + if keep_logins {
            ""
        } else {
            "; its login tokens are switched off at the next start (people sign in again)"
        } + "; "
            + idn_site_manager::REVOKED_SINCE)
    }
}

/// Every file under `dir` given `dir`'s own owner (only when root restores: otherwise the
/// files are the caller's, as is the folder).
#[cfg(unix)]
fn same_owner_as_dir(dir: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let me = std::fs::metadata("/proc/self")
        .map(|m| m.uid())
        .unwrap_or(u32::MAX);
    let top = std::fs::metadata(dir)?;
    if me != 0 || top.uid() == 0 {
        return Ok(());
    }
    fn walk(p: &std::path::Path, uid: u32, gid: u32) -> std::io::Result<()> {
        for e in std::fs::read_dir(p)? {
            let path = e?.path();
            std::os::unix::fs::lchown(&path, Some(uid), Some(gid))?;
            if std::fs::symlink_metadata(&path)?.is_dir() {
                walk(&path, uid, gid)?;
            }
        }
        Ok(())
    }
    walk(dir, top.uid(), top.gid())
}

/// Several tenants in this process (`IDN_TENANTS`, idn-site-manager-tenants.md): one HTTP
/// listener, each request routed by its `Host`; a link-only Site Manager, a sidecar, for
/// each.
mod tenants {
    use super::*;
    use idn_site_manager::link::http::{HttpLimits, serve_until};
    use idn_site_manager::link::kept_api_key;
    use idn_site_manager::link::private_volume;
    use idn_site_manager::link::server::{
        DoorOptions, FilesSet, InboxSet, LinkSet, OffSite, SharedDoor, StoreAt,
    };
    use idn_site_manager::link::tenants::{TenantOptions, Tenants, normal_host};
    use idn_web::TrustedProxies;
    use std::collections::BTreeSet;
    use std::io;
    use std::net::IpAddr;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    /// The tenants file: `{"tenants": [ … ]}`, and the door they may share.
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct File {
        /// A UDP address for QUIC that tenants share (each machine's connection goes to
        /// the tenant whose site it names): a tenant's `"quic": "shared"` uses it. Read at
        /// the start only.
        #[serde(default)]
        quic: Option<SocketAddr>,
        /// Where machines on the WebSocket may reach that door: `host:port` addresses, in
        /// the order they try them, at most 8. Read at the start only.
        #[serde(default)]
        quic_public: Vec<String>,
        tenants: Vec<Entry>,
    }

    /// A tenant's QUIC: a UDP address of its own, or the file's shared door.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Quic {
        Own(SocketAddr),
        Shared,
    }

    impl<'de> serde::Deserialize<'de> for Quic {
        fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Quic, D::Error> {
            let s = <String as serde::Deserialize>::deserialize(d)?;
            if s.trim().eq_ignore_ascii_case("shared") {
                return Ok(Quic::Shared);
            }
            s.trim().parse().map(Quic::Own).map_err(|_| {
                serde::de::Error::custom(format!(
                    "quic {s:?}: an address (host:port) or \"shared\""
                ))
            })
        }
    }

    /// One tenant in the file.
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Entry {
        /// The host its requests name (`acme.example.com`), without a port.
        host: String,
        /// Its volume: CA, tokens, machines, inbox, dead letters.
        data: PathBuf,
        /// Its API key; else `api_key_file`; else made once and kept in `<data>/api.key`.
        #[serde(default)]
        api_key: Option<String>,
        /// The file its API key is in (a mounted secret).
        #[serde(default)]
        api_key_file: Option<PathBuf>,
        /// The addresses its tokens give machines (`wss://acme.example.com/idn/link`,
        /// `idn://acme.example.com:29210`).
        #[serde(default)]
        public_urls: Vec<String>,
        /// The folders its snapshots may be written into.
        #[serde(default)]
        snapshot_dirs: Vec<PathBuf>,
        /// The folders its storage locations may lie in (none: no folder locations).
        #[serde(default)]
        storage_folders: Vec<PathBuf>,
        /// Whether its storage locations may be raw rclone remotes.
        #[serde(default)]
        storage_raw_rclone: bool,
        /// QUIC links (none: WebSocket only): a UDP address of its own, or `"shared"`: the
        /// file's door, which its machines reach by its site's name.
        #[serde(default)]
        quic: Option<Quic>,
        /// Where machines on the WebSocket may reach its own port: `host:port` addresses
        /// (as forwarded, a VPN's), in the order they try them, at most 8. None on the
        /// shared door (the file's `quic_public` are the door's).
        #[serde(default)]
        quic_public: Vec<String>,
        /// The tunnels or proxies whose forwarded-address headers are believed (none
        /// given: `IDN_TRUST_PROXY`'s).
        #[serde(default)]
        trust_proxy: Option<Vec<IpAddr>>,
        /// Loopback's too (a tunnel on this machine); on unless set off.
        #[serde(default = "yes")]
        trust_loopback: bool,
        /// Machine links wait after a start for the application's revocations; on unless
        /// set off.
        #[serde(default = "yes")]
        revocations_first: bool,
        /// Its schema when `IDN_STORE` is Postgres (needed then, each tenant's own).
        #[serde(default)]
        schema: Option<String>,
        /// Its own inbox limits (left out: the process's).
        #[serde(default)]
        inbox: InboxSet,
        /// Its own large files' limits (left out: the process's).
        #[serde(default)]
        files: FilesSet,
        /// Its own machine links' limits (left out: the process's).
        #[serde(default)]
        link: LinkSet,
    }

    fn yes() -> bool {
        true
    }

    /// The tenants file read and checked: no host or volume twice.
    fn load(file: &Path) -> io::Result<File> {
        let b = std::fs::read(file)
            .map_err(|e| idn_common::err::other(format_args!("{}: {e}", file.display())))?;
        let f: File = serde_json::from_slice(&b)
            .map_err(|e| idn_common::err::invalid_data(format_args!("{}: {e}", file.display())))?;
        let (mut hosts, mut dirs, mut schemas) =
            (BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
        let on_postgres = idn_store::Backend::env_is_postgres();
        for e in &f.tenants {
            let bad = |why: String| {
                idn_common::err::invalid_data(format_args!("{}: {why}", file.display()))
            };
            let h = normal_host(&e.host)
                .ok_or_else(|| bad(format!("tenant host {:?}: not a host name", e.host)))?;
            if !hosts.insert(h) {
                return Err(bad(format!("tenant host {} twice", e.host)));
            }
            if !dirs.insert(e.data.clone()) {
                return Err(bad(format!(
                    "{}: the volume of two tenants",
                    e.data.display()
                )));
            }
            match e.schema.as_deref().map(str::trim) {
                Some(s) if !s.is_empty() => {
                    if !schemas.insert(s.to_owned()) {
                        return Err(bad(format!("schema {s}: the schema of two tenants")));
                    }
                }
                _ if on_postgres => {
                    return Err(bad(format!(
                        "tenant {}: no schema (IDN_STORE is Postgres: each tenant needs its own)",
                        e.host
                    )));
                }
                _ => {}
            }
        }
        Ok(f)
    }

    /// The file's shared door opened, when it names one: its public addresses the file's,
    /// STUN and port mapping the process's (`IDN_STUN`, `IDN_PORTMAP…`), its handshake
    /// limits `IDN_DOOR_HANDSHAKES` and `IDN_DOOR_HANDSHAKES_PER_SITE`.
    fn open_door(f: &File, base: &Config) -> io::Result<Option<Arc<SharedDoor>>> {
        let Some(addr) = f.quic else {
            if !f.quic_public.is_empty() {
                say("quic_public at the top of the tenants file does nothing without quic");
            }
            return Ok(None);
        };
        let mut opts = DoorOptions {
            timings: base.link.timings.clone(),
            ..Default::default()
        };
        opts.from_env()?;
        let off_site = OffSite {
            quic_public: f.quic_public.clone(),
            ..base.off_site.clone()
        };
        SharedDoor::open(addr, off_site, opts).map(Some)
    }

    /// Starts a tenant's Site Manager and adds it. `"shared"` without the file's door, or
    /// with its own `quic_public`, is refused.
    async fn add(
        tenants: &Tenants,
        e: &Entry,
        base: &Config,
        env_trust: &TrustedProxies,
        door: Option<&Arc<SharedDoor>>,
    ) -> io::Result<()> {
        private_volume(&e.data, None)?;
        let api_key = match (&e.api_key, &e.api_key_file) {
            (Some(k), _) if !k.trim().is_empty() => k.trim().to_owned(),
            (_, Some(f)) => {
                let k = std::fs::read_to_string(f).map_err(|err| {
                    idn_common::err::other(format_args!("{}: {err}", f.display()))
                })?;
                if k.trim().is_empty() {
                    return Err(idn_common::err::invalid_data(format_args!(
                        "{}: empty",
                        f.display()
                    )));
                }
                k.trim().to_owned()
            }
            _ => kept_api_key(&e.data, None)?,
        };
        let quic_public = idn_nat::punch::public_list(&e.quic_public).map_err(|why| {
            idn_common::err::invalid_input(format!("tenant {}: quic_public: {why}", e.host))
        })?;
        let door = match (e.quic, door) {
            (Some(Quic::Shared), None) => {
                return Err(idn_common::err::invalid_input(
                    "quic \"shared\": the tenants file has no quic of its own to share",
                ));
            }
            (Some(Quic::Shared), Some(_)) if !quic_public.is_empty() => {
                return Err(idn_common::err::invalid_input(
                    "quic_public with quic \"shared\": the door's are set at the top of the file",
                ));
            }
            (Some(Quic::Shared), Some(d)) => Door::Shared(d.clone()),
            (Some(Quic::Own(a)), _) => Door::Own(a),
            (None, _) => Door::None,
        };
        if e.public_urls.is_empty() {
            say(&format!(
                "tenant {}: no public_urls: its tokens won't tell machines where to connect",
                e.host
            ));
        }
        let sm = SiteManager::start(config_of(e, base, door, quic_public)).await?;
        let trust = TrustedProxies {
            loopback: e.trust_loopback,
            addrs: e
                .trust_proxy
                .clone()
                .unwrap_or_else(|| env_trust.addrs.clone()),
        };
        if let Err(err) = tenants.add(&e.host, sm.clone(), TenantOptions { api_key, trust }) {
            sm.shutdown().await;
            return Err(err);
        }
        closed_probe(&sm);
        idn_open_protocol::log::log(&format!(
            "tenant {}: site CA {}, QUIC {}, machines reach it at {}",
            e.host,
            sm.ca_fingerprint(),
            match (e.quic, sm.door_site_name()) {
                (Some(Quic::Own(a)), _) => a.to_string(),
                (Some(Quic::Shared), Some(site)) => format!("on the shared door as {site}"),
                _ => "off".into(),
            },
            e.public_urls.join(", ")
        ));
        Ok(())
    }

    /// A tenant's settings: the process's (`base`) with the tenant's own over them, its
    /// door and QUIC addresses (`quic_public`) checked already. Ranges are checked at its
    /// start.
    fn config_of(e: &Entry, base: &Config, door: Door, quic_public: Vec<String>) -> Config {
        let mut c = Config {
            data_dir: e.data.clone(),
            door,
            listen: Listen {
                public_urls: e.public_urls.clone(),
                mqtt: None,
                ..base.listen.clone()
            },
            off_site: OffSite {
                // The tenant's own, never `IDN_QUIC_PUBLIC` (another tenant's port).
                quic_public,
                // Never the process's DDNS updater: a tenant's names are its own business.
                ddns: None,
                tunnel: None,
                ..base.off_site.clone()
            },
            endpoint: Some(SidecarOptions {
                revocations_first: e.revocations_first,
                voice: false,
                voice_elsewhere: false,
                messaging: None,
                voice_https: None,
            }),
            // The tenant's own, never `IDN_SNAPSHOT_DIR` (shared by every tenant).
            snapshot_dirs: e.snapshot_dirs.clone(),
            // (Nor the process's folders for storage locations: another tenant's would be
            // in reach.)
            storage_folders: e.storage_folders.clone(),
            storage_raw_rclone: e.storage_raw_rclone,
            store: StoreAt {
                schema: e
                    .schema
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
                ..base.store.clone()
            },
            ..base.clone()
        };
        e.inbox.apply(&mut c.inbox);
        e.files.apply(&mut c.files);
        e.link.apply(&mut c.link);
        c
    }

    /// The file read again: tenants gone from it stopped and removed, new ones started;
    /// one still there left as it runs. A file that can't be read changes nothing.
    #[cfg(unix)]
    async fn reload(
        file: &Path,
        tenants: &Tenants,
        base: &Config,
        env_trust: &TrustedProxies,
        door: Option<&Arc<SharedDoor>>,
    ) {
        let f = match load(file) {
            Ok(f) => f,
            Err(e) => {
                say(&format!("{e}: the tenants left as they are"));
                return;
            }
        };
        if f.quic.is_some() != door.is_some() {
            say("the shared door (quic, quic_public) is read at the start only");
        }
        let entries = f.tenants;
        let wanted: BTreeSet<String> = entries
            .iter()
            .filter_map(|e| normal_host(&e.host))
            .collect();
        for h in tenants.hosts() {
            if !wanted.contains(&h) {
                tenants.remove(&h).await;
                say(&format!("tenant {h}: removed"));
            }
        }
        let running: BTreeSet<String> = tenants.hosts().into_iter().collect();
        for e in &entries {
            if normal_host(&e.host).is_some_and(|h| !running.contains(&h))
                && let Err(err) = add(tenants, e, base, env_trust, door).await
            {
                say(&format!("tenant {}: not started: {err}", e.host));
            }
        }
    }

    /// SIGHUP: the file read again (Unix; elsewhere at start only).
    async fn reloads(
        file: PathBuf,
        tenants: Tenants,
        base: Config,
        env_trust: TrustedProxies,
        door: Option<Arc<SharedDoor>>,
    ) {
        #[cfg(unix)]
        {
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()) {
                Ok(mut hup) => {
                    while hup.recv().await.is_some() {
                        say("SIGHUP: the tenants file read again");
                        reload(&file, &tenants, &base, &env_trust, door.as_ref()).await;
                    }
                }
                Err(e) => say(&format!(
                    "no SIGHUP ({e}): the tenants file is read at start only"
                )),
            }
        }
        #[cfg(not(unix))]
        let _ = (file, tenants, base, env_trust, door);
        std::future::pending::<()>().await
    }

    pub(super) async fn run(file: &Path, http: SocketAddr, stop: super::Stop) -> io::Result<()> {
        // Shared by every tenant: STUN servers and the link's timings; never a tenant's
        // forwarded QUIC port (each sets its own).
        let base = Config::default().link_from_env()?;
        // Tenants are sidecars: no broker, so nothing to turn on.
        if switches::value("IDN_MQTT_COMMANDS").is_some() {
            say("IDN_MQTT_COMMANDS does nothing with tenants: a tenant has no MQTT broker");
        }
        let env_trust = TrustedProxies::from_env();
        let tenants = Tenants::new();
        let f = load(file)?;
        // The door tenants share: the process's; one that can't open stops the start.
        let door = open_door(&f, &base)?;
        let entries = f.tenants;
        // One tenant that can't start (a damaged volume, a QUIC port taken) doesn't keep
        // the others from serving: said, left out, tried again at the next SIGHUP.
        for e in &entries {
            if let Err(err) = add(&tenants, e, &base, &env_trust, door.as_ref()).await {
                say(&format!("tenant {}: not started: {err}", e.host));
            }
        }
        idn_open_protocol::log::log(&format!(
            "IDN Site Manager {} (tenants): HTTP {http}, {} of {} tenants from {}",
            env!("CARGO_PKG_VERSION"),
            tenants.hosts().len(),
            entries.len(),
            file.display()
        ));
        let listener = tokio::net::TcpListener::bind(http).await?;
        // A stop: every tenant's links closed and commits finished (together), then the
        // HTTP server, as with one Site Manager.
        let (go, mut gone) = tokio::sync::watch::channel(false);
        // (The port is every tenant's, and so are the proxies in front of it: each one's own
        // are known only from the tenants file, as it is at the start.)
        let mut limits = HttpLimits::from_env();
        for ip in entries.iter().filter_map(|e| e.trust_proxy.as_ref()) {
            limits.trust.addrs.extend(ip);
        }
        let serve = serve_until(listener, tenants.router(), limits, async move {
            let _ = gone.wait_for(|g| *g).await;
        });
        let reloading = reloads(
            file.to_owned(),
            tenants.clone(),
            base,
            env_trust,
            door.clone(),
        );
        let stopping = async {
            stop.await;
            say("stopping");
            // Then the shared door: its mapping on the router deleted, and closed.
            let _ = tokio::time::timeout(std::time::Duration::from_secs(4), async {
                tenants.shutdown().await;
                if let Some(d) = &door {
                    d.shutdown().await;
                }
            })
            .await;
            let _ = go.send(true);
            tokio::time::sleep(std::time::Duration::from_secs(4)).await;
            say("stopped (connections still open were cut)");
        };
        tokio::select! {
            r = serve => r,
            () = stopping => Ok(()),
            () = reloading => Ok(()),
        }
    }
}
