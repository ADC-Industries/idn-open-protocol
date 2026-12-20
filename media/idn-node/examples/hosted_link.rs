//! A program hosting an IDN Node with `Config::hosted` (idn-link.md §L.9.1): the link
//! runs, no local API, and the program uses the link in-process through
//! `Handle::link()`. For checking a hosted Node by hand and in the lab:
//!
//!   cargo run -p idn-node --example hosted_link -- STATE_DIR
//!
//! Then type, one per line:
//!   status                     the link's status (JSON)
//!   enrol IDNJ1-…              join a site with an enrolment token
//!   leave                      leave the link's site
//!   send TYPE TEXT             queue a message (TEXT as its payload)
//!   request TYPE TEXT          ask the application, wait up to 30 s, print the answer
//!   quit
//! Commands from the Site Manager are printed and answered at once: ok, their payload
//! back. The site clock is off unless `IDN_CLOCK` is set (no PTP ports taken). A new
//! state folder gets `auto_site = false`: it joins only by the token given.

use idn_node::host::{Config, Place, start};
use std::io::BufRead as _;
use std::time::Duration;

fn main() {
    // (An option isn't a state folder: `--help` made one named so.)
    let state = match std::env::args().nth(1) {
        Some(s) if !s.starts_with('-') => s,
        given => {
            eprintln!(
                "usage: hosted_link STATE_DIR\n  hosts an IDN Node with no local API; then type \
                 status | enrol TOKEN | leave | send TYPE TEXT | request TYPE TEXT | quit"
            );
            std::process::exit(if matches!(given.as_deref(), Some("-h" | "--help")) {
                0
            } else {
                2
            });
        }
    };
    if std::env::var_os("IDN_CLOCK").is_none() {
        // SAFETY: before any other thread of this program starts.
        unsafe { std::env::set_var("IDN_CLOCK", "off") };
    }
    let state = std::path::PathBuf::from(state);
    // Joined by the token given, never by finding a site on the network (a new Node's
    // `auto_site`): a check by hand mustn't ask a site nearby to take it.
    let settings = state.join("node.toml");
    if !settings.exists() {
        let _ = std::fs::create_dir_all(&state);
        let _ = std::fs::write(&settings, "auto_site = false\n");
    }
    // (A socket's path is short: in the runtime folder, not the state folder.)
    #[cfg(unix)]
    let endpoint = format!(
        "{}/idn-hosted-link-{}.sock",
        std::env::var("XDG_RUNTIME_DIR")
            .ok()
            .filter(|d| !d.is_empty())
            .unwrap_or_else(|| "/tmp".into()),
        std::process::id()
    );
    #[cfg(windows)]
    let endpoint = format!(r"\\.\pipe\idn-hosted-link-{}", std::process::id());
    let node = match start(Config::hosted(Place {
        state,
        endpoint,
        system: false,
    })) {
        Ok(n) => n,
        Err(e) => {
            eprintln!("the Node didn't start: {e}");
            std::process::exit(1);
        }
    };
    let link = node
        .link()
        .expect("the hosted preset runs the link")
        .clone();
    println!("hosted Node up, no local API; type `status`");
    // The Site Manager's commands, answered with their own payload.
    let commands = link.clone();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime");
        loop {
            match rt.block_on(commands.next_command(Duration::from_secs(5))) {
                Ok(Some(c)) => {
                    println!(
                        "command {} {}: {}",
                        c.id,
                        c.kind,
                        String::from_utf8_lossy(&c.payload)
                    );
                    let p = c.payload.clone();
                    c.answer(true, p);
                }
                Ok(None) => {}
                // Not started yet: tried again; ended: stop.
                Err(e) if e.kind() == std::io::ErrorKind::NotConnected => {
                    std::thread::sleep(Duration::from_secs(1))
                }
                Err(e) => {
                    println!("commands: {e}");
                    return;
                }
            }
        }
    });
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        let mut w = line.splitn(3, ' ');
        let (cmd, a, b) = (w.next().unwrap_or(""), w.next(), w.next());
        let out = match (cmd, a, b) {
            ("status", _, _) => link
                .status()
                .map(|s| serde_json::to_string(&s).unwrap_or_default()),
            ("enrol", Some(t), _) => link
                .enrol(t)
                .map(|s| serde_json::to_string(&s).unwrap_or_default()),
            ("leave", _, _) => link.leave().map(|()| "left".into()),
            ("send", Some(kind), text) => link
                .send_message(kind, text.unwrap_or("").as_bytes().to_vec())
                .map(|id| format!("queued {id}")),
            ("request", Some(kind), text) => link
                .request(
                    kind,
                    text.unwrap_or("").as_bytes().to_vec(),
                    Duration::from_secs(30),
                )
                .map(|(ok, p)| format!("ok={ok} {}", String::from_utf8_lossy(&p))),
            ("quit", _, _) => break,
            ("", _, _) => continue,
            _ => Ok(
                "status | enrol TOKEN | leave | send TYPE TEXT | request TYPE TEXT | quit".into(),
            ),
        };
        match out {
            Ok(s) => println!("{s}"),
            Err(e) => println!("error: {e}"),
        }
    }
    let _ = node.stop();
}
