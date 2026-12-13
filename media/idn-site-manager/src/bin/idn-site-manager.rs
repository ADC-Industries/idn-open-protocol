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
//!   link at `/idn/link`, the API, `/mqtt`, `/voice`, the screen viewer. What a
//!   Cloudflare Tunnel points at.
//! - `IDN_QUIC`: the UDP address for QUIC links (default `[::]:29206`, IPv6 and IPv4; `off` for none).
//! - `IDN_PUBLIC_URLS`: the addresses tokens give machines, comma separated, e.g.
//!   `wss://hub.example.com/idn/link,idn://hub.example.com:29206`.
//! - `IDN_API_KEY`: the application's API key; without it one is made and kept in
//!   `<folder>/api.key`.
//! - `IDN_MQTT`: the broker's TCP address (e.g. `0.0.0.0:1883`): turns the site's broker
//!   on there (off until turned on, else on the API's MQTT settings). MQTT over the
//!   WebSocket at `/mqtt` always.
//! - `IDN_QUIC_PUBLIC`, `IDN_STUN`, `IDN_PORTMAP`, `IDN_PORTMAP_GATEWAY`: how machines on
//!   the WebSocket reach QUIC (idn-link.md).
//!
//! Link-only modes, without the discovery server or the LAN's trust connections:
//!
//! - `IDN_SIDECAR`: an application's own endpoint in a container beside it
//!   (idn-site-manager-sidecar.md): the folder `IDN_DATA`, the inbox to the API's event
//!   stream (`/api/stream`), no MQTT, and, unless set otherwise below, no Voice, JSON log
//!   lines and machine links held until the application applies its revocations;
//!   `IDN_QUIC` defaults to `[::]:29206` here.
//! - `IDN_VOICE`: `off`: no IDN Voice at `/voice` (off with `IDN_SIDECAR`, else on).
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
//! - `IDN_TENANTS`: a tenants file (JSON): one link-only Site Manager for each of an
//!   application's tenants in this process, each request routed by its `Host`
//!   (idn-site-manager-tenants.md). Each tenant is a sidecar with its own volume, CA, API
//!   key and (optionally) QUIC port; `IDN_DATA`, `IDN_QUIC`, `IDN_PUBLIC_URLS`,
//!   `IDN_API_KEY`, `IDN_MQTT`, `IDN_SNAPSHOT_DIR`,
//!   `IDN_REVOCATIONS_FIRST` and `IDN_QUIC_PUBLIC` are the file's then, per tenant;
//!   `IDN_HTTP`, `IDN_STUN`, `IDN_LOG_JSON` (on) and `IDN_TRUST_PROXY` (the default of a
//!   tenant that names none) stay the process's. SIGHUP reads the file again: tenants
//!   gone from it are stopped, new ones started; one still there is left as it runs.
//!
//! Commands (the folder `IDN_DATA`, else the service's; the server stopped):
//!
//! - `healthcheck`: 0 if `/healthz` answers on `IDN_HTTP` (Docker's HEALTHCHECK: the image
//!   has no curl).
//! - `backup FILE` and `restore FILE [--replace] [--keep-api-keys] [--keep-login-tokens]` (idn-site-manager.md §SM.8): the folder in one
//!   file, locked with a passphrase (`IDN_BACKUP_PASSPHRASE`, else asked). A restore goes
//!   into an empty folder (`--replace` over one).
//! - `restore-snapshot DIR [--replace] [--keep-api-keys] [--keep-login-tokens]`: a sidecar's snapshot back into `IDN_DATA`
//!   (idn-site-manager-sidecar.md). With tenants, one tenant at a time, its folder as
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
use idn_site_manager::link::server::{Config, SidecarOptions, SiteManager};
use std::net::SocketAddr;
use std::process::ExitCode;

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
        } else if let Some(v) = a.strip_prefix("--revoke-tokens=") {
            Some(v)
        } else {
            return None;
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
/// held one finishing); said when they didn't.
fn wait_closed(most: std::time::Duration) {
    use idn_common::sync::LockOk as _;
    let probes = std::mem::take(&mut *CLOSED.lock_ok());
    let until = std::time::Instant::now() + most;
    while !probes.iter().all(|c| c.is_closed()) {
        if std::time::Instant::now() >= until {
            say("stopped with the database still open: it is checked at the next start");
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

/// A line that ends the program: as an error.
fn fatal(msg: &str) {
    idn_open_protocol::log::line_at("error", &format!("{NAME}: {msg}"));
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
        // in its place (bug run 2026-12b B7).
        [cmd, rest @ ..] if cmd == "backup" || cmd == "restore" => {
            let (usage, allowed) = if cmd == "backup" {
                ("backup FILE", NO_FLAGS)
            } else {
                (
                    "restore FILE [--replace] [--keep-api-keys] [--keep-login-tokens]",
                    RESTORE_FLAGS,
                )
            };
            let Some((file, flags)) = path_and_flags(rest, allowed) else {
                eprintln!("{NAME}: {usage}");
                return ExitCode::FAILURE;
            };
            let replace = flags.contains(&"--replace");
            let keep_keys = flags.contains(&"--keep-api-keys");
            let keep_logins = flags.contains(&"--keep-login-tokens");
            return match backup_or_restore(cmd == "backup", file, replace, keep_keys, keep_logins) {
                Ok(m) => {
                    println!("{m}");
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    fatal(&e.to_string());
                    ExitCode::FAILURE
                }
            };
        }
        // The site password (the administrator's), once (an installer's step): from
        // IDN_SITE_PASSWORD, else the first line typed.
        // A flag not understood, or one without its value: the usage, never a Site Manager
        // started in its place (bug run 2026-12b B7).
        [cmd, rest @ ..] if cmd == "admin-password" => {
            let Some((keep, remove, revoke)) = admin_password_flags(rest) else {
                eprintln!(
                    "{NAME}: admin-password [--keep-tokens | --remove-tokens | \
                     --revoke-tokens ID,ID…]"
                );
                return ExitCode::FAILURE;
            };
            if revoke.as_ref().is_some_and(Vec::is_empty) {
                eprintln!("{NAME}: --revoke-tokens ID,ID… (the ids `tokens --user admin` lists)");
                return ExitCode::FAILURE;
            }
            if keep && remove {
                eprintln!("{NAME}: --keep-tokens or --remove-tokens, not both");
                return ExitCode::FAILURE;
            }
            if remove && revoke.is_some() {
                eprintln!(
                    "{NAME}: --revoke-tokens or --remove-tokens, not both (--remove-tokens \
                     withdraws them all)"
                );
                return ExitCode::FAILURE;
            }
            let pw = idn_site_manager::env_site_password()
                .or_else(|| {
                    let mut l = String::new();
                    std::io::stdin().read_line(&mut l).ok()?;
                    Some(l.trim_end_matches(['\r', '\n']).to_owned())
                })
                .unwrap_or_default();
            let data = data_dir();
            // The administrator's tokens: kept unless asked otherwise;
            // the ones named or chosen revoked, each checked before anything is written.
            let choice = if remove {
                Ok(TokensChoice::Remove)
            } else if let Some(ids) = &revoke {
                idn_site_manager::chosen_tokens(&data, ids, Some(idn_site_manager::users::ADMIN))
                    .map(TokensChoice::Revoke)
            } else if keep {
                Ok(TokensChoice::Keep)
            } else {
                tokens_choice_asked(&data)
            };
            let choice = match choice {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("{NAME}: {e}");
                    return ExitCode::FAILURE;
                }
            };
            let r = std::fs::create_dir_all(&data).and_then(|_| match &choice {
                TokensChoice::Keep => idn_site_manager::set_password_choosing(&data, &pw, true),
                TokensChoice::Remove => idn_site_manager::set_password_choosing(&data, &pw, false),
                TokensChoice::Revoke(picks) => {
                    idn_site_manager::set_password_revoking(&data, &pw, picks)
                }
            });
            return match r {
                Ok(()) => {
                    println!(
                        "the administrator password is set; the administrator's tokens are {}",
                        match &choice {
                            TokensChoice::Keep => "kept".to_owned(),
                            TokensChoice::Remove => {
                                "withdrawn (by the running Site Manager within 5 seconds, else \
                                 at its next start)"
                                    .to_owned()
                            }
                            TokensChoice::Revoke(picks) => format!(
                                "kept but {} revoked {} ({})",
                                picks.len(),
                                revoked_when(),
                                picks
                                    .iter()
                                    .map(|t| t.jti.as_str())
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            ),
                        }
                    );
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("{NAME}: {e}");
                    ExitCode::FAILURE
                }
            };
        }
        // The live login tokens (§SM.3.5), of every user or of one; the Site Manager
        // stopped, or its state in Postgres.
        [cmd, rest @ ..] if cmd == "tokens" => {
            let user = match rest {
                [] => None,
                [flag, name] if flag == "--user" => Some(name.as_str()),
                [flag] if flag.starts_with("--user=") => Some(flag.trim_start_matches("--user=")),
                _ => {
                    eprintln!("{NAME}: tokens [--user NAME]");
                    return ExitCode::FAILURE;
                }
            };
            return match idn_site_manager::live_tokens_stopped(&data_dir(), user) {
                Ok(live) if live.is_empty() => {
                    println!(
                        "no live login tokens{}",
                        user.map(|u| format!(" of {u}")).unwrap_or_default()
                    );
                    ExitCode::SUCCESS
                }
                Ok(live) => {
                    for l in idn_site_manager::token_lines(&live, false) {
                        println!("{l}");
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    fatal(&e.to_string());
                    ExitCode::FAILURE
                }
            };
        }
        // Login tokens revoked one by one (§SM.3.5): marked now, revoked at the next start
        // (the Site Manager stopped), or in Postgres by a running one too.
        [cmd, ids @ ..] if cmd == "revoke-token" => {
            let ids = token_ids(ids);
            if ids.is_empty() {
                eprintln!("{NAME}: revoke-token ID [ID…] (the ids `tokens` lists)");
                return ExitCode::FAILURE;
            }
            return match idn_site_manager::revoke_tokens_stopped(&data_dir(), &ids, None) {
                Ok(picks) => {
                    for l in idn_site_manager::token_lines(&picks, false) {
                        println!("{l}");
                    }
                    println!(
                        "{} login token(s) marked: revoked {}, before anything is served \
                         (every machine refuses them from then on)",
                        picks.len(),
                        revoked_when()
                    );
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    fatal(&e.to_string());
                    ExitCode::FAILURE
                }
            };
        }
        [cmd, rest @ ..] if cmd == "restore-snapshot" => {
            let Some((dir, flags)) = path_and_flags(rest, RESTORE_FLAGS) else {
                eprintln!(
                    "{NAME}: restore-snapshot DIR [--replace] [--keep-api-keys] \
                     [--keep-login-tokens]"
                );
                return ExitCode::FAILURE;
            };
            let replace = flags.contains(&"--replace");
            let keep_keys = flags.contains(&"--keep-api-keys");
            let keep_logins = flags.contains(&"--keep-login-tokens");
            let data = data_dir();
            return match folder_commands_only_on_redb("restore-snapshot").and_then(|()| {
                let keep_keys = idn_site_manager::keep_api_keys_asked(keep_keys);
                let keep_logins = idn_site_manager::keep_login_tokens_asked(keep_logins);
                let n = idn_site_manager::link::server::sidecar::restore_snapshot(
                    std::path::Path::new(dir),
                    &data,
                    replace,
                )?;
                let off = if keep_keys {
                    0
                } else {
                    idn_site_manager::switch_off_api_keys(&data)?
                };
                if !keep_logins {
                    idn_site_manager::mark_logins_off(&data)?;
                }
                // Restored by root into a service's folder: the files (the marks too)
                // belong to the folder's owner, so the service can open them, as `restore`
                // gives them (bug run 2026-12b B3).
                #[cfg(unix)]
                same_owner_as_dir(&data)?;
                Ok((n, off, !keep_logins))
            }) {
                Ok((n, off, logins_off)) => {
                    println!("restored {n} files of {dir} into {}", data.display());
                    if logins_off {
                        println!(
                            "its login tokens are switched off at the next start (people sign in again)"
                        );
                    }
                    if off > 0 {
                        println!("its {off} API keys switched off (make new ones)");
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    fatal(&e.to_string());
                    ExitCode::FAILURE
                }
            };
        }
        // As a Windows service (registered by the carrying application's installer).
        #[cfg(windows)]
        [cmd, ..] if cmd == "service" => {
            return match service() {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("{NAME}: {e}");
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
    idn_site_manager::link::private_volume(&data)?;
    let api_key = idn_site_manager::link::api_key(&data)?;
    let sidecar_options = SidecarOptions {
        revocations_first: on_off("IDN_REVOCATIONS_FIRST", true),
        voice: config.voice.value,
    };
    let voice = sidecar_options.voice;
    let sm = SiteManager::start(
        Config {
            data_dir: data.clone(),
            quic,
            public_urls: public_urls.clone(),
            mqtt,
            mqtt_commands: config.mqtt_commands.value,
            sidecar: Some(sidecar_options),
            http: Some(config.http.value),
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
        match sm.set_admin_password(&pw) {
            Ok(()) => idn_open_protocol::log::log(
                idn_site_manager::users::env_password_set_line(replaced),
            ),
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
        if voice { "on" } else { "off" },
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
        match stop {
            Some(rx) => {
                let _ = rx.await;
            }
            None => stopped().await,
        }
        say("stopping");
        let _ = tokio::time::timeout(std::time::Duration::from_secs(4), sm.shutdown()).await;
        let _ = go.send(true);
        tokio::time::sleep(std::time::Duration::from_secs(4)).await;
        say("stopped (connections still open were cut)");
    };
    tokio::select! {
        r = serve => r,
        () = stopping => Ok(()),
    }
}

/// Ctrl+C, or SIGTERM (what `docker stop` and Kubernetes send).
async fn stopped() {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;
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
        })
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
    use idn_site_manager::link::kept_api_key;
    use idn_site_manager::link::private_volume;
    use idn_site_manager::link::tenants::{TenantOptions, Tenants, normal_host};
    use idn_web::TrustedProxies;
    use std::collections::BTreeSet;
    use std::io;
    use std::net::IpAddr;
    use std::path::{Path, PathBuf};

    /// The tenants file: `{"tenants": [ … ]}`.
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct File {
        tenants: Vec<Entry>,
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
        /// Its own UDP address for QUIC links (none: WebSocket only). QUIC can't be routed
        /// by host: IDN's TLS names no site, so each tenant needs its own port.
        #[serde(default)]
        quic: Option<SocketAddr>,
        /// Where machines on the WebSocket may reach that port (`host:port` as forwarded).
        #[serde(default)]
        quic_public: Option<String>,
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
    }

    fn yes() -> bool {
        true
    }

    /// The tenants file read and checked: no host or volume twice.
    fn load(file: &Path) -> io::Result<Vec<Entry>> {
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
        Ok(f.tenants)
    }

    /// Starts a tenant's Site Manager and adds it.
    async fn add(
        tenants: &Tenants,
        e: &Entry,
        base: &Config,
        env_trust: &TrustedProxies,
    ) -> io::Result<()> {
        private_volume(&e.data)?;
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
            _ => kept_api_key(&e.data)?,
        };
        let quic_public = match e.quic_public.as_deref().map(str::trim) {
            Some(p) if !idn_nat::punch::valid_public(p) => {
                return Err(idn_common::err::invalid_input(format!(
                    "quic_public: {p}: a host:port"
                )));
            }
            p => p.map(str::to_owned),
        };
        if e.public_urls.is_empty() {
            say(&format!(
                "tenant {}: no public_urls: its tokens won't tell machines where to connect",
                e.host
            ));
        }
        let sm = SiteManager::start(Config {
            data_dir: e.data.clone(),
            quic: e.quic,
            public_urls: e.public_urls.clone(),
            mqtt: None,
            // The tenant's own, never `IDN_QUIC_PUBLIC` (another tenant's port).
            quic_public,
            sidecar: Some(SidecarOptions {
                revocations_first: e.revocations_first,
                voice: false,
            }),
            // Never the process's DDNS updater: a tenant's names are its own business.
            ddns: None,
            tunnel: None,
            // The tenant's own, never `IDN_SNAPSHOT_DIR` (shared by every tenant).
            snapshot_dirs: e.snapshot_dirs.clone(),
            store_schema: e
                .schema
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            ..base.clone()
        })
        .await?;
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
            e.quic.map_or("off".into(), |q| q.to_string()),
            e.public_urls.join(", ")
        ));
        Ok(())
    }

    /// The file read again: tenants gone from it stopped and removed, new ones started;
    /// one still there left as it runs. A file that can't be read changes nothing.
    #[cfg(unix)]
    async fn reload(file: &Path, tenants: &Tenants, base: &Config, env_trust: &TrustedProxies) {
        let entries = match load(file) {
            Ok(e) => e,
            Err(e) => {
                say(&format!("{e}: the tenants left as they are"));
                return;
            }
        };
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
                && let Err(err) = add(tenants, e, base, env_trust).await
            {
                say(&format!("tenant {}: not started: {err}", e.host));
            }
        }
    }

    /// SIGHUP: the file read again (Unix; elsewhere at start only).
    async fn reloads(file: PathBuf, tenants: Tenants, base: Config, env_trust: TrustedProxies) {
        #[cfg(unix)]
        {
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()) {
                Ok(mut hup) => {
                    while hup.recv().await.is_some() {
                        say("SIGHUP: the tenants file read again");
                        reload(&file, &tenants, &base, &env_trust).await;
                    }
                }
                Err(e) => say(&format!(
                    "no SIGHUP ({e}): the tenants file is read at start only"
                )),
            }
        }
        #[cfg(not(unix))]
        let _ = (file, tenants, base, env_trust);
        std::future::pending::<()>().await
    }

    pub(super) async fn run(
        file: &Path,
        http: SocketAddr,
        stop: Option<tokio::sync::oneshot::Receiver<()>>,
    ) -> io::Result<()> {
        // Shared by every tenant: STUN servers and the link's timings; never a tenant's
        // forwarded QUIC port (each sets its own).
        let base = Config::default().link_from_env()?;
        // Tenants are sidecars: no broker, so nothing to turn on.
        if switches::value("IDN_MQTT_COMMANDS").is_some() {
            say("IDN_MQTT_COMMANDS does nothing with tenants: a tenant has no MQTT broker");
        }
        let env_trust = TrustedProxies::from_env();
        let tenants = Tenants::new();
        let entries = load(file)?;
        // One tenant that can't start (a damaged volume, a QUIC port taken) doesn't keep
        // the others from serving: said, left out, tried again at the next SIGHUP.
        for e in &entries {
            if let Err(err) = add(&tenants, e, &base, &env_trust).await {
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
        use axum::serve::ListenerExt;
        let listener = tokio::net::TcpListener::bind(http).await?.tap_io(|tcp| {
            let _ = tcp.set_nodelay(true);
            idn_open_protocol::mux::limit_unsent(tcp);
        });
        // A stop: every tenant's links closed and commits finished (together), then the
        // HTTP server, as with one Site Manager.
        use std::future::IntoFuture as _;
        let (go, gone) = tokio::sync::watch::channel(false);
        let serve = axum::serve(
            listener,
            tenants
                .router()
                .into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            let mut gone = gone;
            let _ = gone.wait_for(|g| *g).await;
        })
        .into_future();
        let reloading = reloads(file.to_owned(), tenants.clone(), base, env_trust);
        let stopping = async {
            match stop {
                Some(rx) => {
                    let _ = rx.await;
                }
                None => stopped().await,
            }
            say("stopping");
            let _ =
                tokio::time::timeout(std::time::Duration::from_secs(4), tenants.shutdown()).await;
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
