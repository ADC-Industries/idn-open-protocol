//! Discovery Server client tool (spec chapter 8).
//!
//! Options: `idn dsctl --help`.

use idn_open_protocol::discovery::ds::{self, Role, Session, SourceChange, SourceWatcher, Subject};
use idn_open_protocol::xml::Element;
use std::time::{Duration, Instant};

pub fn main() -> std::io::Result<()> {
    idn_open_protocol::log::set_logger(idn_open_protocol::log::print_logger);
    let mut args = idn_open_protocol::cli::Args::new(
        "usage: idn dsctl --server HOST[:PORT] (sources | watch-sources | receivers | connect RECEIVER_ID SOURCE\n\
         \x20                                    | monitor RECEIVER_ID | status | properties) [--seconds N]\n\
         status: a live table of every advertising source and receiver, refreshed each second\n\
         properties: every property each one reports (the x-idn-… counters), after N s",
    );
    let (mut server, mut secs, mut pos) = (None::<String>, 10u64, Vec::new());
    while let Some(a) = args.next() {
        match a.as_str() {
            "--server" => server = Some(args.value("--server")),
            "--seconds" => secs = args.value("--seconds"),
            "-h" | "--help" => args.help(),
            s if !s.starts_with('-') => pos.push(s.to_owned()),
            s => args.fail(&format!("unexpected argument: {s}")),
        }
    }
    let Some(server) = server else {
        args.fail("--server is required")
    };
    let addr = ds::server_addr(&server)?;
    let t = Duration::from_secs(5);
    let show = |s: &idn_open_protocol::discovery::Source| {
        format!(
            "{:<40} {:<22} groups={}",
            s.name,
            s.socket_addr().map_or("?".into(), |a| a.to_string()),
            s.groups.join(",")
        )
    };
    let words: Vec<&str> = pos.iter().map(String::as_str).collect();
    match words.as_slice() {
        ["sources"] => {
            for s in ds::query_sources(addr, t)? {
                println!("{}", show(&s));
            }
        }
        ["watch-sources"] => {
            let mut w = SourceWatcher::connect(addr)?;
            w.set_timeout(Some(Duration::from_millis(500)))?;
            let end = idn_open_protocol::cli::deadline(secs);
            while Instant::now() < end {
                match w.next_change() {
                    Ok(Some(SourceChange::All(v))) => {
                        v.iter().for_each(|s| println!("  {}", show(s)))
                    }
                    Ok(Some(SourceChange::Added(s))) => println!("+ {}", show(&s)),
                    Ok(Some(SourceChange::Removed(s))) => println!("- {}", show(&s)),
                    Ok(None) => break,
                    Err(_) => {}
                }
            }
        }
        ["status"] => {
            // Site-wide monitoring (§E.5.1): every device advertising on the server.
            let m = idn_open_protocol::discovery::Monitor::start(&server)?;
            let started = Instant::now();
            let end = idn_open_protocol::cli::deadline(secs);
            while Instant::now() < end {
                std::thread::sleep(Duration::from_secs(1));
                println!(
                    "\n{} ({})",
                    started.elapsed().as_secs(),
                    if m.server_reachable() {
                        "server reachable"
                    } else {
                        "SERVER UNREACHABLE, last known state"
                    }
                );
                for d in m.devices() {
                    let or = |v: Option<String>| v.unwrap_or_else(|| "-".into());
                    let what = match d.kind {
                        idn_open_protocol::discovery::DeviceKind::Source => format!(
                            "{} receiver(s)",
                            d.get("connected-receivers").unwrap_or("?")
                        ),
                        idn_open_protocol::discovery::DeviceKind::Receiver => {
                            format!("<- {}", d.receiving_from().unwrap_or("(nothing)"))
                        }
                    };
                    println!(
                        "  {:<8} {:<34} {:<28} {:>6} fps  dropped {:>5}  rtt {:>6}  enc {:<5}  {}",
                        format!("{:?}", d.kind),
                        d.name,
                        what,
                        or(d.fps().map(|f| format!("{f:.1}"))),
                        or(d.frames_dropped().map(|n| n.to_string())),
                        or(d.rtt_ms().map(|r| format!("{r:.1}"))),
                        or(d.encrypted().map(|e| e.to_string())),
                        if d.is_idn() { "IDN" } else { "NDI" }
                    );
                }
            }
        }
        ["properties"] => {
            // Every reported property of every device, once they have been heard for the
            // time asked (a source reports its counters every few seconds).
            let m = idn_open_protocol::discovery::Monitor::start(&server)?;
            std::thread::sleep(Duration::from_secs(secs.max(1)));
            for d in m.devices() {
                println!("{:?} {}", d.kind, d.name);
                for (k, v) in &d.properties {
                    println!("  {k} = {v}");
                }
            }
        }
        ["receivers"] => {
            let mut l = Session::connect(addr, Subject::Receiver, Role::Listener, t)?;
            l.send(&Element::new("query_receivers"))?;
            l.set_timeout(Some(t))?;
            for m in l.recv()?.unwrap_or_default() {
                for r in m.children_named("receiver") {
                    println!(
                        "{}  {:<36} type={} address={} input={}",
                        r.child_text("receiver_id"),
                        r.child_text("name"),
                        r.child_text("type"),
                        r.child_text("address"),
                        r.child_text("input_name")
                    );
                }
            }
        }
        ["connect", rid, src] => {
            let mut l = Session::connect(addr, Subject::Receiver, Role::Listener, t)?;
            l.send(&ds::connect_command(rid, src))?;
            std::thread::sleep(Duration::from_millis(300));
            println!("sent connect \"{src}\" to {rid}");
        }
        ["monitor", rid] => {
            let mut l = Session::connect(addr, Subject::Receiver, Role::Listener, t)?;
            let mut caps = Element::new("monitor_capabilities");
            for (n, _) in ds::RECEIVER_PROPERTIES {
                caps.children
                    .push(Element::new("property").with_attr("name", n));
            }
            l.send(
                &Element::new("monitor_request")
                    .with_attr("unsubscribe", "false")
                    .with_child(Element::new("receiver_id").with_text(rid))
                    .with_child(Element::new("listener_id"))
                    .with_child(caps),
            )?;
            l.set_timeout(Some(Duration::from_millis(500)))?;
            let end = idn_open_protocol::cli::deadline(secs);
            while Instant::now() < end {
                let msgs = match l.recv() {
                    Ok(Some(msgs)) => msgs,
                    // The server went away: say so, instead of spinning (R1-129).
                    Ok(None) => {
                        eprintln!("the Discovery Server closed the connection");
                        break;
                    }
                    Err(e) if idn_open_protocol::transport::is_poll_timeout(&e) => continue,
                    Err(e) => {
                        eprintln!("{e}");
                        break;
                    }
                };
                {
                    for m in msgs {
                        for r in m
                            .child("listener")
                            .into_iter()
                            .flat_map(|x| x.children_named("receiver"))
                        {
                            for p in r.children_named("property") {
                                println!(
                                    "{} = {}",
                                    p.attr("name").unwrap_or("?"),
                                    p.attr("value").unwrap_or("")
                                );
                            }
                        }
                    }
                }
            }
        }
        _ => args.fail("unknown command"),
    }
    Ok(())
}
