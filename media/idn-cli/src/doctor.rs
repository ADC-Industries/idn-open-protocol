//! Setup checker for IDN / NDI-Compatible networks: run it on any machine on the AV
//! network and it explains, in plain language, what it finds and what to fix. The checks
//! are the library's ([`idn_open_protocol::doctor`]); this prints them, or the report as
//! JSON (`--json`).
//!
//! Options: `idn-doctor --help`.

use idn_open_protocol::doctor::{self, Group, Options, Progress, Status};
use std::sync::Arc;
use std::time::Duration;

pub fn main() {
    let mut args = idn_open_protocol::cli::Args::new(
        "usage: idn-doctor [--seconds N] [--iface IPV4] [--server HOST[:PORT]] [--no-node] [--test \"HOST (source)\"]... [--test-all]\n\
         \x20                 [--only GROUP[,GROUP…]] [--json]\n\
         \x20                 [--passphrase TEXT | env IDN_PASSPHRASE] (test encrypted media too)\n\
         groups: network, node, clock, firewall, shared_network, discovery, media",
    );
    let mut secure_args = idn_open_protocol::cli::SecureArgs::default();
    let mut opts = Options::default();
    let mut json = false;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--seconds" => {
                let s: u64 = args.value("--seconds");
                opts.discovery_time = Duration::from_secs(s);
                opts.media_time = Duration::from_secs(s);
            }
            "--iface" => opts.interface = Some(args.value("--iface")),
            "--server" => opts.discovery_server = Some(args.value("--server")),
            "--test" => opts.test.push(args.value::<String>("--test")),
            "--test-all" => opts.test_all = true,
            "--json" => json = true,
            "--only" => {
                let v: String = args.value("--only");
                let mut groups = Vec::new();
                for name in v.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    match serde_json::from_value::<Group>(serde_json::Value::String(name.into())) {
                        // Accepted and then run nothing ("All good."): say so instead.
                        Ok(Group::Gpu) => args.fail(
                            "the GPU checks are idn-ffmpeg's (idn_ffmpeg::doctor::add); this doctor can't run them",
                        ),
                        Ok(g) => groups.push(g),
                        Err(_) => args.fail(&format!("unknown group: {name}")),
                    }
                }
                if groups.is_empty() {
                    args.fail("--only needs at least one group");
                }
                opts.groups = Some(groups);
            }
            f if secure_args.take(f, &mut args) => {}
            "-h" | "--help" => args.help(),
            s => args.fail(&format!("unexpected argument: {s}")),
        }
    }
    // With --json, stdout is the report alone: log and status lines go to stderr.
    idn_open_protocol::log::set_logger(if json {
        idn_open_protocol::log::eprint_logger
    } else {
        idn_open_protocol::log::print_logger
    });
    secure_args.status_to_stderr = json;
    opts.use_node = !secure_args.no_node;
    // The Node, asked once: its Discovery Server is the one site trust enrols with and the
    // checks (discovery, the media tests) use, and its site identity encrypts the media
    // tests when no other encryption is given.
    let node = opts
        .use_node
        .then(|| idn_open_protocol::node::Node::probe(&opts.app_name).ok())
        .flatten()
        .map(Arc::new);
    if opts.use_node && node.is_none() {
        // Not there: the report says why; nothing else tries again.
        secure_args.no_node = true;
    }
    let server = opts.discovery_server.clone().or_else(|| {
        node.as_ref()
            .and_then(|n| n.enrollment().node_machine())
            .and_then(|m| m.discovery_server)
    });
    if !json
        && opts.discovery_server.is_none()
        && let Some(sv) = &server
    {
        println!("Using the IDN Node's Discovery Server, {sv} (--no-node: mDNS)");
    }
    opts.discovery_server = server.clone();
    opts.node = node.clone();
    secure_args.node = node;
    // With --trust-dir, the doctor enrols as a site-trust device and tests as one
    // (secure/2); it used to accept the flag and silently test unencrypted (R1-138).
    opts.secure = secure_args.config_with(
        &args,
        server.as_deref(),
        &opts.app_name,
        idn_open_protocol::trust::DeviceRole::Input,
    );

    let report = doctor::run_with(&opts, |p| {
        if json {
            return;
        }
        match p {
            Progress::Group { group, index, .. } => {
                if index > 0 {
                    println!();
                }
                println!("{}", group.title());
            }
            Progress::Check(c) => {
                let mark = match c.status {
                    Status::Ok => "✔",
                    Status::Skipped => "–",
                    Status::Warning => "⚠",
                    Status::Failed => "✖",
                };
                println!("  {mark} {}", c.explanation);
                if let Some(f) = &c.fix {
                    println!("    {f}");
                }
            }
        }
    });
    if json {
        match serde_json::to_string_pretty(&report) {
            Ok(s) => println!("{s}"),
            Err(e) => eprintln!("could not write the report: {e}"),
        }
    } else {
        println!();
        match (report.problems(), report.warnings()) {
            (0, 0) => println!("All good."),
            (0, w) => println!("No problems, {w} thing(s) worth checking."),
            (p, w) => println!("{p} problem(s), {w} warning(s)."),
        }
    }
    std::process::exit(if report.problems() > 0 { 1 } else { 0 });
}
