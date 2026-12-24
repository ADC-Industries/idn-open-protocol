//! One program that carries IDN's helpers in its own executable (docs/HOSTING.md section
//! 6, "Helpers in your own executable") and runs an IDN Node in its own process. For
//! checking by hand and in the lab that every helper starts as this program:
//!
//!   cargo run -p idn-cli --example helper_host -- STATE_DIR [--panel PORT] [--api ADDR]
//!
//! Started as `helper_host --idn-helper NAME ARGS…` it is helper NAME (`idn`,
//! `idn-node`, `idn-plugin-host`, `idn-session`, `idn-switcher`, `idn-display`,
//! `idn-aoip`) and nothing else: `helper_host --idn-helper idn-node …` is the whole
//! `idn-node` program (its service, its commands, the SQL module's worker). Otherwise it
//! runs the Node with its panel on, and every helper the Node or its helpers start is this
//! program again with `--idn-helper NAME` before the helper's own arguments (`ps -eo
//! pid,ppid,args` shows them so). `idn-codec` stays a program of its own, found beside
//! this one.
//!
//! The Node listens on `IDN_NODE` when it is set, else on this user's endpoint. Then
//! type, one per line:
//!   status                     the site and the link (JSON)
//!   server ADDRESS             the site's address (its Discovery Server, HOST[:PORT])
//!   join CODE                  join that site with a join code
//!   enrol IDNJ1-…              join a site over the link with an enrolment token
//!   quit
//! With its input closed it runs until stopped (Ctrl+C, SIGTERM). The site clock is off
//! unless `IDN_CLOCK` is set (no PTP ports taken). A new state folder gets `auto_site =
//! false`: it joins only the site it is told.

use idn_node::host::{Config, Handle, Place, already_running, start};
use std::io::BufRead as _;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};

/// What `--help` prints.
const USAGE: &str = "\
usage: helper_host STATE_DIR [--panel PORT] [--api ADDR]
       helper_host --idn-helper NAME [ARGS…]

  Runs an IDN Node in this process; every IDN helper it starts (idn, idn-node,
  idn-plugin-host, idn-session, idn-switcher, idn-display, idn-aoip) is this program
  again, as `helper_host --idn-helper NAME …`.

  STATE_DIR      the Node's state folder (made if missing)
  --panel PORT   the Node's panel on 127.0.0.1:PORT (default: a free port)
  --api ADDR     the local API for programs on ADDR (a loopback address such as
                 127.0.0.1:29208; default: none)
  IDN_NODE       the endpoint the Node listens on (default: this user's)
  IDN_CLOCK      set it (on) to run the site clock (default here: off)

  Then type: status | server ADDRESS | join CODE | enrol TOKEN | quit";

fn main() -> ExitCode {
    // The captions worker is this program too (started with its own first argument):
    // served here, before any thread is started; returns at once otherwise.
    idn_captions::worker::serve_if_asked();
    // First of all, also in a helper's process: the helpers this process starts are
    // this program too, even for a helper started by hand.
    if let Ok(me) = std::env::current_exe() {
        idn_common::paths::set_helper_program(me, vec!["--idn-helper".into()]);
    }
    // (Arguments that aren't UTF-8 are read lossily.)
    let mut args = std::env::args_os()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned());
    let first = args.next();
    match first.as_deref() {
        Some("--idn-helper") => helper(args),
        Some("-h" | "--help") => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        // (An option isn't a state folder.)
        Some(s) if !s.starts_with('-') => node(s.into(), args.collect()),
        _ => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
    }
}

/// Runs the helper named by the next argument with the rest, in this process (one started
/// for it), and returns its exit code.
fn helper(mut args: impl Iterator<Item = String>) -> ExitCode {
    let name = args.next().unwrap_or_default();
    match name.as_str() {
        "idn-plugin-host" => idn_plugin_host::main_with(args),
        "idn-session" => idn_node::session_program::main_with(args),
        "idn-switcher" => idn_switcher::program::main_with(args),
        "idn-display" => idn_display::main_with(args),
        "idn-aoip" => idn_aoip::main_with(args),
        // `idn` and `idn-node` read the process's own arguments: three come before their
        // own (this program, `--idn-helper` and the name).
        "idn" => idn_cli::main_at(3),
        "idn-node" => idn_node::program::main_at(3),
        _ => {
            eprintln!("helper_host: no helper named {name:?}");
            ExitCode::from(2)
        }
    }
}

/// The Node's options after the state folder.
struct Options {
    panel: u16,
    api: Option<std::net::SocketAddr>,
}

fn options(rest: &[String]) -> Result<Options, String> {
    let mut o = Options {
        panel: 0,
        api: None,
    };
    let mut it = rest.iter();
    while let Some(a) = it.next() {
        let value = it.next().ok_or_else(|| format!("missing value for {a}"))?;
        match a.as_str() {
            "--panel" => o.panel = value.parse().map_err(|_| format!("not a port: {value}"))?,
            "--api" => {
                o.api = Some(
                    value
                        .parse()
                        .map_err(|_| format!("not an address with a port: {value}"))?,
                )
            }
            _ => return Err(format!("unknown option {a}")),
        }
    }
    Ok(o)
}

/// Runs the Node until `quit`, or until the process is stopped.
fn node(state: std::path::PathBuf, rest: Vec<String>) -> ExitCode {
    let o = match options(&rest) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("{e}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    // Where the Node listens: IDN_NODE when it is set, else this user's endpoint.
    let endpoint = std::env::var("IDN_NODE")
        .ok()
        .map(|e| e.trim().to_owned())
        .filter(|e| !e.is_empty() && !matches!(e.as_str(), "off" | "0" | "false" | "no"))
        .or_else(idn_open_protocol::node::user_endpoint);
    let Some(endpoint) = endpoint else {
        eprintln!("no endpoint for the Node: set IDN_NODE (a socket path) or XDG_RUNTIME_DIR");
        return ExitCode::from(2);
    };
    // SAFETY: before any other thread of this program starts.
    unsafe {
        if std::env::var_os("IDN_CLOCK").is_none() {
            std::env::set_var("IDN_CLOCK", "off");
        }
        // Programs started from this process find this Node.
        std::env::set_var("IDN_NODE", &endpoint);
    }
    // Joined only as told, never by finding a site on the network (a new Node's
    // `auto_site`): a check by hand mustn't ask a site nearby to take it.
    let settings = state.join("node.toml");
    if !settings.exists() {
        let _ = std::fs::create_dir_all(&state);
        let _ = std::fs::write(&settings, "auto_site = false\n");
    }
    // The library's lines in the Node's log (on stderr until it has started).
    idn_open_protocol::log::set_logger(idn_node::host::library_line);
    let cfg = Config {
        panel: true,
        panel_port: Some(o.panel),
        local_api: o.api,
        ..Config::hosted(Place {
            state: state.clone(),
            endpoint: endpoint.clone(),
            system: false,
        })
    };
    let node = match start(cfg) {
        Ok(n) => n,
        Err(e) if already_running(&e) => {
            eprintln!(
                "another IDN Node answers on {endpoint}: stop it, or set IDN_NODE to another path"
            );
            return ExitCode::FAILURE;
        }
        Err(e) => {
            eprintln!("the Node didn't start: {e}");
            return ExitCode::FAILURE;
        }
    };
    let me = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "helper_host".into());
    println!("Node up on {endpoint}, state {}", state.display());
    println!("panel: http://127.0.0.1:{}/", node.panel_port());
    println!("helpers start as: {me} --idn-helper NAME …");
    println!("the session helper (another terminal):");
    println!(
        "  IDN_NODE={endpoint} {me} --idn-helper idn-session --state {}{}",
        state.display(),
        o.api
            .map(|a| format!(" --node http://{a}"))
            .unwrap_or_default()
    );
    println!("services on (the panel, or the idn-node program in this one):");
    println!(
        "  IDN_NODE={endpoint} {me} --idn-helper idn-node set apps-mixer=on apps-switcher=on apps-display=on netaudio-on=true"
    );
    println!("type `status`");
    // Stopped properly on Ctrl+C or SIGTERM too: the Node stops its services first.
    let node: Arc<Mutex<Option<Handle>>> = Arc::new(Mutex::new(Some(node)));
    idn_open_protocol::shutdown::install();
    let _stop = {
        let node = node.clone();
        idn_open_protocol::shutdown::register(move || {
            if let Some(n) = node.lock().unwrap_or_else(|e| e.into_inner()).take() {
                let _ = n.stop();
            }
        })
    };
    let mut quit = false;
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        let mut w = line.split_whitespace();
        let (cmd, arg) = (w.next().unwrap_or(""), w.next());
        if cmd == "quit" {
            quit = true;
            break;
        }
        if cmd.is_empty() {
            continue;
        }
        let guard = node.lock().unwrap_or_else(|e| e.into_inner());
        let Some(n) = guard.as_ref() else { break };
        let out: Result<String, String> = match (cmd, arg) {
            ("status", _) => {
                let link = n.link().map(|l| {
                    l.status()
                        .map(|s| serde_json::to_value(&s).unwrap_or_default())
                });
                let link = match link {
                    Some(Ok(v)) => v,
                    Some(Err(e)) => serde_json::Value::String(e.to_string()),
                    None => serde_json::Value::Null,
                };
                Ok(serde_json::json!({ "site": n.site_status(), "link": link }).to_string())
            }
            ("server", Some(a)) => n
                .set_site(Some(a))
                .map(|()| "site address set: now `join CODE`".into())
                .map_err(|e| e.to_string()),
            ("join", Some(_)) => {
                // ("482 913" typed with its space is one code.)
                let code: String = line.split_whitespace().skip(1).collect();
                n.join_with_code(&code)
                    .map(|()| "code sent: see `status`".into())
                    .map_err(|e| e.to_string())
            }
            ("enrol", Some(t)) => match n.link() {
                Some(l) => l
                    .enrol(t)
                    .map(|s| serde_json::to_string(&s).unwrap_or_default())
                    .map_err(|e| e.to_string()),
                None => Err("this Node runs no link".into()),
            },
            _ => Ok("status | server ADDRESS | join CODE | enrol TOKEN | quit".into()),
        };
        match out {
            Ok(s) => println!("{s}"),
            Err(e) => println!("error: {e}"),
        }
    }
    // Input closed with no `quit` (started with no terminal): run until stopped (Ctrl+C
    // or SIGTERM stops the Node through the hook above, then ends the process).
    if !quit {
        loop {
            std::thread::park();
        }
    }
    if let Some(n) = node.lock().unwrap_or_else(|e| e.into_inner()).take() {
        let _ = n.stop();
    }
    ExitCode::SUCCESS
}
