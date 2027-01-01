//! IDN Discovery Server, compatible with NDI discovery servers and clients (spec chapter 8).
//! With `--trust-dir` it is also the site authority (§E.10) and the **IDN Site Manager**
//! (spec/extensions/idn-node.md §N.11): devices join, and the operator approves, denies and
//! revokes them in the Site Manager's web panel or with commands typed on the console.
//!
//! Options: `idn discovery-server --help` (the `idn-site-manager` program takes the same).

use crate::typed::SiteCommand;
use idn_open_protocol::trust::OptionScope;
use std::io::BufRead;
use std::sync::mpsc;
use std::time::Duration;

const USAGE: &str = "usage: idn discovery-server [--port P] [--trust-dir DIR [--passphrase TEXT|-|@FILE | env IDN_PASSPHRASE]\n\
    \x20                   [--panel-port N | --no-panel] [--panel-password-file FILE] [--no-announce]\n\
    \x20                   [--restore BACKUP] [--setup]]\n\
    \x20                  (the idn-site-manager program takes the same options and is always a Site Manager)\n\
    \x20 --trust-dir DIR   be the site authority and IDN Site Manager (site CA and device list kept in DIR)\n\
    \x20 --site-manager    the same, in IDN_SITE_MANAGER_DIR (the IDN Node's: how its service runs it),\n\
    \x20                   else \"site-manager\" in the state folder\n\
    \x20 --setup           make the site's keys (and the site password from IDN_SITE_PASSWORD, if set)\n\
    \x20                   and stop: the carrier's install step before the Node runs it\n\
    \x20 --passphrase      devices that know it join by themselves, nobody asked, until one of\n\
    \x20                   them is revoked (then not until it is changed); at least 8\n\
    \x20                   characters; it does not encrypt the site's keys;\n\
    \x20                   -: read from standard input, @FILE: from a file\n\
    \x20 --panel-port N    the Site Manager's web panel (https, all interfaces; default 29202)\n\
    \x20 --panel-password-file FILE   set the site password from the file's first line\n\
    \x20 --no-announce     don't announce the site on mDNS (new IDN Nodes then need its address)\n\
    \x20 --keep-api-keys   with --restore: the backup's API keys stay as they were (else\n\
    \x20                   they are switched off)\n\
    \x20 --keep-login-tokens  with --restore: the backup's login tokens stay as they were\n\
    \x20                   (else every person signs in again)\n\
    \x20 --restore BACKUP  restore a backup of the site into DIR first (its passphrase from\n\
    \x20                   IDN_BACKUP_PASSPHRASE, else asked)\n\
    \x20 --no-link         no link component (machines from outside, the /api/ API on IDN_HTTP,\n\
    \x20                   0.0.0.0:8080, QUIC on IDN_QUIC, [::]:29206: IPv6 and IPv4): the audit then a file\n\
    \x20 --http-port N     the link component's HTTP port (over IDN_HTTP's)\n\
    \x20 --quic-port N|off its QUIC port (over IDN_QUIC's)\n\
    settings: the command line, else the environment, else DIR/settings.env (idn-site-manager),\n\
    \x20 else the defaults (below them what the API saved: mqtt.json, the site's store); the start\n\
    \x20 line says where each came from\n\
    console commands (with --trust-dir):\n\
    \x20 pairing [SECONDS]  open the pairing window (default 120)   close     close it\n\
    \x20 pending            list join requests with their codes      devices   list enrolled devices\n\
    \x20 approve ID | deny ID | revoke FINGERPRINT | clear FINGERPRINT (allow a denied/revoked device again)\n\
    \x20 options            list the site's options (E.20)   settings  everything the site sets, by scope\n\
    \x20 set KEY VALUE [device FP | output NAME | input NAME]   unset KEY [same scope]\n\
    \x20 panel-password TEXT   set the Site Manager's site password (at least 8 characters)\n\
    \x20 backup FILE        a backup of the site (its keys, devices, options), its passphrase\n\
    \x20                    from IDN_BACKUP_PASSPHRASE, else asked";

/// The scope words after `set KEY VALUE` / `unset KEY`: nothing (site-wide),
/// `device FP`, `output NAME…` or `input NAME…` (names may have spaces).
fn option_scope(words: &[&str]) -> std::io::Result<OptionScope> {
    Ok(match words {
        [] => OptionScope::Site,
        ["device", fp] => OptionScope::Device((*fp).to_owned()),
        ["output", name @ ..] if !name.is_empty() => OptionScope::Output(name.join(" ")),
        ["input", name @ ..] if !name.is_empty() => OptionScope::Input(name.join(" ")),
        _ => {
            return Err(std::io::Error::other(
                "scope: nothing (site-wide), device FP, output NAME or input NAME",
            ));
        }
    })
}

/// What the main thread waits on: a console line, the console's end, or a stop.
enum Input {
    /// A line typed on the console.
    Line(String),
    /// Standard input closed (no console): it keeps serving.
    Closed,
    /// SIGTERM, Ctrl-C or (Windows) the Node's ask: it stops.
    Stop,
}

/// The console's lines and the stop signals, as one channel: a thread reads standard
/// input, another waits for SIGTERM or Ctrl-C (§SM.2.5).
fn inputs(console: bool) -> mpsc::Receiver<Input> {
    let (tx, rx) = mpsc::channel();
    if console {
        let t = tx.clone();
        std::thread::spawn(move || {
            for line in std::io::stdin().lock().lines() {
                let Ok(line) = line else { break };
                if t.send(Input::Line(line)).is_err() {
                    return;
                }
            }
            let _ = t.send(Input::Closed);
        });
    }
    // (Windows: asked to stop by the program that runs it, the Node.)
    #[cfg(windows)]
    if let Some(asked) = idn_common::ask_stop::Asked::listen() {
        let tx = tx.clone();
        std::thread::spawn(move || {
            if asked.wait() {
                let _ = tx.send(Input::Stop);
            }
        });
    }
    std::thread::spawn(move || {
        let Ok(rt) = idn_common::runtime::Builder::current_thread().build() else {
            return;
        };
        rt.block_on(stopped());
        let _ = tx.send(Input::Stop);
    });
    rx
}

/// Until SIGTERM (Unix) or Ctrl-C.
async fn stopped() {
    #[cfg(unix)]
    {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;
}

/// The next console line; `None` at a stop. The console's end leaves it waiting for one.
fn next_line(rx: &mpsc::Receiver<Input>) -> Option<String> {
    loop {
        match rx.recv() {
            Ok(Input::Line(l)) => return Some(l),
            Ok(Input::Closed) => {}
            Ok(Input::Stop) | Err(_) => return None,
        }
    }
}

/// `idn discovery-server`: no folder unless named (then a Site Manager, the link
/// component on unless `--no-link`, as in [`main_standalone`]).
pub fn main() -> std::io::Result<()> {
    run(false)
}

/// The `idn-site-manager` program (§SM.2.1): a Site Manager always, in `--trust-dir`, or
/// `IDN_SITE_MANAGER_DIR` with `--site-manager`, else [`crate::link::default_data_dir`]
/// (`IDN_DATA`, else the service's folder, made private); the link component on unless
/// `--no-link`.
pub fn main_standalone() -> std::io::Result<()> {
    run(true)
}

fn run(standalone: bool) -> std::io::Result<()> {
    // (The program's own format, when it set one first, stays.)
    idn_open_protocol::log::set_logger(idn_open_protocol::log::print_logger);
    let mut args = idn_open_protocol::cli::Args::new(USAGE);
    let Options {
        port,
        mut trust_dir,
        passphrase,
        restore,
        keep_api_keys,
        keep_login_tokens,
        setup,
        node_run,
        link,
        cli,
        panel_port,
        panel,
        announce,
        password_file,
    } = options(&mut args);
    // The program on its own is always a Site Manager: its service's folder unless named.
    if standalone && trust_dir.is_none() {
        let d = crate::link::default_data_dir();
        crate::link::private_volume(&d, None)?;
        trust_dir = Some(d.to_string_lossy().into_owned());
    }
    let passphrase = passphrase
        .filter(|p| !p.is_empty())
        .or_else(crate::config::passphrase);
    if passphrase.is_some() && trust_dir.is_none() {
        args.fail("--passphrase needs --trust-dir");
    }
    // A backup (idn-site-manager.md §SM.8): restored from the command line, or staged by the
    // panel at the last run, before the authority opens its keys.
    let restored = restore_first(
        &args,
        &trust_dir,
        &restore,
        keep_api_keys,
        keep_login_tokens,
    )?;
    if setup && trust_dir.is_none() {
        args.fail("--setup needs --trust-dir or --site-manager");
    }
    let Some(d) = trust_dir else {
        // A discovery server alone (no site).
        return discovery_alone(port);
    };
    let dir = std::path::PathBuf::from(&d);
    // Set up and stop (the carrier's install step, before the IDN Node runs it): the keys are made; the
    // site password from the environment, never a command line.
    // As at a start: a staged backup put in place, and after a restore this machine's
    // certificate from the restored keys.
    if setup {
        return set_up(&dir, &d, passphrase, restored);
    }
    // The site password: from a file, then (a container or a service) from the environment
    // at each start, which wins (the file's left the environment's out).
    // The example's placeholder (an old compose file) isn't a password (
    // the published one let anyone on the network in). Both set by the start, the one way
    // (§SM.3.5): a changed password withdraws the administrator's tokens; the file's was
    // written here before, and withdrew none.
    let from_file = password_from_file(&password_file)?;
    let env = if node_run {
        None
    } else {
        crate::env_site_password()
    };
    let password = start_password(env, from_file);
    let config = crate::config::SmConfig::load(&dir, &cli, false)?;
    let link = if link {
        idn_common::out_line!("{}", config.describe());
        Some(config.link_component()?)
    } else {
        None
    };
    // The stop signals are listened for from before the start: one that comes while it
    // starts (slow, with a database that takes its time) is acted on once it has, not
    // lost, and not ignored as a first process of a container ignores a signal nobody
    // listens for.
    let rx = inputs(true);
    let site = crate::host::start(
        crate::host::Config {
            passphrase,
            discovery_port: port,
            api_port: panel.then_some(panel_port),
            announce,
            // A new site run by the IDN Node (idn-site-manager.md §SM.2.2).
            open_new_site: node_run.then_some(Duration::from_secs(1800)),
            password,
            restored,
            ..config.host_config(link)
        },
        |line| idn_common::out_line!("{line}"),
    )?;
    let a = site.authority().clone();
    // Operator commands on stdin. Without a console (stdin closed), it keeps serving
    // until SIGTERM or Ctrl-C, then stops: the link's machines told, its store closed
    // (§SM.2.5).
    console(&a, &site, &dir, &rx);
    // (The authority's handle let go first: it holds the site's database, which the stop
    // waits to see closed.)
    drop(a);
    idn_common::out_line!("stopping");
    site.stop();
    idn_common::out_line!("stopped");
    Ok(())
}

/// The command line's options, as [`run`] reads them.
struct Options {
    port: u16,
    trust_dir: Option<String>,
    passphrase: Option<String>,
    restore: Option<String>,
    keep_api_keys: bool,
    keep_login_tokens: bool,
    setup: bool,
    node_run: bool,
    link: bool,
    cli: crate::config::CommandLine,
    panel_port: u16,
    panel: bool,
    announce: bool,
    password_file: Option<String>,
}

/// The options read from the command line (a wrong one stops the program, with the usage).
fn options(args: &mut idn_open_protocol::cli::Args) -> Options {
    let mut port = idn_open_protocol::discovery::ds::DEFAULT_PORT;
    let (mut trust_dir, mut passphrase) = (None::<String>, None::<String>);
    let mut restore = None::<String>;
    let mut keep_api_keys = false;
    let mut keep_login_tokens = false;
    let mut setup = false;
    // Run by the IDN Node (`--site-manager`).
    let mut node_run = false;
    // The link component (§SM.2.5), wherever there is a site.
    let mut link = true;
    // The command line's layer of the settings (crate::config).
    let mut cli = crate::config::CommandLine::default();
    let (mut panel_port, mut panel, mut announce, mut password_file) =
        (crate::PANEL_PORT, true, true, None::<String>);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--port" => port = args.value("--port"),
            "--trust-dir" => trust_dir = Some(args.value("--trust-dir")),
            "--site-manager" => {
                node_run = true;
                trust_dir = Some(crate::config::node_folder().to_string_lossy().into_owned())
            }
            "--setup" => setup = true,
            "--passphrase" => {
                let v: String = args.value("--passphrase");
                passphrase = Some(
                    idn_common::secret::from_argument(&v)
                        .unwrap_or_else(|e| args.fail(&format!("--passphrase: {e}"))),
                );
            }
            "--panel-port" => panel_port = args.value("--panel-port"),
            "--no-panel" => panel = false,
            "--no-announce" => announce = false,
            "--panel-password-file" => password_file = Some(args.value("--panel-password-file")),
            "--restore" => restore = Some(args.value::<String>("--restore")),
            "--keep-api-keys" => keep_api_keys = true,
            "--keep-login-tokens" => keep_login_tokens = true,
            "--no-link" => link = false,
            "--http-port" => cli.http_port = Some(args.value("--http-port")),
            "--quic-port" => {
                let v: String = args.value("--quic-port");
                cli.quic_port = Some(if idn_common::switches::says_off(v.trim()) {
                    None
                } else {
                    match v.trim().parse::<u16>() {
                        Ok(p) => Some(p),
                        Err(_) => args.fail("--quic-port: a port or off"),
                    }
                });
            }
            "-h" | "--help" => args.help(),
            s => args.fail(&format!("unexpected argument: {s}")),
        }
    }
    Options {
        port,
        trust_dir,
        passphrase,
        restore,
        keep_api_keys,
        keep_login_tokens,
        setup,
        node_run,
        link,
        cli,
        panel_port,
        panel,
        announce,
        password_file,
    }
}

/// The backup named with `--restore`, then the one the panel staged, put in the site's
/// folder: whether one was.
fn restore_first(
    args: &idn_open_protocol::cli::Args,
    trust_dir: &Option<String>,
    restore: &Option<String>,
    keep_api_keys: bool,
    keep_login_tokens: bool,
) -> std::io::Result<bool> {
    // A backup put in place at this start (the console's or the panel's).
    let mut restored = false;
    if let Some(d) = trust_dir {
        let dir = std::path::Path::new(d);
        if let Some(f) = restore {
            let data = std::fs::read(f)?;
            let pass = idn_common::switches::secret_or_ask(
                "IDN_BACKUP_PASSPHRASE",
                "the backup's passphrase:",
            )?;
            let (m, files) = idn_open_protocol::backup::open(&data, &pass)?;
            if m.kind != "site-manager" {
                return Err(std::io::Error::other(format!(
                    "{f} is a backup of {:?}, not of a Site Manager",
                    m.kind
                )));
            }
            let keep = crate::tokens::keep_api_keys_asked(keep_api_keys);
            let keep_logins = crate::tokens::keep_login_tokens_asked(keep_login_tokens);
            // What follows a restore (the store renewed, the backup's API keys switched
            // off) is done by the next start that opens the store, this one or, after
            // `--setup`, the service's: the folder's mark says so until then (after
            // `--setup` it was never done). Both marks before the first file: cut off
            // partway, the folder isn't started as a site.
            crate::restores::restore_begins(dir, &crate::tokens::restore_note(keep, keep_logins))?;
            idn_open_protocol::backup::restore(&files, dir, true)?;
            crate::restores::restore_in_place(dir)?;
            idn_common::out_line!(
                "restored {} files from the backup of {} ({})",
                files.len(),
                m.created,
                m.build
            );
            idn_common::out_line!("{}", crate::REVOKED_SINCE);
            restored = true;
        }
        // The panel's staged backup here too (`--setup`, and before a password file is
        // set: the backup's folder mustn't then replace it).
        if crate::site_lists::apply_staged(dir)? {
            idn_common::out_line!("restored the backup the panel staged");
            restored = true;
        }
    } else if restore.is_some() {
        args.fail("--restore needs --trust-dir");
    }
    Ok(restored)
}

/// A discovery server alone (no site), until a stop.
fn discovery_alone(port: u16) -> std::io::Result<()> {
    let server = idn_open_protocol::discovery::DiscoveryServer::start(port)?;
    idn_common::out_line!("discovery server listening on port {}", server.port());
    let rx = inputs(false);
    while next_line(&rx).is_some() {}
    drop(server);
    idn_common::out_line!("discovery server stopped");
    Ok(())
}

/// `--setup`: the site's keys made in `dir` (and the site password from the environment),
/// then the program stops.
fn set_up(
    dir: &std::path::Path,
    d: &str,
    passphrase: Option<String>,
    restored: bool,
) -> std::io::Result<()> {
    // On Postgres the site CA is the database's: set up here, without the store putting
    // the folder back first, a new CA would be made and later overwrite the real one.
    if idn_store::Backend::env_is_postgres() {
        return Err(idn_common::err::invalid_input(
            "--setup: the state is in Postgres (IDN_STORE): start the Site Manager \
             instead (it makes the site CA in the database at its first start)",
        ));
    }
    // The site's options in its one settings store (§SM.5.4), as at a start: a staged
    // backup put in place first (it holds the store's file).
    std::fs::create_dir_all(dir)?;
    crate::restores::refuse_under_way(dir)?;
    let mut restored = restored;
    if crate::site_lists::apply_staged(dir)? {
        idn_common::out_line!("restored the backup the panel staged");
        restored = true;
    }
    let file = dir.join(crate::site_lists::STORE_FILE);
    crate::restores::refuse_lost_store(&file, dir, dir)?;
    let store = idn_store::Store::open_redb(&file)?;
    let settings = crate::site_settings::SiteSettings::open(&store)?;
    let a = crate::host::open_authority(
        dir,
        passphrase,
        restored,
        None,
        &settings,
        &|line| println!("{line}"),
        None,
    )?;
    // The one way (§SM.3.5): a changed password withdraws the administrator's tokens
    // (a restored site's included), the same one nothing.
    if let Some(p) = crate::env_site_password() {
        crate::users::reset_site_password(&a, dir, &store, &p, None)?;
        println!("site password set");
    }
    println!("site set up in {d}");
    Ok(())
}

/// The site password from `--panel-password-file`, when named (one too short stops the
/// start).
fn password_from_file(password_file: &Option<String>) -> std::io::Result<Option<String>> {
    Ok(match password_file {
        Some(f) => {
            let p = std::fs::read_to_string(f)?;
            let p = p.lines().next().unwrap_or("").trim().to_owned();
            // (A file's password too short stops the start, as before.)
            idn_web::PasswordGate::check_password_rules(&p).map_err(|_| {
                idn_common::err::invalid_input(format!(
                    "{f}: the site password needs {} characters or more",
                    idn_web::PasswordGate::MIN_PASSWORD
                ))
            })?;
            idn_common::out_line!("site password from {f}");
            Some(p)
        }
        None => None,
    })
}

/// The operator's commands typed on the console, one per line, until a stop.
fn console(
    a: &idn_authority::Authority,
    site: &crate::host::Handle,
    dir: &std::path::Path,
    rx: &mpsc::Receiver<Input>,
) {
    // A stop that came while a command waited for its next line.
    let mut stopping = false;
    while !stopping && let Some(line) = next_line(rx) {
        let w: Vec<&str> = line.split_whitespace().collect();
        let Some(r) = command(w.as_slice(), a, site, dir, rx) else {
            stopping = true;
            continue;
        };
        if let Err(e) = r {
            println!("error: {e}");
        }
    }
}

/// One console command, its words `w`: what it did, or `None` when a stop came while it
/// waited for its next line.
fn command(
    w: &[&str],
    a: &idn_authority::Authority,
    site: &crate::host::Handle,
    dir: &std::path::Path,
    rx: &mpsc::Receiver<Input>,
) -> Option<std::io::Result<()>> {
    Some(match w {
        [] => Ok(()),
        ["pairing"] => {
            a.open_pairing(Duration::from_secs(120));
            println!("pairing window open for 120 s");
            Ok(())
        }
        ["pairing", s] => match s.parse::<u64>() {
            Ok(n) => {
                a.open_pairing(Duration::from_secs(n));
                println!("pairing window open for {n} s");
                Ok(())
            }
            Err(_) => Err(std::io::Error::other("pairing SECONDS")),
        },
        ["close"] => {
            a.close_pairing();
            println!("pairing window closed");
            Ok(())
        }
        ["pending"] => {
            print_pending(a);
            Ok(())
        }
        ["devices"] => {
            print_devices(a);
            Ok(())
        }
        // The changes the API makes, made through it as the built-in administrator:
        // checked, audited and sent to the store's copy of the folder as theirs, the
        // same rules (a revoke lists the machine for good; one that left the site
        // included).
        ["approve", id] => id
            .parse()
            .map_err(|_| std::io::Error::other("approve ID"))
            .and_then(|id| as_admin(site, &SiteCommand::Approve { id, name: None })),
        ["deny", id] => id
            .parse()
            .map_err(|_| std::io::Error::other("deny ID"))
            .and_then(|id| as_admin(site, &SiteCommand::Deny { id })),
        ["revoke", fp] => as_admin(
            site,
            &SiteCommand::Revoke {
                fingerprint: (*fp).to_owned(),
            },
        ),
        ["clear", fp] => as_admin(
            site,
            &SiteCommand::Clear {
                fingerprint: (*fp).to_owned(),
            },
        ),
        // Site-wide options (§E.20): set KEY VALUE [device FP | output NAME | input NAME],
        // kept in the site's one settings store (§SM.5.4).
        ["options"] => print_options(site),
        // Everything the site sets for its machines, by scope (§SM.5.4): the options,
        // the module files (by name) and the templates (by name).
        ["settings"] => print_settings(site),
        // "Require encryption" blocks every NDI device: repeated with `confirm` to apply.
        ["set", "secure.require", "true", rest @ ..] if rest.last() != Some(&"confirm") => {
            println!(
                "Requiring encryption blocks ALL NDI devices (NDI cameras, monitors, NDI Tools and other NDI\n\
                 software) on the machines it covers; only IDN devices that can encrypt stay connected.\n\
                 To apply it, type the same command with \"confirm\" at the end."
            );
            Ok(())
        }
        ["set", key, value, rest @ ..] => {
            let rest = rest.strip_suffix(&["confirm"]).unwrap_or(rest);
            option_scope(rest).and_then(|sc| {
                a.set_option(&sc, key, value)
                    .map(|v| println!("version {v}"))
            })
        }
        ["unset", key, rest @ ..] => option_scope(rest)
            .and_then(|sc| a.unset_option(&sc, key).map(|v| println!("version {v}"))),
        ["panel-password", rest @ ..] if !rest.is_empty() => as_admin(
            site,
            &SiteCommand::Password {
                password: crate::typed::Secret(rest.join(" ")),
            },
        )
        .map(|()| println!("site password set; log in with it")),
        // A backup of the site (idn-site-manager.md §SM.8): its passphrase from
        // IDN_BACKUP_PASSPHRASE as a restore takes it (rather than asking for it
        // anyway), else on the next line.
        ["backup", file] => return backup(file, dir, rx),
        ["help"] => {
            println!("{USAGE}");
            Ok(())
        }
        _ => Err(std::io::Error::other("unknown command (try help)")),
    })
}

/// `pending`: the join requests with their codes.
fn print_pending(a: &idn_authority::Authority) {
    for r in a.pending() {
        println!(
            "  {}  {:?} ({}) code {} fingerprint {}",
            r.id,
            r.name,
            r.kind,
            idn_open_protocol::trust::show_code(&r.code),
            r.fingerprint
        );
    }
}

/// `devices`: the enrolled devices.
fn print_devices(a: &idn_authority::Authority) {
    for d in a.devices() {
        println!(
            "  {}  {:?} ({}){}{}",
            d.fingerprint,
            d.name,
            d.kind,
            if d.revoked { " REVOKED" } else { "" },
            if d.online { " online" } else { "" }
        );
    }
}

/// `options`: the site's options, by scope.
fn print_options(site: &crate::host::Handle) -> std::io::Result<()> {
    site.settings().options().map(|o| {
        println!("  version {}", o.version);
        for (scope, k, v) in o.entries() {
            let where_ = match scope {
                OptionScope::Site => "site".to_owned(),
                OptionScope::Device(fp) => format!("device {fp}"),
                OptionScope::Output(n) => format!("output {n:?}"),
                OptionScope::Input(n) => format!("input {n:?}"),
            };
            println!("  {where_}: {k} = {v}");
        }
    })
}

/// `settings`: everything the site sets, by scope.
fn print_settings(site: &crate::host::Handle) -> std::io::Result<()> {
    site.settings().entries().map(|all| {
        for e in all {
            let shown = match e.kind {
                crate::site_settings::Kind::Option => format!("{} = {}", e.name, e.value),
                _ => e.name.clone(),
            };
            println!("  {} {}: {shown}", e.kind.name(), e.scope.text());
        }
    })
}

/// `backup FILE`: a backup of the site written to `file`; `None` when a stop came while it
/// waited for the passphrase.
fn backup(
    file: &str,
    dir: &std::path::Path,
    rx: &mpsc::Receiver<Input>,
) -> Option<std::io::Result<()>> {
    // (Not `switches::secret_or_ask`: the console's thread holds standard
    // input's lock for its whole run; a second reader would wait on it for ever.)
    let l = match idn_common::switches::value("IDN_BACKUP_PASSPHRASE") {
        Some(p) => Some(p),
        None => {
            println!("the backup's passphrase (at least 8 characters):");
            // From the console's own reader (it holds what was typed ahead).
            next_line(rx)
        }
    };
    let l = l?;
    Some(Ok(()).and_then(|()| {
        let b = crate::backups::make(dir, &crate::backup_skip(), l.trim_end_matches(['\r', '\n']))?;
        std::fs::write(file, &b)?;
        println!(
            "backup written to {file} ({} KB); keep it and its passphrase safe",
            b.len() / 1024 + 1
        );
        Ok(())
    }))
}

/// A console command run as the built-in administrator through the API's one path
/// ([`crate::host::Handle::run`]: audited, the store's copy of the folder told, the same
/// rules as over HTTP). Without the API (`--no-panel`): refused, said so.
fn as_admin(site: &crate::host::Handle, c: &SiteCommand) -> std::io::Result<()> {
    site.run(crate::users::ADMIN, c)
        .map(|_| ())
        .map_err(|mut e| {
            if site.api().is_none() {
                e.text += " (the console's changes go through the Site Manager's API: start it without --no-panel)";
            }
            std::io::Error::other(e)
        })
}

/// The site password the start sets ([`crate::host::Config::password`]): the
/// environment's, which wins, else the password file's (also when the environment's is
/// too short to be taken, as when the file's was set first and the environment's refused).
/// With no file, the environment's as it is (one too short is said by the start).
fn start_password(env: Option<String>, file: Option<String>) -> Option<String> {
    match file {
        Some(f) => env
            .filter(|p| idn_web::PasswordGate::check_password_rules(p).is_ok())
            .or(Some(f)),
        None => env,
    }
}

#[cfg(test)]
mod tests {
    use idn_common::ports;

    /// A password file's password is set by the start (so a changed one withdraws the
    /// administrator's tokens, §SM.3.5), the environment's winning when it can be taken
    #[test]
    fn the_password_files_password_is_the_starts() {
        let s = |v: &str| Some(v.to_owned());
        assert_eq!(super::start_password(None, s("from-file")), s("from-file"));
        assert_eq!(
            super::start_password(s("from-env1"), s("from-file")),
            s("from-env1")
        );
        assert_eq!(
            super::start_password(s("short"), s("from-file")),
            s("from-file")
        );
        assert_eq!(super::start_password(s("from-env1"), None), s("from-env1"));
        assert_eq!(super::start_password(s("short"), None), s("short"));
        assert_eq!(super::start_password(None, None), None);
    }

    /// The usage names the command as it is typed (`idn discovery-server`) and the ports
    /// the port list gives (idn-ports.md P.2, P.5).
    #[test]
    fn the_usage_names_the_command_and_its_ports() {
        let usage = super::USAGE;
        assert!(usage.starts_with("usage: idn discovery-server "));
        assert!(!usage.contains("idn-discovery-server"));
        assert!(usage.contains(&format!("default {})", ports::SITE_MANAGER)));
        assert!(usage.contains(&format!("0.0.0.0:{}", ports::SITE_MANAGER_HTTP)));
        assert_eq!(
            crate::config::DEFAULT_HTTP,
            format!("0.0.0.0:{}", ports::SITE_MANAGER_HTTP)
        );
    }
}
