//! Setup checker for IDN / NDI-Compatible networks: run it on any machine on the AV
//! network and it explains, in plain language, what it finds and what to fix. The checks
//! are the library's ([`idn_doctor`]); this prints them, or the report as
//! JSON (`--json`).
//!
//! Options: `idn doctor --help`.

use idn_doctor::{self as doctor, Group, Options, Progress, Status};
use std::sync::Arc;
use std::time::Duration;

/// Whether `url`'s host is this machine's loopback (`localhost`, `127.x`, `::1`). Never for
/// an address with a user in it (`localhost:x@other.example`: its host comes after the `@`).
fn loopback(url: &str) -> bool {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let authority = rest.split(['/', '?']).next().unwrap_or("");
    if authority.contains('@') {
        return false;
    }
    let host = match authority.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or(""),
        None => authority.rsplit_once(':').map_or(authority, |(h, _)| h),
    };
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

pub fn main() {
    let mut args = idn_open_protocol::cli::Args::new(
        "usage: idn doctor [--seconds N] [--iface IPV4] [--server HOST[:PORT]] [--no-node] [--test \"HOST (source)\"]... [--test-all]\n\
         \x20                 [--only GROUP[,GROUP…]] [--json]\n\
         \x20                 [--passphrase TEXT|-|@FILE | env IDN_PASSPHRASE] (test encrypted media too)\n\
         \x20                 [--site-manager URL [--insecure]] (the off-site checks; its API key in env IDN_API_KEY)\n\
         groups: network, node, clock, firewall, shared_network, discovery, off_site, media",
    );
    let mut secure_args = idn_open_protocol::cli::SecureArgs::default();
    let mut opts = Options::default();
    let mut json = false;
    let mut site_manager: Option<String> = None;
    let mut insecure = false;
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
            "--site-manager" => site_manager = Some(args.value("--site-manager")),
            "--insecure" => insecure = true,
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
    // The off-site checks read the Site Manager's status from its API, with its key.
    if let Some(url) = site_manager {
        let Some(key) = idn_common::switches::value("IDN_API_KEY").filter(|k| !k.trim().is_empty())
        else {
            args.fail("--site-manager needs the Site Manager's API key in IDN_API_KEY");
        };
        // (Its certificate is the site's own: not checked on loopback, where nothing sits
        // between, or when asked.)
        let insecure = insecure || loopback(&url);
        opts.site = Some(doctor::SiteSource::Api {
            url,
            key: key.trim().to_owned(),
            insecure,
        });
    } else if insecure {
        args.fail("--insecure is for --site-manager");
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
    // (secure/2); it used to accept the flag and silently test unencrypted.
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
    idn_common::log::exit(if report.problems() > 0 { 1 } else { 0 });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only this machine's own Site Manager is asked with its certificate unchecked (its
    /// API key goes with the ask).
    #[test]
    fn only_this_machine_goes_unchecked() {
        for url in [
            "https://localhost",
            "https://LOCALHOST:1/",
            "https://127.0.0.1:29200/api",
            "https://127.0.0.2/",
            "https://[::1]:1/",
        ] {
            assert!(loopback(url), "{url}");
        }
        for url in [
            "https://localhost.example/",
            "https://localhost:x@other.example/",
            "https://127.0.0.1@other.example/",
            "https://127.0.0.1.example/",
            "https://10.0.0.1/",
            "https://[2001:db8::1]:1/",
            "https://other.example/?localhost",
            "",
        ] {
            assert!(!loopback(url), "{url}");
        }
    }
}
