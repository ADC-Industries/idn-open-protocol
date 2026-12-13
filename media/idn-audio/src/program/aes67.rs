//! `idn audio aes67 list|recv|send` (spec/extensions/idn-aes67.md).

use super::{finish, level};
use idn_open_protocol::api::{AudioOptions, Output, OutputConfig, Publisher, PublisherConfig};
use idn_open_protocol::input::{Input, InputConfig, InputEvent};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// `aes67 list|recv|send` (spec/extensions/idn-aes67.md).
pub(super) fn aes67(mut args: idn_open_protocol::cli::Args) {
    use crate::aes67::{
        Aes67Receiver, Aes67Sender, RecvConfig, SapListener, Sdp, SendConfig, local_address,
    };
    let cmd = args
        .next()
        .unwrap_or_else(|| args.fail("aes67: list, recv or send"));
    let (mut what, mut name, mut seconds, mut interface) = (
        None::<String>,
        None::<String>,
        0u64,
        None::<std::net::Ipv4Addr>,
    );
    let (mut jitter, mut low_latency, mut channels, mut address, mut port) =
        (4u32, false, 2u16, None, crate::aes67::RTP_PORT);
    let (mut ttl, mut latency, mut sdp_file, mut sap, mut no_node) =
        (32u32, 20u32, None::<String>, true, false);
    let mut tsv = false;
    let mut rate = None::<u32>;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--name" => name = Some(args.value("--name")),
            "--seconds" => seconds = args.value("--seconds"),
            // A stream sent at this rate (§N.40); default the machine's.
            "--rate" => {
                let v: String = args.value("--rate");
                rate = Some(
                    idn_open_protocol::node::rate::parse(&v)
                        .unwrap_or_else(|| args.fail("--rate: 44100, 48000 or 96000")),
                );
            }
            "--interface" => interface = Some(args.value("--interface")),
            "--jitter-ms" => jitter = args.value("--jitter-ms"),
            "--low-latency" => low_latency = true,
            "--channels" => channels = args.value("--channels"),
            "--address" => address = Some(args.value("--address")),
            "--port" => port = args.value("--port"),
            "--ttl" => ttl = args.value("--ttl"),
            "--latency" => latency = args.value("--latency"),
            "--sdp-file" => sdp_file = Some(args.value("--sdp-file")),
            "--no-sap" => sap = false,
            "--no-node" => no_node = true,
            "--tsv" => tsv = true,
            "--help" | "-h" => args.help(),
            s if s.starts_with("--") => args.fail(&format!("unexpected argument: {s}")),
            s => what = Some(s.to_owned()),
        }
    }
    let fail = |m: String| -> ! {
        eprintln!("idn-audio aes67: {m}");
        std::process::exit(1)
    };
    // The machine's IDN Node: its site identity (a site's sources only talk to members),
    // its machine name and interface, and the site clock (PTP) the streams are timed by.
    let node = (!no_node)
        .then(|| idn_open_protocol::node::Node::connect("idn-audio aes67").ok())
        .flatten();
    if node.is_some() {
        std::thread::sleep(Duration::from_millis(300)); // its <clock> arrives as it connects
    }
    let machine = node.as_ref().and_then(|n| n.enrollment().node_machine());
    let interface = interface.or(machine.as_ref().and_then(|m| m.interface));
    let iface = local_address(interface);
    let secure = node.as_ref().map(|n| n.secure_config());
    let host = machine
        .and_then(|m| m.name)
        .unwrap_or_else(idn_open_protocol::discovery::hostname)
        .to_uppercase();
    idn_open_protocol::shutdown::install();
    let start = Instant::now();
    let done = |seconds: u64| seconds > 0 && start.elapsed() >= Duration::from_secs(seconds);
    match cmd.as_str() {
        "list" => {
            let l = SapListener::start(iface)
                .unwrap_or_else(|e| fail(format!("listening for SAP on {iface}: {e}")));
            let secs = if seconds > 0 { seconds } else { 35 };
            if !tsv {
                println!("listening for AES67 streams (SAP) on {iface} for {secs} s ...");
            }
            while !done(secs) {
                std::thread::sleep(Duration::from_millis(200));
            }
            let streams = l.streams();
            if tsv {
                for a in streams {
                    let d = &a.sdp;
                    let clean = |t: &str| t.replace(['\t', '\n', '\r'], " ");
                    println!(
                        "{}\t{}:{}\t{}\t{}\t{}\t{}",
                        clean(&d.name),
                        d.group,
                        d.port,
                        d.channels,
                        d.encoding.name(),
                        d.rate,
                        a.from
                    );
                }
                return;
            }
            if streams.is_empty() {
                println!("none heard");
            }
            for a in streams {
                let d = &a.sdp;
                println!(
                    "{:?}: {}:{} {} ch {} {} Hz, {} ms packets, from {}, clock {}",
                    d.name,
                    d.group,
                    d.port,
                    d.channels,
                    d.encoding.name(),
                    d.rate,
                    d.ptime_us as f64 / 1000.0,
                    a.from,
                    d.ptp
                        .as_ref()
                        .map_or("not PTP".to_owned(), |(gm, dom)| format!(
                            "PTP {gm} domain {dom}"
                        ))
                );
            }
        }
        "recv" => {
            let what =
                what.unwrap_or_else(|| args.fail("aes67 recv: a stream's name or an SDP file"));
            // By name: the listener stays, so a stream announced again with another clock
            // (its grandmaster changed) is followed.
            let (sdp, listener) = match std::fs::read_to_string(&what) {
                Ok(text) => (
                    Sdp::parse(&text).unwrap_or_else(|e| fail(format!("{what}: {e}"))),
                    None,
                ),
                Err(_) => {
                    // A name: from the announcements (they come every 30 s).
                    let l = SapListener::start(iface)
                        .unwrap_or_else(|e| fail(format!("listening for SAP: {e}")));
                    println!("looking for {what:?} in the announcements (up to 35 s) ...");
                    let until = Instant::now() + Duration::from_secs(35);
                    loop {
                        if let Some(a) = l.newest(&what) {
                            break (a.sdp, Some(l));
                        }
                        if Instant::now() > until {
                            fail(format!(
                                "no stream {what:?} announced (and no such SDP file)"
                            ));
                        }
                        std::thread::sleep(Duration::from_millis(200));
                    }
                }
            };
            let name = name.unwrap_or_else(|| sdp.name.clone());
            let p = Publisher::new(PublisherConfig {
                secure: secure.clone(),
                ..Default::default()
            })
            .unwrap_or_else(|e| fail(format!("publisher: {e}")));
            let out = Arc::new(
                Output::new(&p, OutputConfig::new(&name))
                    .unwrap_or_else(|e| fail(format!("output: {e}"))),
            );
            let media_of = |d: &Sdp| {
                (
                    d.group,
                    d.port,
                    d.payload,
                    d.encoding.name(),
                    d.rate,
                    d.channels,
                    d.ptime_us,
                )
            };
            let mut sdp = sdp;
            let rx = loop {
                let o = out.clone();
                let cfg = RecvConfig {
                    sdp: sdp.clone(),
                    interface,
                    jitter_ms: jitter,
                    block_ms: if low_latency { 2 } else { 10 },
                };
                let rx = Aes67Receiver::start(&cfg, move |block, ts, on_site_clock| {
                    let _ = o.send_audio(
                        block,
                        AudioOptions {
                            timestamp: Some(ts),
                            // The stream's media clock on our grandmaster: its blocks
                            // are cut by the site clock (idn-clock.md §C.3).
                            paced_by_site: on_site_clock,
                            ..Default::default()
                        },
                    );
                })
                .unwrap_or_else(|e| fail(format!("receiving {}:{}: {e}", sdp.group, sdp.port)));
                println!(
                    "receiving {:?} ({}:{} {} ch {} {} Hz, {} ms packets) as \"{host} ({name})\"",
                    sdp.name,
                    sdp.group,
                    sdp.port,
                    sdp.channels,
                    sdp.encoding.name(),
                    sdp.rate,
                    sdp.ptime_us as f64 / 1000.0
                );
                let (mut clock, mut clock_at) = (sdp.ptp.clone(), Instant::now());
                let mut next = Instant::now() + Duration::from_secs(10);
                let mut changed = None;
                loop {
                    std::thread::sleep(Duration::from_millis(100));
                    // The stream's clock as announced now, once a second.
                    if clock_at.elapsed() >= Duration::from_secs(1) {
                        clock_at = Instant::now();
                        // Announced again with other media (group, port, format): the
                        // receiver starts over on it; it went on with the old one, silent
                        // (deep bug run 2026-11-09).
                        // (This stream's own announcements: another of the same name
                        // isn't followed.)
                        if let Some(a) = listener.as_ref().and_then(|l| l.newest_of(&sdp))
                            && media_of(&a.sdp) != media_of(&sdp)
                        {
                            changed = Some(a.sdp);
                            break;
                        }
                        if let Some(a) = listener.as_ref().and_then(|l| l.newest_of(&sdp))
                            && a.sdp.ptp != clock
                        {
                            println!(
                                "{:?} is announced with another clock: {}",
                                sdp.name,
                                a.sdp
                                    .ptp
                                    .as_ref()
                                    .map_or("not PTP".to_owned(), |(gm, d)| format!(
                                        "PTP {gm} domain {d}"
                                    ))
                            );
                            clock = a.sdp.ptp.clone();
                            rx.set_clock(clock.clone());
                        }
                    }
                    if Instant::now() >= next || done(seconds) {
                        let st = rx.stats();
                        println!(
                            "{:4.0} s: {} packets, {} lost, {} late, {} foreign, {} blocks out, receivers {}, timestamps {}",
                            start.elapsed().as_secs_f64(),
                            st.packets,
                            st.lost,
                            st.late,
                            st.foreign,
                            st.blocks,
                            out.receivers(),
                            if st.ptp {
                                "from the media clock (the site's PTP)"
                            } else {
                                "from the stream's own clock"
                            }
                        );
                        next += Duration::from_secs(10);
                    }
                    if done(seconds) {
                        break;
                    }
                }
                match changed {
                    Some(n) => {
                        println!(
                            "{:?} is announced again with other media: receiving that",
                            sdp.name
                        );
                        drop(rx);
                        sdp = n;
                    }
                    None => break rx,
                }
            };
            finish(rx, out);
        }
        "send" => {
            let source = what.unwrap_or_else(|| args.fail("aes67 send: an IDN source"));
            let name = name.unwrap_or_else(|| args.fail("aes67 send: --name is required"));
            let input = Input::open(InputConfig {
                secure: secure.clone(),
                // Sound for the network's devices (an AES67 stream).
                kind: Some(idn_open_protocol::node::routing::ReceiverKind::NetworkDevice),
                ..InputConfig::new(&source)
            })
            .unwrap_or_else(|e| fail(format!("input: {e}")));
            // The site clock still settling (a Node just started: listening, a slave not
            // locked yet): waited for, up to 15 s, so the stream is announced on it.
            // Announced on this machine's clock, receivers never played it by site time
            // (after a Node restart).
            let settling = |c: &idn_open_protocol::node::clock::ClockInfo| {
                matches!(c.state.as_str(), "listening" | "slave") && !c.usable()
            };
            if idn_open_protocol::node::clock::status().is_some_and(|c| settling(&c)) {
                println!("waiting for the site clock to settle (up to 15 s) ...");
                let until = Instant::now() + Duration::from_secs(15);
                while Instant::now() < until
                    && idn_open_protocol::node::clock::status().is_some_and(|c| settling(&c))
                {
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
            let cfg = SendConfig {
                group: address,
                port,
                channels,
                interface,
                ttl,
                latency_ms: latency,
                announce: sap,
                // 48 kHz unless asked (AES67's rate; bug run N7-3: it followed the machine's).
                rate: rate.unwrap_or(idn_open_protocol::node::rate::DEFAULT),
                ..SendConfig::new(&name)
            };
            let mut tx = Aes67Sender::start(&cfg).unwrap_or_else(|e| fail(format!("sending: {e}")));
            let mut clock_at = Instant::now();
            let text = tx.sdp().to_text();
            if let Some(f) = &sdp_file {
                std::fs::write(f, &text).unwrap_or_else(|e| fail(format!("{f}: {e}")));
            }
            println!(
                "sending {source:?} as the AES67 stream {name:?}{}:\n{}",
                if sap { " (announced)" } else { "" },
                text.trim_end()
            );
            let mut next = Instant::now() + Duration::from_secs(10);
            loop {
                match input.recv(Duration::from_millis(100)) {
                    Some(InputEvent::Audio(mut a)) => {
                        let block = idn_open_protocol::api::AudioBlock::shared(
                            a.header.sample_rate,
                            a.share_channels(),
                        );
                        tx.push(
                            &block,
                            idn_open_protocol::audio::site_time(
                                a.header.timestamp,
                                a.header.metadata.as_deref(),
                            ),
                        );
                    }
                    // Said, so a source that refuses this machine isn't silence unexplained.
                    Some(InputEvent::State(st)) => println!("{source:?}: {st:?}"),
                    Some(InputEvent::Error(e)) => println!("{source:?}: {e}"),
                    _ => {}
                }
                // The site clock's grandmaster, once a second: changed, announced again.
                if clock_at.elapsed() >= Duration::from_secs(1) {
                    clock_at = Instant::now();
                    let version = tx.sdp().version;
                    if let Some(gm) = tx.follow_clock() {
                        println!(
                            "the site clock's grandmaster is now {gm}: the stream is announced with it"
                        );
                    }
                    // Its description changed (a new grandmaster, or none: local): the SDP
                    // file too, for receivers that read it rather than SAP.
                    if tx.sdp().version != version {
                        if tx.sdp().ptp.is_none() {
                            println!(
                                "no PTP clock for 10 s: the stream is announced as timed by this machine (ts-refclk:local)"
                            );
                        }
                        if let Some(f) = &sdp_file
                            && let Err(e) = std::fs::write(f, tx.sdp().to_text())
                        {
                            println!("{f}: {e}");
                        }
                    }
                }
                if Instant::now() >= next || done(seconds) {
                    let (st, l) = (tx.stats(), tx.lane_stats());
                    println!(
                        "{:4.0} s: {} packets, {} skips, timed by {}; {}, correction {:+.1} ppm, underruns {}, pauses {}",
                        start.elapsed().as_secs_f64(),
                        st.packets,
                        st.skips,
                        if st.ptp {
                            "the site clock (PTP)"
                        } else {
                            "this machine's clock"
                        },
                        level(&l),
                        l.correction_ppm,
                        l.underruns,
                        l.pauses,
                    );
                    next += Duration::from_secs(10);
                }
                if done(seconds) {
                    break;
                }
            }
            finish(tx, input);
        }
        other => args.fail(&format!("aes67: unknown command {other}")),
    }
}
