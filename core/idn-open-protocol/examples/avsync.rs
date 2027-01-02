//! Sound against picture of a live source, by its own timestamps: a flash/beep test
//! source (a white frame and a beep starting together every second) is received, and
//! for each flash the beep's start is found; beep − flash in the source's timestamps is
//! what a receiver that syncs by them plays.
//!
//! ```text
//! cargo run --release --example avsync -- "HOST (name)" [seconds]
//!     [--transport link,quic,tcp,udp,multicast | inline]
//! ```
//!
//! `--transport`: the transports to offer, as `idn recv --transport` (`inline`: none, media on
//! the control connection); without it the input's default. A source on this machine hands its
//! media over through shared memory whatever is offered: set `IDN_MACHINE=off` to measure a
//! transport there. How the media came is said at the end.

use idn_open_protocol::input::{Input, InputConfig, InputEvent, Transport};
use std::time::{Duration, Instant};

const USAGE: &str = "usage: avsync \"HOST (name)\" [seconds] \
                     [--transport link,quic,tcp,udp,multicast | inline]";

/// Says what is wrong with the command line, and ends.
fn usage(why: &str) -> ! {
    eprintln!("avsync: {why}\n{USAGE}");
    std::process::exit(2)
}

/// The transports `names` lists, separated by commas; `inline`: none.
fn transports(names: &str) -> Vec<Transport> {
    if names == "inline" {
        return Vec::new();
    }
    names
        .split(',')
        .map(|t| match t {
            "link" => Transport::Link,
            "quic" => Transport::Quic,
            "tcp" => Transport::Tcp,
            "udp" => Transport::Udp,
            "multicast" => Transport::Multicast,
            _ => usage(&format!("unknown transport: {t}")),
        })
        .collect()
}

fn main() {
    let (mut plain, mut offer) = (Vec::new(), None);
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        if a == "--transport" {
            let names = args
                .next()
                .unwrap_or_else(|| usage("--transport needs a value"));
            offer = Some(transports(&names));
        } else if a.starts_with("--") {
            usage(&format!("unknown option: {a}"));
        } else {
            plain.push(a);
        }
    }
    let mut plain = plain.into_iter();
    let source = plain.next().unwrap_or_else(|| usage("no source name"));
    let secs: u64 = plain.next().and_then(|s| s.parse().ok()).unwrap_or(12);
    // The machine's IDN Node, if one runs (IDN_NODE=off: none): its site identity, as a
    // source in a site talks only to the site's members (nothing came).
    let node = idn_open_protocol::node::Node::connect("avsync").ok();
    let mut cfg = InputConfig {
        queue: 64,
        skip_late: false,
        secure: node.as_ref().map(|n| n.secure_config()),
        ..InputConfig::new(&source)
    };
    if let Some(offer) = offer {
        cfg.transports = offer;
    }
    let input = Input::open(cfg).expect("input");
    let (mut flashes, mut beeps) = (Vec::<i64>::new(), Vec::<i64>::new());
    let mut last_bright = false;
    let mut quiet = 0usize;
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        let Some(ev) = input.recv(Duration::from_millis(100)) else {
            continue;
        };
        match ev {
            InputEvent::Video(v) => {
                let y = &v.picture.planes[0].data;
                let step = (y.len() / 4096).max(1);
                let mean = y.iter().step_by(step).map(|&b| b as u64).sum::<u64>()
                    / y.iter().step_by(step).count().max(1) as u64;
                let bright = mean > 128;
                if bright && !last_bright {
                    flashes.push(v.header.timestamp);
                }
                last_bright = bright;
            }
            InputEvent::Audio(a) => {
                let rate = a.header.sample_rate.max(1) as i64;
                if let Some(ch) = a.channels.first() {
                    for (i, &x) in ch.iter().enumerate() {
                        if x.abs() > 0.1 {
                            if quiet > rate as usize / 10 {
                                beeps.push(a.header.timestamp + i as i64 * 10_000_000 / rate);
                            }
                            quiet = 0;
                        } else {
                            quiet += 1;
                        }
                    }
                }
            }
            // Said, so a source that refuses this machine isn't silence unexplained.
            InputEvent::State(st) => eprintln!("{source}: {st:?}"),
            InputEvent::Error(e) => eprintln!("{source}: {e}"),
            _ => {}
        }
    }
    // (An offer isn't what was used: the source may not have it.)
    eprintln!("{source}: came as {:?}", input.stats().via);
    let d: Vec<f64> = beeps
        .iter()
        .filter_map(|&b| {
            flashes
                .iter()
                .map(|&f| b - f)
                .min_by_key(|d| d.abs())
                .filter(|d| d.abs() < 3_000_000)
        })
        .map(|d| d as f64 / 10_000.0)
        .collect();
    let mut sorted = d.clone();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
    println!(
        "{source}: {} flashes, {} beeps; beep - flash (ms, by timestamps): {} | median {:+.1}",
        flashes.len(),
        beeps.len(),
        d.iter()
            .map(|x| format!("{x:+.0}"))
            .collect::<Vec<_>>()
            .join(" "),
        sorted.get(sorted.len() / 2).copied().unwrap_or(f64::NAN)
    );
}
