//! The setup commands for an installer that carries the Node (idn-node.md §N.2.1), and
//! the link's own commands: `join --token`, `secret set`, `module set|on|off`, `token
//! --new`, `update carrier` and `polkit-check`. (`update carrier` writes its file
//! directly, as root / an administrator, with or without the service.)
//!
//! The setup commands talk to the running service over its local API for programs
//! (`http://127.0.0.1:29208`, §N.46) with the API token (`api.token` in the Node's
//! state, readable by root / administrators and the service only), waiting up to 30 s for
//! the service to answer (an installer runs them right after `service install`). Each
//! prints one line and exits 0, or says why on one line and exits 1. Through the local
//! API rather than the IPC: the calls are the ones a program makes later (§N.46), with
//! the same checks, and the API token is what proves the caller is root or an
//! administrator. The token goes only to the Node's own listener: a program that took the
//! port while the service was down gets nothing (Linux: the listener must be the state
//! folder's user or root; Windows: the service's own process).
//!
//! `--state DIR` points them at a Node run with `run --state DIR`, `--user` at one run
//! with `run --user`, and `--api ADDRESS:PORT` at a local API on another address
//! (`run --api-listen`). What can't be reached says which Node was looked for (its state
//! folder and address) and these options.

use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How long a setup command waits for the service's local API.
const WAIT: Duration = Duration::from_secs(30);

/// Where a setup command finds the Node: its state folder (`--state DIR`, `--user` for a
/// Node run with `--user`, default the service's) and its local API.
pub struct Target {
    /// The Node's state folder.
    pub state: PathBuf,
    /// The local API's address.
    pub listen: SocketAddr,
    /// The state folder is the service's (no `--state`, no `--user`).
    pub system: bool,
}

impl Target {
    /// `--state DIR`, `--user` and `--api ADDRESS:PORT` from `args` (the rest returned in
    /// order).
    pub fn from_args(args: &mut idn_open_protocol::cli::Args) -> (Target, Vec<String>) {
        let mut t = Target {
            state: idn_node::service::system_state_dir(),
            listen: idn_node::link::service::listen_default(),
            system: true,
        };
        let mut rest = Vec::new();
        while let Some(a) = args.next() {
            match a.as_str() {
                "--state" => {
                    t.state = args.value::<String>("--state").into();
                    t.system = false;
                }
                "--user" => match idn_node::host::Place::user_state_dir() {
                    Some(d) => {
                        t.state = d;
                        t.system = false;
                    }
                    None => args.fail("--user: no user state directory here; give --state DIR"),
                },
                "--api" => t.listen = args.value("--api"),
                _ => rest.push(a),
            }
        }
        (t, rest)
    }

    /// Which Node was looked for, for the messages: the service's, or the one with this
    /// state folder, and how to point at another.
    fn which(&self) -> String {
        if self.system {
            format!(
                "the IDN Node service (state {}, local API {})",
                self.state.display(),
                self.listen
            )
        } else {
            format!(
                "the IDN Node with the state folder {} (local API {})",
                self.state.display(),
                self.listen
            )
        }
    }
}

/// How to reach a Node started otherwise, for the messages.
const OTHER_NODE: &str = "a Node started with `run --state DIR` needs `--state DIR` here too, \
     one started with `run --user` needs `--user` (and has a local API only with \
     `--api-listen`), and one with `--api-listen ADDRESS:PORT` needs `--api ADDRESS:PORT`";

/// `idn-node join --token IDNJ1-…`: the token to the running service (`POST /join`):
/// the site joined is kept as a remembered site and made the active one (§N.43).
pub fn join_token(t: &Target, token: &str) -> io::Result<()> {
    let body = serde_json::json!({ "token": token }).to_string();
    let answer = call_waiting(t, "POST", "/join", "application/json", &body)?;
    let v: serde_json::Value = serde_json::from_str(&answer).unwrap_or_default();
    // (A token of the kind that waits: asked, not joined.)
    if let Some(site) = v["link"]["waiting"].as_str() {
        let site = if site.is_empty() { "the site" } else { site };
        println!(
            "asked to join {site}: waiting for an administrator there to admit this machine \
             (it joins by itself then; nothing more to do here)"
        );
        return Ok(());
    }
    println!(
        "joined the site as {}",
        v["link"]["name"].as_str().unwrap_or("this machine")
    );
    Ok(())
}

/// `idn-node secret set NAME --stdin`: the value from standard input (one line, its end
/// taken off), never on a command line (`PUT /secrets/{name}`).
pub fn secret_set(t: &Target, name: &str) -> io::Result<()> {
    let mut value = String::new();
    io::stdin().read_line(&mut value)?;
    let value = value.trim_end_matches(['\r', '\n']);
    if value.is_empty() {
        return Err(io::Error::other("no value on standard input"));
    }
    if !idn_node::link::settings::valid_secret_name(name) {
        return Err(io::Error::other(format!(
            "{name:?}: a secret's name is letters, digits, -, _ and . (not first, not two together)"
        )));
    }
    let body = serde_json::json!({ "value": value }).to_string();
    call_waiting(
        t,
        "PUT",
        &format!("/secrets/{name}"),
        "application/json",
        &body,
    )?;
    println!("secret {name} set");
    Ok(())
}

/// `idn-node module set NAME FILE`: the settings file checked here as the Node reads it,
/// then written as given (`PUT /settings/files/{name}`, TOML), the modules restarted.
pub fn module_set(t: &Target, name: &str, file: &Path) -> io::Result<()> {
    let text = std::fs::read_to_string(file)
        .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", file.display())))?;
    idn_node::link::settings::check(&text)?;
    let answer = call_waiting(
        t,
        "PUT",
        &format!("/settings/files/{}", path_part(name)?),
        "application/toml",
        &text,
    )?;
    println!("module {name} set{}", problems(&answer));
    Ok(())
}

/// `idn-node module on|off NAME`: every module in the file on or off
/// (`PUT /settings/files/{name}/enabled`).
pub fn module_switch(t: &Target, name: &str, on: bool) -> io::Result<()> {
    let body = serde_json::json!({ "enabled": on }).to_string();
    let answer = call_waiting(
        t,
        "PUT",
        &format!("/settings/files/{}/enabled", path_part(name)?),
        "application/json",
        &body,
    )?;
    println!(
        "module {name} {}{}",
        if on { "on" } else { "off" },
        problems(&answer)
    );
    Ok(())
}

/// `idn-node update carrier PRODUCT --key HEX --run "COMMAND … {package} …"
/// [--installed-version V]` registers the application carrying IDN here: written straight
/// to `update-carrier.json` in the Node's state (readable and writable by the state
/// folder's account only), whether or not the service runs, never through the local API
/// (the command runs as the Node's account). Only the state folder's owner, root or an
/// elevated administrator may ([`as_carrier_writer`]). `update carrier --clear` removes
/// it; `update carrier` alone shows it. An install under way is decided against the new
/// registration at once (its installer registering its new version says it went in).
pub fn update_carrier(t: &Target, rest: &[String]) -> io::Result<()> {
    let (mut product, mut key, mut run, mut version, mut clear) =
        (None, None, None, String::new(), false);
    let mut it = rest.iter();
    while let Some(a) = it.next() {
        let mut value = |name: &str| {
            it.next()
                .cloned()
                .ok_or_else(|| idn_common::err::invalid_input(format!("{name}: a value")))
        };
        match a.as_str() {
            "--key" => key = Some(value("--key")?),
            "--run" => run = Some(value("--run")?),
            "--installed-version" => version = value("--installed-version")?,
            "--clear" => clear = true,
            s if s.starts_with("--") => {
                return Err(idn_common::err::invalid_input(format!("unexpected {s}")));
            }
            s if product.is_none() => product = Some(s.to_owned()),
            s => return Err(idn_common::err::invalid_input(format!("unexpected {s:?}"))),
        }
    }
    if clear {
        if product.is_some() || key.is_some() || run.is_some() {
            return Err(idn_common::err::invalid_input("--clear takes nothing else"));
        }
        as_carrier_writer(&t.state)?;
        idn_node::update::set_carrier(&t.state, None)?;
        println!("no carrier: update offers are refused here");
        return Ok(());
    }
    let (Some(product), Some(key), Some(run)) = (product, key, run) else {
        if rest.is_empty() {
            as_carrier_writer(&t.state)?;
            match idn_node::update::carrier(&t.state) {
                Some(c) => println!(
                    "carried by {} {} (key {}…), installs with: {}",
                    c.product,
                    c.version,
                    c.key.get(..16).unwrap_or(""),
                    c.run
                ),
                None => println!("no carrier: update offers are refused here"),
            }
            return Ok(());
        }
        return Err(idn_common::err::invalid_input(
            "update carrier PRODUCT --key HEX --run \"COMMAND {package}\" [--installed-version V]",
        ));
    };
    let c = idn_node::update::Carrier {
        product,
        key,
        run,
        version,
    };
    c.check()?;
    as_carrier_writer(&t.state)?;
    idn_node::update::set_carrier(&t.state, Some(&c))?;
    println!(
        "carried by {}: its releases are installed with its command",
        c.product
    );
    Ok(())
}

/// May this process write the carrier registration of the Node whose state is `dir`?
/// Its command runs as the Node's account (SYSTEM, the service's user), so only that
/// account, root or an elevated administrator: on Linux, root takes the state folder's
/// user first ([`as_state_owner`]; the folder made, 0700, when the service never ran:
/// systemd hands it to the service's user at its start), anyone else must own the folder;
/// on Windows, the system's state folder needs an elevated administrator (made and locked
/// down to SYSTEM and administrators if the service never ran; a user's own Node's state
/// is that user's).
fn as_carrier_writer(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid has no arguments and can't fail.
        let euid = unsafe { libc::geteuid() };
        if euid == 0 && !dir.exists() {
            idn_common::fsutil::private_dir(dir)?;
            return Ok(());
        }
        as_state_owner(dir)?;
        // SAFETY: as above (after as_state_owner it may be the folder's user).
        let euid = unsafe { libc::geteuid() };
        if euid != 0
            && let Ok(m) = std::fs::metadata(dir)
            && m.uid() != euid
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "{}: the carrier is registered as root or as the folder's owner (its command runs as the Node)",
                    dir.display()
                ),
            ));
        }
        Ok(())
    }
    #[cfg(windows)]
    {
        let system = idn_node::service::system_state_dir();
        let same = |a: &Path, b: &Path| {
            a == b || matches!((a.canonicalize(), b.canonicalize()), (Ok(x), Ok(y)) if x == y)
        };
        if same(dir, &system) {
            if !idn_node::ipc::elevated(std::process::id()) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "the carrier is registered by an administrator (elevated): its command runs as the Node's service",
                ));
            }
            // Before the service was ever installed: the folder made SYSTEM's and the
            // administrators' only now, as the service's install makes it.
            if !dir.exists() {
                std::fs::create_dir_all(dir)?;
                idn_common::fsutil::lock_down_dir(dir)?;
            }
        }
        Ok(())
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = dir;
        Ok(())
    }
}

/// The problems a settings answer lists, for the line printed: none, or `; warnings: …`.
fn problems(answer: &str) -> String {
    let v: serde_json::Value = serde_json::from_str(answer).unwrap_or_default();
    let mut said = Vec::new();
    for w in v["warnings"].as_array().into_iter().flatten() {
        said.extend(w.as_str().map(str::to_owned));
    }
    for p in v["sql_problems"].as_array().into_iter().flatten() {
        if let (Some(a), Some(b)) = (p[0].as_str(), p[1].as_str()) {
            said.push(format!("{a}: {b}"));
        }
    }
    if let Some(r) = v["restart_needed"].as_array().filter(|r| !r.is_empty()) {
        let r: Vec<&str> = r.iter().filter_map(|x| x.as_str()).collect();
        said.push(format!("restart the Node for {}", r.join(", ")));
    }
    if said.is_empty() {
        String::new()
    } else {
        format!("; {}", said.join("; "))
    }
}

/// A name as one part of a path: letters, digits, `-` and `_` (what the API takes).
fn path_part(name: &str) -> io::Result<&str> {
    if !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_".contains(c))
    {
        Ok(name)
    } else {
        Err(io::Error::other(format!(
            "{name:?}: a name is letters, digits, - and _"
        )))
    }
}

/// `idn-node token --new`: the local API's token made anew, on purpose (the Node never
/// replaces one it can't read on its own: the programs have it). The old one stops
/// working; the running Node takes the new one when restarted, and each program needs it.
pub fn new_token(t: &Target, rest: &[String]) -> io::Result<()> {
    if rest.first().map(String::as_str) != Some("--new") {
        return Err(io::Error::other(
            "token --new: makes a new api.token (the old one stops working; restart the Node and give the programs the new one)",
        ));
    }
    let dir = t.state.clone();
    as_state_owner(&t.state)?;
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("api.token");
    match std::fs::remove_file(&path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(io::Error::other(format!(
                "{}: the old token couldn't be removed: {e}",
                path.display()
            )));
        }
    }
    idn_node::link::local_api::token(&dir)?;
    println!(
        "a new API token is in {}: restart the Node (its service) to use it, and give it to the programs that use the local API",
        path.display()
    );
    Ok(())
}

/// The polkit rule's question (Linux service): may the service's user reboot, or restart
/// UNIT? Yes (exit 0) only when root's actions file has an action for it. Asked as
/// polkit's own user: reads that file only, touches no state, logs nothing.
pub fn polkit_check(args: &[String]) -> ! {
    let file = idn_node::link::actions::root_file()
        .unwrap_or_else(|| PathBuf::from("/etc/idn-node/actions.toml"));
    // A service named by an alias: its unit's own name, as systemd says (only the names
    // in root's file are looked up; `--` so a name can't be an option).
    let canonical = |name: &str| {
        std::process::Command::new("systemctl")
            .args(["show", "-p", "Id", "--value", "--", name])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
            .filter(|s| !s.is_empty())
    };
    let ok = idn_node::link::actions::load_root_file(&file).is_ok_and(|actions| match args {
        [w] => idn_node::link::actions::allowed(&actions, w, None),
        [w, unit] => idn_node::link::actions::allowed_with(&actions, w, Some(unit), canonical),
        _ => false,
    });
    std::process::exit(if ok { 0 } else { 1 })
}

/// A call to the running service's local API, waiting up to [`WAIT`] for it to answer
/// (and for its token to be there); its answer's body.
fn call_waiting(
    t: &Target,
    method: &str,
    path: &str,
    content_type: &str,
    body: &str,
) -> io::Result<String> {
    as_state_owner(&t.state)?;
    let end = Instant::now() + WAIT;
    loop {
        match call(t, method, path, content_type, body)? {
            Called::Answer(answer) => return Ok(answer),
            why if Instant::now() >= end => {
                let start = if t.system {
                    "is it installed and running? (idn-node service install); "
                } else {
                    "is it running? "
                };
                return Err(io::Error::other(match why {
                    Called::NoToken => format!(
                        "{} isn't there (waited {} s): {} hasn't started its local API; {start}{OTHER_NODE}",
                        t.state.join("api.token").display(),
                        WAIT.as_secs(),
                        t.which(),
                    ),
                    _ => format!(
                        "nothing answers on {} (waited {} s) for {}; {start}{OTHER_NODE}",
                        t.listen,
                        WAIT.as_secs(),
                        t.which(),
                    ),
                }));
            }
            _ => std::thread::sleep(Duration::from_millis(500)),
        }
    }
}

/// What one call to the local API came to.
enum Called {
    /// Its answer's body.
    Answer(String),
    /// No API token in the state folder (yet).
    NoToken,
    /// Nothing listens (yet).
    NoListener,
}

/// The longest one call to the local API may take.
const CALL_WAIT: Duration = Duration::from_secs(60);

/// One call to the local API.
fn call(
    t: &Target,
    method: &str,
    path: &str,
    content_type: &str,
    body: &str,
) -> io::Result<Called> {
    let token_path = t.state.join("api.token");
    let token = match std::fs::read_to_string(&token_path) {
        Ok(tk) if !tk.trim().is_empty() => tk.trim().to_owned(),
        Ok(_) => return Ok(Called::NoToken),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Called::NoToken),
        Err(e) => {
            return Err(io::Error::new(
                e.kind(),
                format!("{}: {e} (as root / administrator)", token_path.display()),
            ));
        }
    };
    let Ok(s) = std::net::TcpStream::connect_timeout(&t.listen, Duration::from_secs(1)) else {
        return Ok(Called::NoListener);
    };
    // The port is the Node's, not another program's that took it while the service was
    // down: the token goes only to it. Windows: the service's own process listens there.
    #[cfg(windows)]
    if !service_listens(t)? {
        return Ok(Called::NoListener);
    }
    // Linux: its state folder's user listens there.
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(m), Some(uid)) = (std::fs::metadata(&t.state), listener_uid(t.listen.port()))
            && uid != m.uid()
            && uid != 0
        {
            return Err(io::Error::other(format!(
                "port {} is held by another program (user {uid}, not the owner of {}): it isn't {}; nothing sent. {OTHER_NODE}",
                t.listen.port(),
                t.state.display(),
                t.which(),
            )));
        }
    }
    // (The probe above found the Node there; the call is the shared HTTP client's.)
    drop(s);
    let url = format!("http://{}{path}", t.listen);
    let headers = [
        ("Authorization".to_owned(), format!("Bearer {token}")),
        ("Content-Type".to_owned(), content_type.to_owned()),
    ];
    let (status, answer) = idn_web::httpc::request(
        method,
        &url,
        &headers,
        Some(body.as_bytes()),
        false,
        CALL_WAIT,
    )?;
    let body = String::from_utf8_lossy(&answer);
    // The token refused: another Node (another state folder's) listens there.
    if status == 401 {
        return Err(io::Error::other(format!(
            "the program on {} refused the API token from {}: it isn't {}; nothing done. {OTHER_NODE}",
            t.listen,
            token_path.display(),
            t.which(),
        )));
    }
    if !(200..300).contains(&status) {
        // The API's errors are `{"ok": false, "error": …}`: the sentence, else the body
        // as it came.
        let why = serde_json::from_str::<serde_json::Value>(&body)
            .ok()
            .and_then(|v| v["error"].as_str().map(str::to_owned))
            .unwrap_or_else(|| body.trim().to_owned());
        return Err(io::Error::other(why));
    }
    Ok(Called::Answer(body.trim().to_owned()))
}

/// The Windows service's name.
#[cfg(windows)]
const SERVICE: &str = "idn-node";

/// The process listening on `listen` is the IDN Node service's (its process id as the
/// service manager has it): `true`; nothing listens (any more): `false`; another
/// program: an error, and nothing is sent to it.
#[cfg(windows)]
fn service_listens(t: &Target) -> io::Result<bool> {
    use windows_service::service::ServiceAccess;
    use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
    let listen = t.listen;
    let holder = idn_node::link::peer::listener_pid(listen).map_err(|e| {
        io::Error::other(format!(
            "which program holds port {} couldn't be checked ({e}): nothing sent",
            listen.port()
        ))
    })?;
    let service_pid = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .and_then(|m| m.open_service(SERVICE, ServiceAccess::QUERY_STATUS))
        .and_then(|s| s.query_status())
        .ok()
        .and_then(|st| st.process_id);
    match (holder, service_pid) {
        (Some(h), Some(s)) if h == s => Ok(true),
        (Some(h), _) => Err(io::Error::other(format!(
            "port {} is held by another program (process {h}), not the IDN Node service: nothing sent{}",
            listen.port(),
            if t.system {
                String::new()
            } else {
                format!(
                    " (on Windows these commands reach the IDN Node service only: {} can't be reached this way)",
                    t.which()
                )
            }
        ))),
        // (Connected, then gone: tried again.)
        (None, _) => Ok(false),
    }
}

/// The user of the socket listening on TCP `port` on this machine (Linux, from
/// /proc/net/tcp and tcp6).
#[cfg(target_os = "linux")]
fn listener_uid(port: u16) -> Option<u32> {
    let want = format!("{port:04X}");
    ["/proc/net/tcp", "/proc/net/tcp6"].iter().find_map(|f| {
        let text = std::fs::read_to_string(f).ok()?;
        text.lines().skip(1).find_map(|l| {
            let c: Vec<&str> = l.split_whitespace().collect();
            let local_port = c.get(1)?.rsplit(':').next()?;
            // 0A: listening.
            (local_port == want && *c.get(3)? == "0A")
                .then(|| c.get(7)?.parse().ok())
                .flatten()
        })
    })
}

/// Run as root over a state folder that is another user's (the service's own,
/// `idn-node`): as that user from here on. As root, links that user had put in its folder
/// would be followed (its token file pointing at /etc/shadow read and sent to the port, a
/// new token written through a link over any file).
#[cfg(target_os = "linux")]
fn as_state_owner(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: geteuid has no arguments and can't fail.
    if unsafe { libc::geteuid() } != 0 {
        return Ok(());
    }
    let Ok(m) = std::fs::symlink_metadata(dir) else {
        return Ok(());
    };
    if m.uid() == 0 {
        return Ok(());
    }
    if !m.is_dir() {
        return Err(io::Error::other(format!(
            "{} isn't a folder",
            dir.display()
        )));
    }
    // SAFETY: plain calls with no pointers but setgroups' (0 groups, null allowed); glibc
    // applies them to every thread of the process.
    let ok = unsafe {
        libc::setgroups(0, std::ptr::null()) == 0
            && libc::setgid(m.gid()) == 0
            && libc::setuid(m.uid()) == 0
    };
    if ok {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "couldn't take the state folder's user: {}",
            io::Error::last_os_error()
        )))
    }
}

#[cfg(not(target_os = "linux"))]
fn as_state_owner(_: &Path) -> io::Result<()> {
    Ok(())
}
