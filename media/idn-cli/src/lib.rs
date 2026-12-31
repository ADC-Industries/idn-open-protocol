//! `idn`: the IDN tools as one command (spec/extensions/idn-roadmap.md R.17):
//! `idn send …`, `idn recv …`, `idn mixer …`. Most run inside this program (one copy of
//! the library instead of one in each); the Node, idn-session, and the tools that need
//! FFmpeg are programs of their own next to it, which `idn` starts.

mod asio;
mod channel;
mod doctor;
mod dsctl;
mod find;
mod iem;
mod ptz;
mod publish;
mod recv;
mod router;
mod send;
mod session;
mod trusted_devices;

use idn_audio::program as audio;
use idn_captions::program as captions;
use idn_data::program as data;
use idn_mixer::program as mixer;
use idn_omt::program as omt;
use idn_site_manager::discovery_server;
use std::process::ExitCode;

/// A tool inside this program.
type Main = fn() -> std::io::Result<()>;

fn unit(f: fn()) -> std::io::Result<()> {
    f();
    Ok(())
}

/// The tools in this program: name, what it does, its `main`.
const INSIDE: &[(&str, &str, Main)] = &[
    ("send", "send video and sound as an IDN source", send::main),
    (
        "recv",
        "receive a source: show it, save it, measure it",
        recv::main,
    ),
    ("find", "list the sources on the network", || {
        unit(find::main)
    }),
    ("publish", "announce a source by hand", publish::main),
    (
        "channel",
        "the control and file channel between devices (lab tool)",
        channel::main,
    ),
    ("doctor", "check this machine and network for IDN", || {
        unit(doctor::main)
    }),
    (
        "discovery-server",
        "a Discovery Server for networks without mDNS",
        discovery_server::main,
    ),
    ("dsctl", "ask a Discovery Server what it knows", dsctl::main),
    ("ptz", "move a PTZ camera", ptz::main),
    (
        "trusted-devices",
        "the devices each program encrypted with: list them, forget them",
        trusted_devices::main,
    ),
    (
        "iem",
        "a desk's IEM mix on this sound card, as a phone takes it (idn iem listen)",
        iem::main,
    ),
    (
        "router",
        "routers: one name whose receivers follow the source it is switched to",
        router::main,
    ),
    (
        "audio",
        "sound cards: a card as a source, a source on a card",
        || unit(audio::main),
    ),
    (
        "asio",
        "ASIO drivers: list them; IDN's for cwASIO hosts, one or more instances (Linux)",
        asio::main,
    ),
    (
        "mixer",
        "the mixing desk (its API on port 29214; no UI of its own)",
        || unit(mixer::main),
    ),
    (
        "data",
        "IDN Data: data feeds as text-only sources (its API on port 29212; no UI of its own)",
        || unit(data::main),
    ),
    (
        "omt",
        "Open Media Transport: OMT sources as IDN sources and back",
        || unit(omt::main),
    ),
    (
        "captions",
        "live captions on this machine from a sound source (whisper.cpp)",
        || unit(captions::main),
    ),
];

/// Tools that are programs of their own: name, what it does, the program, arguments
/// put before the user's.
const OUTSIDE: &[(&str, &str, &str, &[&str])] = &[
    (
        "session",
        "the IDN Node's side in this desktop session, no window (runs idn-session)",
        "idn-session",
        &[],
    ),
    (
        "node",
        "this machine's IDN Node: status, pairing code, routes, settings",
        "idn-node",
        &[],
    ),
    (
        "route",
        "route a transmitter's channels to a receiver (idn node route)",
        "idn-node",
        &["route"],
    ),
    (
        "routes",
        "the routes on this machine (idn node routes)",
        "idn-node",
        &["routes"],
    ),
    (
        "switcher",
        "the video switcher (its API on port 29210; no UI of its own; needs FFmpeg)",
        "idn-switcher",
        &[],
    ),
    (
        "display",
        "a source full screen on a display: a projector, a confidence monitor",
        "idn-display",
        &[],
    ),
    (
        "codec",
        "H.264/HEVC sources and files through FFmpeg",
        "idn-codec",
        &[],
    ),
    (
        "capture",
        "a screen or webcam as an IDN source (through FFmpeg)",
        "idn-codec",
        &["capture"],
    ),
    (
        "view",
        "the sources for browsers to watch (WebRTC: WHEP on port 29218; the page comes from a control app)",
        "idn-codec",
        &["view"],
    ),
    (
        "listen",
        "channels to listen to on phones (WHEP on port 29216; the page comes from a control app)",
        "idn-codec",
        &["listen"],
    ),
    (
        "ingest",
        "an SRT/RIST/RTSP/RTMP stream as an IDN source (through FFmpeg)",
        "idn-codec",
        &["ingest"],
    ),
    (
        "link",
        "link this site with another location over the internet (through FFmpeg)",
        "idn-codec",
        &["link"],
    ),
    // A program of its own (media/idn-aoip, IDN's own engine, MIT OR Apache-2.0): `idn`
    // only starts it, as it starts the others here.
    (
        "aoip",
        "this machine as a device on a network of Dante-compatible equipment (unofficial)",
        "idn-aoip",
        &[],
    ),
];

fn usage() -> String {
    let mut s =
        String::from("usage: idn COMMAND [ARGUMENTS]   (idn COMMAND --help for its own)\n\n");
    for (name, what, _) in INSIDE {
        s += &format!("  {name:<17}{what}\n");
    }
    for (name, what, _, _) in OUTSIDE {
        s += &format!("  {name:<17}{what}\n");
    }
    s
}

/// IDN's program `name` as it is started: in its programs folder (next to this one), or
/// through the host program that carries the helpers
/// ([`idn_common::paths::set_helper_program`]).
fn sibling(name: &str) -> idn_common::paths::Helper {
    let mut h = idn_common::paths::helper(name);
    if h.before.is_empty() {
        let file = idn_common::paths::exe_name(name);
        h.program = idn_common::paths::programs_dir()
            .map_or_else(|| file.clone().into(), |d| d.join(&file));
    }
    h
}

/// This program started again: itself, or the host program with `idn` as the helper.
fn myself() -> std::process::Command {
    let h = idn_common::paths::helper("idn");
    if h.before.is_empty() {
        std::process::Command::new(std::env::current_exe().unwrap_or_else(|_| "idn".into()))
    } else {
        h.command()
    }
}

/// A program's exit code as this one's: one that doesn't fit (a crash on Windows,
/// 0xC0000005, is negative) is a failure, not clamped to 0 (success).
fn exit_code(code: Option<i32>) -> ExitCode {
    ExitCode::from(exit_status(code))
}

/// [`exit_code`] as the number.
fn exit_status(code: Option<i32>) -> u8 {
    code.and_then(|c| u8::try_from(c).ok()).unwrap_or(1)
}

/// Runs another program with these arguments, as this process where the system can.
fn run_outside(program: &str, before: &[&str], skip: usize) -> ExitCode {
    let helper = sibling(program);
    let path = helper.program.clone();
    let mut cmd = helper.command();
    cmd.args(before).args(std::env::args_os().skip(skip));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let e = cmd.exec();
        if e.kind() == std::io::ErrorKind::NotFound {
            // Not installed: said as that, and with the status the Node's supervisor
            // takes as "can't run here" (5: not started again and again; it was the raw
            // "No such file or directory" every few seconds).
            eprintln!(
                "idn: {program} isn't installed on this computer ({} is missing){}",
                path.display(),
                if program == "idn-aoip" {
                    ": install IDN again (idn-aoip is one of its programs)"
                } else {
                    ""
                }
            );
            return ExitCode::from(5);
        }
        eprintln!("idn: {}: {e}", path.display());
        ExitCode::from(127)
    }
    // Windows: the program in a job of this process's, so it ends with it (one the
    // supervisor had to kill left the program it ran, idn-aoip.exe among them, holding its
    // ports, and the new one failed).
    #[cfg(windows)]
    let status = cmd.spawn().and_then(|mut c| {
        idn_common::supervisor::in_job(&c);
        // The Node's supervisor asks `idn.exe` to stop: the program it runs is the one to
        // hear it, and this one ends after it.
        idn_common::ask_stop::pass_on(c.id());
        // Ctrl+C reaches the program too (one console): it stops itself and finishes
        // (`idn codec record`/`convert` remove their partial file); this launcher ending
        // first would end it at once, through the job.
        idn_common::win::ignore_ctrl_c();
        c.wait()
    });
    #[cfg(not(any(unix, windows)))]
    let status = cmd.status();
    #[cfg(not(unix))]
    match status {
        Ok(s) => exit_code(s.code()),
        // As on Linux: the status the Node's supervisor takes as "can't run here".
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            eprintln!(
                "idn: {program} isn't installed on this computer ({} is missing)",
                path.display()
            );
            ExitCode::from(5)
        }
        Err(e) => {
            eprintln!("idn: {}: {e}", path.display());
            ExitCode::from(127)
        }
    }
}

/// The `idn` program: [`main_at`] for a program of its own (`idn COMMAND …`).
pub fn main() -> ExitCode {
    main_at(1)
}

/// The whole `idn` program, for a host program that carries it in its own executable
/// and is started with `idn` as the helper's name
/// ([`idn_common::paths::set_helper_program`]): `before` is how many of this process's
/// arguments come before `idn`'s own (the program itself counted: 1 for `idn COMMAND
/// …`, 3 for `host --flag idn COMMAND …`). The tools read the process's arguments from
/// there on. To be run in a process of its own; it may end the process itself.
pub fn main_at(before: usize) -> ExitCode {
    // Freed memory given back to the system, not held by glibc (idn_common::memory).
    let _ = idn_common::memory::tune();
    // Started as a captions engine's worker (`--idn-captions-worker`): whisper's passes at
    // low priority, then exits. First, before any thread starts (idn_captions::worker).
    idn_captions::worker::serve_if_asked();
    let (command, skip) = match std::env::args().nth(before) {
        Some(c) => (c, before + 1),
        None => {
            eprintln!("{}", usage());
            return ExitCode::from(2);
        }
    };
    match command.as_str() {
        "help" | "--help" | "-h" => {
            // `idn help send`: that command's own.
            // (Not when that is itself a help: `idn --help --help` ran itself for ever, a
            // chain of processes until the machine ran out.)
            if let Some(c) = std::env::args()
                .nth(skip)
                .filter(|c| !matches!(c.as_str(), "help" | "--help" | "-h"))
            {
                let s = myself().args([c.as_str(), "--help"]).status();
                return exit_code(s.ok().and_then(|s| s.code()));
            }
            println!("{}", usage());
            return ExitCode::SUCCESS;
        }
        "--version" | "version" => {
            println!(
                "idn {} - {}",
                idn_open_protocol::VERSION,
                idn_open_protocol::build_line()
            );
            return ExitCode::SUCCESS;
        }
        _ => {}
    }
    if let Some((name, _, main)) = INSIDE.iter().find(|t| t.0 == command) {
        idn_open_protocol::cli::set_tool(&format!("idn {name}"), skip);
        return match main() {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("Error: {e:?}");
                ExitCode::FAILURE
            }
        };
    }
    // `idn session --autostart` and the like are `idn`'s own; the rest is idn-session's.
    if command == "session"
        && let Some(code) = session::own_option(skip)
    {
        return code;
    }
    if let Some((_, _, program, before)) = OUTSIDE.iter().find(|t| t.0 == command) {
        return run_outside(program, before, skip);
    }
    eprintln!("idn: no command {command:?}\n\n{}", usage());
    ExitCode::from(2)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A code that doesn't fit this program's own (a crash on Windows), or none (ended by a
    /// signal), is a failure, never success; one that fits is passed on.
    #[test]
    fn a_code_that_doesnt_fit_is_a_failure() {
        for (code, want) in [
            (Some(0), 0),
            (Some(5), 5),
            (Some(255), 255),
            (Some(256), 1),
            (Some(-1_073_741_819), 1),
            (None, 1),
        ] {
            assert_eq!(exit_status(code), want, "{code:?}");
        }
    }

    /// The source of each tool inside this program, where its usage text is.
    const SOURCES: &[(&str, &str)] = &[
        ("send", include_str!("send.rs")),
        ("recv", include_str!("recv.rs")),
        ("find", include_str!("find.rs")),
        ("publish", include_str!("publish.rs")),
        ("channel", include_str!("channel.rs")),
        ("doctor", include_str!("doctor.rs")),
        ("dsctl", include_str!("dsctl.rs")),
        ("ptz", include_str!("ptz.rs")),
        ("iem", include_str!("iem.rs")),
        ("trusted-devices", include_str!("trusted_devices.rs")),
        ("router", include_str!("router.rs")),
        ("audio", include_str!("../../idn-audio/src/program.rs")),
        ("asio", include_str!("asio.rs")),
        ("mixer", include_str!("../../idn-mixer/src/program.rs")),
        ("data", include_str!("../../idn-data/src/program.rs")),
        ("omt", include_str!("../../../core/idn-omt/src/program.rs")),
        (
            "captions",
            include_str!("../../idn-captions/src/program.rs"),
        ),
    ];

    /// A line's text after its indent, a `//!` and `\x20` escapes.
    fn text(line: &str) -> &str {
        let mut t = line.trim_start();
        t = t.strip_prefix("//!").unwrap_or(t).trim_start();
        while let Some(rest) = t.strip_prefix("\\x20") {
            t = rest.trim_start();
        }
        t
    }

    /// The tools inside this program have no program of their own (README: the old
    /// program names are gone): their usage says `idn NAME`, never `idn-NAME`.
    #[test]
    fn usage_names_the_idn_command_not_an_old_program() {
        for (tool, _, _) in INSIDE {
            // (discovery-server's usage is in idn-site-manager, checked there.)
            if *tool == "discovery-server" {
                continue;
            }
            let Some((_, src)) = SOURCES.iter().find(|(n, _)| n == tool) else {
                panic!("idn {tool}: its source isn't in SOURCES");
            };
            assert!(
                src.contains(&format!("usage: idn {tool}")),
                "idn {tool}: no \"usage: idn {tool}\""
            );
        }
        for (file_tool, src) in SOURCES {
            for (tool, _, _) in INSIDE {
                let old = format!("idn-{tool}");
                for line in src.lines() {
                    let t = text(line);
                    let t = t.strip_prefix("usage: ").unwrap_or(t);
                    assert!(
                        !(t.starts_with(&format!("{old} ")) || t == old),
                        "{file_tool}'s source names {old}: {line}"
                    );
                }
            }
        }
    }
}
