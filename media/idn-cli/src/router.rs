//! `idn router`: routers (N7, idn-node.md §N.29), sources with no media of their own
//! whose receivers are sent to the source each names and follow it when it is switched,
//! without reconnecting themselves (routing sources, §1.8). Routers set by hand, switched
//! from standard input; the IDN Node runs its own `routers` setting itself
//! ([`RouterSet`]), with no program of its own.

use idn_open_protocol::api::{Publisher, PublisherConfig, RouterSet};
use idn_open_protocol::node::Node;
use idn_open_protocol::node::bridges::RoutersSetting;
use std::io;
use std::time::{Duration, Instant};

const USAGE: &str = "usage: idn router NAME=SOURCE… [--no-node] [--seconds S]

  Routers: each NAME is a source on the network (\"THIS-PC (NAME)\") with no picture or
  sound of its own; receivers that open it (IDN programs, NDI programs and devices) are
  sent to SOURCE (\"HOST (name)\" or address:port) and follow it when the router is
  switched. A line NAME=SOURCE on standard input switches that router while it runs.
  The IDN Node runs the routers of its own setting itself (idn-node set routers=…,
  route=…, its panel's Routers card).";

fn fail(m: &str) -> ! {
    eprintln!("idn router: {m}");
    std::process::exit(2)
}

pub fn main() -> io::Result<()> {
    let args: Vec<String> = std::env::args().skip(2).collect();
    let (mut use_node, mut seconds) = (true, None::<f64>);
    let mut items = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--no-node" => use_node = false,
            "--seconds" => {
                seconds = it.next().and_then(|s| s.parse().ok());
                if seconds.is_none() {
                    fail("--seconds takes a number");
                }
            }
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            s if !s.starts_with('-') && s.contains('=') => items.push(s.to_owned()),
            other => fail(&format!("unknown argument {other:?}\n{USAGE}")),
        }
    }
    if items.is_empty() {
        fail(USAGE);
    }
    let mut want = RoutersSetting::default();
    want.set("list", &items.join("; "))
        .unwrap_or_else(|e| fail(&e));
    // The routers' messages (started, switched, ended) come from the library's log.
    idn_open_protocol::log::set_logger(idn_open_protocol::log::print_logger);
    let node = if use_node {
        match Node::connect("idn router") {
            Ok(n) => Some(n),
            Err(e) => {
                eprintln!("idn router: no IDN Node ({e}): no site encryption");
                None
            }
        }
    } else {
        None
    };
    let publisher = Publisher::new(PublisherConfig {
        secure: node.as_ref().map(|n| n.secure_config()),
        ..Default::default()
    })?;
    // Switching by hand: NAME=SOURCE lines on standard input.
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        for line in io::stdin().lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    // (Negative, NaN or huge: as long as it can be, not a panic.)
    let end = seconds.map(|s| {
        Instant::now() + Duration::try_from_secs_f64(s).unwrap_or(Duration::from_secs(1 << 32))
    });
    let mut routers = RouterSet::new(&publisher);
    loop {
        while let Ok(line) = rx.try_recv() {
            if let Err(e) = want.set("route", &line) {
                eprintln!("idn router: {e}");
            }
        }
        routers.apply(&want);
        if end.is_some_and(|e| Instant::now() >= e) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}
