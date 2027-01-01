//! `idn audio aes67 list|recv|send` (spec/extensions/idn-aes67.md).

use super::finish;
use crate::aes67::{
    Aes67Receiver, Aes67Sender, Announced, RecvConfig, SapListener, Sdp, SendConfig, local_address,
    receiver_socket,
};
use idn_open_protocol::api::{AudioOptions, Output, OutputConfig, Publisher, PublisherConfig};
use idn_open_protocol::input::{ConnectionState, Input, InputConfig, InputEvent};
use idn_open_protocol::secure::SecureConfig;
use idn_sound::counted::stamp_of;
use idn_sound::time::Account;
use std::io;
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// `aes67 list|recv|send` (spec/extensions/idn-aes67.md).
pub(super) fn aes67(mut args: idn_open_protocol::cli::Args) {
    let cmd = args
        .next()
        .unwrap_or_else(|| args.fail("aes67: list, recv or send"));
    let mut opts = options(&mut args);
    // (`recv` sends what it receives as an IDN source.)
    let (_node, iface, secure) = machine(&mut opts, cmd == "recv");
    idn_open_protocol::shutdown::install();
    let start = Instant::now();
    let done = |seconds: u64| seconds > 0 && start.elapsed() >= Duration::from_secs(seconds);
    match cmd.as_str() {
        "list" => list(iface, opts.seconds, opts.tsv, &done),
        "recv" => recv(&args, opts, iface, &secure, start, &done),
        "send" => send(&args, opts, &secure, start, &done),
        other => args.fail(&format!("aes67: unknown command {other}")),
    }
}

/// A stream's clock, to print: its announcement is anyone's word, so nothing in it reaches
/// the terminal as a control character.
fn clock_text(ptp: &Option<(String, u8)>) -> String {
    match ptp {
        Some((gm, domain)) => format!("PTP {} domain {domain}", gm.escape_debug()),
        None => "not PTP".into(),
    }
}

/// The options `aes67` takes, as given (defaults where not).
struct Options {
    what: Option<String>,
    name: Option<String>,
    seconds: u64,
    interface: Option<Ipv4Addr>,
    jitter: u32,
    low_latency: bool,
    channels: u16,
    address: Option<Ipv4Addr>,
    port: u16,
    ttl: u32,
    latency: u32,
    sdp_file: Option<String>,
    sap: bool,
    no_node: bool,
    tsv: bool,
    rate: Option<u32>,
}

/// The options after the command, read from `args`.
fn options(args: &mut idn_open_protocol::cli::Args) -> Options {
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
    Options {
        what,
        name,
        seconds,
        interface,
        jitter,
        low_latency,
        channels,
        address,
        port,
        ttl,
        latency,
        sdp_file,
        sap,
        no_node,
        tsv,
        rate,
    }
}

/// Says why the command can't go on, and ends with a failure.
fn fail(m: String) -> ! {
    idn_common::err_line!("idn-audio aes67: {m}");
    idn_common::log::exit(1)
}

/// The machine's IDN Node (returned to be held while the command runs) and what it
/// gives: the interface (set in `opts` where not given), the address on it and the site
/// identity. A command that `sends` an IDN source waits for the Node.
fn machine(
    opts: &mut Options,
    sends: bool,
) -> (
    Option<idn_open_protocol::node::Node>,
    Ipv4Addr,
    Option<SecureConfig>,
) {
    // The machine's IDN Node: its site identity (a site's sources only talk to members),
    // its interface, and the site clock (PTP) the streams are timed by.
    let node = (!opts.no_node)
        .then(|| match sends {
            true => idn_open_protocol::cli::node_to_send("idn-audio aes67"),
            false => idn_open_protocol::node::Node::connect("idn-audio aes67").ok(),
        })
        .flatten();
    if node.is_some() {
        std::thread::sleep(Duration::from_millis(300)); // its <clock> arrives as it connects
    }
    let machine = node.as_ref().and_then(|n| n.enrollment().node_machine());
    opts.interface = opts
        .interface
        .or(machine.as_ref().and_then(|m| m.interface));
    let iface = local_address(opts.interface);
    let secure = node.as_ref().map(|n| n.secure_config());
    (node, iface, secure)
}

/// `aes67 list`: the streams announced (SAP) on `iface` within the time given.
fn list(iface: Ipv4Addr, seconds: u64, tsv: bool, done: &impl Fn(u64) -> bool) {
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
            // (A name is another machine's text: nothing of it steers the terminal or a
            // reader of the columns.)
            let clean = |t: &str| t.replace(char::is_control, " ");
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
            clock_text(&d.ptp)
        );
    }
}

/// `aes67 recv`: a stream, from its SDP file or by its announced name, as an IDN
/// source; started over on the stream's new media when it is announced with them.
fn recv(
    args: &idn_open_protocol::cli::Args,
    opts: Options,
    iface: Ipv4Addr,
    secure: &Option<SecureConfig>,
    start: Instant,
    done: &impl Fn(u64) -> bool,
) {
    let Options {
        what,
        name,
        seconds,
        interface,
        jitter,
        low_latency,
        ..
    } = opts;
    let what = what.unwrap_or_else(|| args.fail("aes67 recv: a stream's name or an SDP file"));
    // By name: the listener stays, so a stream announced again with another clock
    // (its grandmaster changed) is followed.
    let (sdp, mut heard) = find_stream(&what, iface);
    let name = name.unwrap_or_else(|| sdp.name.clone());
    let p = Publisher::new(PublisherConfig {
        secure: secure.clone(),
        ..Default::default()
    })
    .unwrap_or_else(|e| fail(format!("publisher: {e}")));
    let out = Arc::new(
        Output::new(&p, OutputConfig::new(&name)).unwrap_or_else(|e| fail(format!("output: {e}"))),
    );
    let mut sdp = sdp;
    let rx = loop {
        let rx = start_receiver(&sdp, interface, jitter, low_latency, &out);
        let changed = watch_receiver(&rx, &mut heard, &sdp, &out, start, iface, &|| done(seconds));
        match changed {
            Some(n) => {
                idn_common::tool_line!(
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

/// A stream found by its name: the listener, kept to follow it, and its announcement.
type Heard = (SapListener, Announced);

/// The stream `what` names: its SDP file, else its announcement.
fn find_stream(what: &str, iface: Ipv4Addr) -> (Sdp, Option<Heard>) {
    match std::fs::read_to_string(what) {
        Ok(text) => (
            Sdp::parse(&text).unwrap_or_else(|e| fail(format!("{what}: {e}"))),
            None,
        ),
        Err(_) => {
            // A name: from the announcements (they come every 30 s).
            let l = SapListener::start(iface)
                .unwrap_or_else(|e| fail(format!("listening for SAP: {e}")));
            idn_common::tool_line!("looking for {what:?} in the announcements (up to 35 s) ...");
            let until = Instant::now() + Duration::from_secs(35);
            loop {
                if let Some(a) = l.newest(what) {
                    break (a.sdp.clone(), Some((l, a)));
                }
                if Instant::now() > until {
                    fail(format!(
                        "no stream {what:?} announced (and no such SDP file)"
                    ));
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }
}

/// How a block of a stream goes out, its first sample taken at `ts`. On our grandmaster
/// (`on_site_clock`) its blocks are cut by the site clock (idn-clock.md §C.3); else its
/// timestamps run on the stream's own clock and say nothing of the site's. `account` is
/// its place on the sample timeline.
fn stamped(ts: i64, on_site_clock: bool, account: Account) -> AudioOptions {
    AudioOptions {
        timestamp: Some(ts),
        paced_by_site: on_site_clock,
        own_clock: !on_site_clock,
        account: Some(account),
        ..Default::default()
    }
}

/// The receiver for `sdp`, its sound sent as the IDN source `out`, and said.
fn start_receiver(
    sdp: &Sdp,
    interface: Option<Ipv4Addr>,
    jitter: u32,
    low_latency: bool,
    out: &Arc<Output>,
) -> Aes67Receiver {
    let o = out.clone();
    let cfg = RecvConfig {
        sdp: sdp.clone(),
        interface,
        jitter_ms: jitter,
        block_ms: if low_latency { 2 } else { 10 },
    };
    // What the stream's buffer holds back, and a little for its way here, is in the account:
    // whoever receives this from here knows only the way from here.
    let most_ns = i64::from(jitter) * 1_000_000 + 5_000_000;
    let mut held = crate::held::Held::default();
    let rx = Aes67Receiver::start(&cfg, move |r| {
        let (now, clock) = crate::timed::now();
        let account = held.on(r.account, now, clock, most_ns);
        let _ = o.send_audio(r.block, stamped(r.timestamp, r.on_site_clock, account));
    })
    .unwrap_or_else(|e| fail(format!("receiving {}:{}: {e}", sdp.group, sdp.port)));
    idn_common::tool_line!(
        "receiving {:?} ({}:{} {} ch {} {} Hz, {} ms packets) as \"{}\"",
        sdp.name,
        sdp.group,
        sdp.port,
        sdp.channels,
        sdp.encoding.name(),
        sdp.rate,
        sdp.ptime_us as f64 / 1000.0,
        out.name()
    );
    rx
}

/// What a receiver is set up for: a stream announced with another is received anew.
type Media = (Ipv4Addr, u16, u8, &'static str, u32, u16, u32);

fn media_of(d: &Sdp) -> Media {
    (
        d.group,
        d.port,
        d.payload,
        d.encoding.name(),
        d.rate,
        d.channels,
        d.ptime_us,
    )
}

/// Media a stream was announced with that can't be received here, and when that was tried.
type Refused = Option<(Media, Instant)>;

/// How long before media that couldn't be received are tried again.
const TRY_AGAIN: Duration = Duration::from_secs(10);

/// Whether the receiver may move to `new`, tried with `open`. An address or port that can't
/// be opened (anyone can announce one) leaves it on what it receives, and is tried again
/// later.
fn may_move(
    refused: &mut Refused,
    new: &Sdp,
    now: Instant,
    open: impl FnOnce() -> io::Result<()>,
) -> bool {
    let media = media_of(new);
    if let Some((m, at)) = refused
        && *m == media
        && now.saturating_duration_since(*at) < TRY_AGAIN
    {
        return false;
    }
    match open() {
        Ok(()) => true,
        Err(e) => {
            idn_common::tool_line!(
                "{:?} is announced again with {}:{}, which can't be received ({e}): receiving it as before",
                new.name,
                new.group,
                new.port
            );
            *refused = Some((media, now));
            false
        }
    }
}

/// The receiver watched until done, its clock followed and a line every 10 s: the
/// stream's new description when it is announced again with other media (`heard` is then
/// that announcement).
fn watch_receiver(
    rx: &Aes67Receiver,
    heard: &mut Option<Heard>,
    sdp: &Sdp,
    out: &Output,
    start: Instant,
    iface: Ipv4Addr,
    done: &impl Fn() -> bool,
) -> Option<Sdp> {
    let (mut clock, mut clock_at) = (sdp.ptp.clone(), Instant::now());
    let mut next = Instant::now() + Duration::from_secs(10);
    let mut changed = None;
    let mut refused: Refused = None;
    loop {
        std::thread::sleep(Duration::from_millis(100));
        // The stream's clock as announced now, once a second.
        if clock_at.elapsed() >= Duration::from_secs(1) {
            clock_at = Instant::now();
            // Announced again with other media (group, port, format): the
            // receiver starts over on it; it went on with the old one, silent
            // (This stream's own announcements: another of the same name
            // isn't followed.)
            // (From the address that announced it: another's copy of it isn't either.)
            // (Nor one that can't be received: its clock isn't taken either.)
            let last = heard
                .as_ref()
                .and_then(|(l, was)| l.newest_of(was))
                .filter(|a| {
                    media_of(&a.sdp) == media_of(sdp)
                        || may_move(&mut refused, &a.sdp, Instant::now(), || {
                            receiver_socket(a.sdp.group, a.sdp.port, iface).map(drop)
                        })
                });
            if let (Some(a), Some((_, was))) = (&last, heard.as_mut()) {
                *was = a.clone();
            }
            if let Some(a) = &last
                && media_of(&a.sdp) != media_of(sdp)
            {
                changed = Some(a.sdp.clone());
                break;
            }
            if let Some(a) = &last
                && a.sdp.ptp != clock
            {
                idn_common::tool_line!(
                    "{:?} is announced with another clock: {}",
                    sdp.name,
                    clock_text(&a.sdp.ptp)
                );
                clock = a.sdp.ptp.clone();
                rx.set_clock(clock.clone());
            }
        }
        if Instant::now() >= next || done() {
            let st = rx.stats();
            idn_common::tool_line!(
                "{:4.0} s: {} packets, {} lost, {} late, {} foreign, {} jumps, {} gaps passed over, {} blocks out, receivers {}, timestamps {}",
                start.elapsed().as_secs_f64(),
                st.packets,
                st.lost,
                st.late,
                st.foreign,
                st.jumps,
                st.passed_over,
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
        if done() {
            break;
        }
    }
    changed
}

/// `aes67 send`: an IDN source as an AES67 stream, its clock followed and a line every
/// 10 s.
fn send(
    args: &idn_open_protocol::cli::Args,
    opts: Options,
    secure: &Option<SecureConfig>,
    start: Instant,
    done: &impl Fn(u64) -> bool,
) {
    let Options {
        what,
        name,
        seconds,
        interface,
        channels,
        address,
        port,
        ttl,
        latency,
        sdp_file,
        sap,
        rate,
        ..
    } = opts;
    let source = what.unwrap_or_else(|| args.fail("aes67 send: an IDN source"));
    let name = name.unwrap_or_else(|| args.fail("aes67 send: --name is required"));
    let input = Input::open(InputConfig {
        secure: secure.clone(),
        // Sound for the network's devices (an AES67 stream).
        kind: Some(idn_open_protocol::node::routing::ReceiverKind::NetworkDevice),
        ..InputConfig::new(&source)
    })
    .unwrap_or_else(|e| fail(format!("input: {e}")));
    wait_for_site_clock();
    let cfg = SendConfig {
        group: address,
        port,
        channels,
        interface,
        ttl,
        latency_ms: latency,
        announce: sap,
        // 48 kHz unless asked (AES67's rate; it followed the machine's).
        rate: rate.unwrap_or(idn_open_protocol::node::rate::DEFAULT),
        ..SendConfig::new(&name)
    };
    let mut tx = Aes67Sender::start(&cfg).unwrap_or_else(|e| fail(format!("sending: {e}")));
    let mut clock_at = Instant::now();
    let text = tx.sdp().to_text();
    if let Some(f) = &sdp_file {
        std::fs::write(f, &text).unwrap_or_else(|e| fail(format!("{f}: {e}")));
    }
    idn_common::tool_line!(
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
                let stamp = stamp_of(a.header.timestamp);
                tx.push_numbered(&block, a.account.as_ref(), stamp, a.trip);
            }
            // Said, so a source that refuses this machine isn't silence unexplained.
            Some(InputEvent::State(st)) => {
                if matches!(st, ConnectionState::Connected(_)) {
                    tx.another_connection();
                }
                idn_common::tool_line!("{source:?}: {st:?}");
            }
            Some(InputEvent::Error(e)) => idn_common::tool_line!("{source:?}: {e}"),
            _ => {}
        }
        // The site clock's grandmaster, once a second: changed, announced again.
        if clock_at.elapsed() >= Duration::from_secs(1) {
            clock_at = Instant::now();
            follow_site_clock(&mut tx, &sdp_file);
        }
        if Instant::now() >= next || done(seconds) {
            say_send_status(&tx, start);
            next += Duration::from_secs(10);
        }
        if done(seconds) {
            break;
        }
    }
    finish(tx, input);
}

/// Waits up to 15 s for a site clock that is still settling.
fn wait_for_site_clock() {
    // The site clock still settling (a Node just started: listening, a slave not
    // locked yet): waited for, up to 15 s, so the stream is announced on it.
    // Announced on this machine's clock, receivers never played it by site time
    // (after a Node restart).
    let settling = |c: &idn_open_protocol::node::clock::ClockInfo| {
        matches!(c.state.as_str(), "listening" | "slave") && !c.usable()
    };
    if idn_open_protocol::node::clock::status().is_some_and(|c| settling(&c)) {
        idn_common::tool_line!("waiting for the site clock to settle (up to 15 s) ...");
        let until = Instant::now() + Duration::from_secs(15);
        while Instant::now() < until
            && idn_open_protocol::node::clock::status().is_some_and(|c| settling(&c))
        {
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

/// The sender's stream announced with the site clock's grandmaster when it changed, and
/// the SDP file written again.
#[inline]
fn follow_site_clock(tx: &mut Aes67Sender, sdp_file: &Option<String>) {
    let version = tx.sdp().version;
    if let Some(gm) = tx.follow_clock() {
        idn_common::tool_line!(
            "the site clock's grandmaster is now {gm}: the stream is announced with it"
        );
    }
    // Its description changed (a new grandmaster, or none: local): the SDP
    // file too, for receivers that read it rather than SAP.
    if tx.sdp().version != version {
        if tx.sdp().ptp.is_none() {
            idn_common::tool_line!(
                "no PTP clock for 10 s: the stream is announced as timed by this machine (ts-refclk:local)"
            );
        }
        if let Some(f) = sdp_file
            && let Err(e) = std::fs::write(f, tx.sdp().to_text())
        {
            idn_common::tool_line!("{f}: {e}");
        }
    }
}

/// The sender's line every 10 s: packets, skips, late packets and refused sends, its
/// clock, and how its sound is played.
#[inline]
fn say_send_status(tx: &Aes67Sender, start: Instant) {
    let st = tx.stats();
    let sound = tx.sound_line();
    idn_common::tool_line!(
        "{:4.0} s: {} packets, {} skips, {} late (worst {:.1} ms), {} send errors, timed by {}; {sound}",
        start.elapsed().as_secs_f64(),
        st.packets,
        st.skips,
        st.late,
        st.worst_late_us as f64 / 1000.0,
        st.send_errors,
        if st.ptp {
            "the site clock (PTP)"
        } else {
            "this machine's clock"
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A clock's name is printed with its control characters escaped, a usual one as it is.
    #[test]
    fn an_announced_clock_is_printed_escaped() {
        let clock = |gm: &str| clock_text(&Some((gm.into(), 3)));
        assert_eq!(clock("00-1d-c1-ff"), "PTP 00-1d-c1-ff domain 3");
        assert_eq!(clock("\u{1b}[2J\u{7}"), "PTP \\u{1b}[2J\\u{7} domain 3");
        assert_eq!(clock_text(&None), "not PTP");
    }

    /// A stream announced with an address that can't be opened is received as before, and
    /// that address tried again only after a while; one that can be is moved to at once.
    #[test]
    fn media_that_cant_be_opened_are_not_moved_to() {
        let sdp = |port: u16| {
            Sdp::parse(&format!(
                "v=0\r\no=- 1 1 IN IP4 192.168.1.20\r\ns=Stage\r\nc=IN IP4 239.69.1.1/32\r\n\
                 m=audio {port} RTP/AVP 98\r\na=rtpmap:98 L24/48000/2\r\n"
            ))
            .unwrap()
        };
        let t = Instant::now();
        let no = || Err(io::Error::from(io::ErrorKind::PermissionDenied));
        let mut refused = None;
        assert!(!may_move(&mut refused, &sdp(1), t, no));
        let soon = t + TRY_AGAIN / 2;
        assert!(!may_move(&mut refused, &sdp(1), soon, || panic!("tried")));
        assert!(may_move(&mut refused, &sdp(5004), soon, || Ok(())));
        assert!(may_move(&mut refused, &sdp(1), t + TRY_AGAIN, || Ok(())));
    }

    /// A stream's timestamps are given as site time only while its clock is the site's. Its
    /// account goes along as it is.
    #[test]
    fn a_stream_on_its_own_clock_is_not_site_time() {
        let account = Account::taken(96, 48_000, idn_sound::time::Clock::Own(3));
        let site = stamped(7, true, account);
        assert_eq!(
            (site.timestamp, site.paced_by_site, site.own_clock),
            (Some(7), true, false)
        );
        assert_eq!(site.account, Some(account));
        let own = stamped(7, false, account);
        assert_eq!(own.account, Some(account));
        assert_eq!(
            (own.timestamp, own.paced_by_site, own.own_clock),
            (Some(7), false, true)
        );
    }
}
