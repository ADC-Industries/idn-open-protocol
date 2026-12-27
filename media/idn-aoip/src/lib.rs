//! idn-aoip (roadmap R.31): an IDN endpoint on a network of Dante-compatible
//! equipment. To that network it is one more device (its subscriptions and names set from
//! the controller the building uses); to IDN it is the source `HOST (NAME)` of what the
//! network sends it and the receiver `NAME` of what it sends the network.
//!
//! - The device: `idn_aoip_device` (written from the clean-room specs idn-aoip-control.md
//!   and idn-aoip-device.md): its ports answered, its mDNS, its flows' audio straight to
//!   and from the shared rings.
//! - The clock: the Node's site time, which follows the network's PTP leader.
//! - IDN: the rings read behind the clock into the IDN source ([`to_idn`]); the routable
//!   receiver's mixer written ahead of it into the rings ([`from_idn`]), but for the
//!   channels a desk on this machine claims and writes itself (R.33).
//!
//! The program `idn-aoip` is [`main`]; a host program that carries IDN's helpers in its
//! own executable runs [`main_with`] when started with the name `idn-aoip`
//! (`idn_common::paths::set_helper_program`).
//!
//! Unofficial: not made, authorised or supported by Audinate. Dante is Audinate's
//! trademark, used only to say what this works with.
//!
//! Copyright ADC Industries. MIT OR Apache-2.0.

mod address;
mod args;
mod clock;
mod from_idn;
mod groups;
mod sound;
mod state;
mod subscriber;
mod to_idn;

use args::{NOTICE, USAGE};
use clock::{SiteClock, rate};
use idn_aoip_device::device::{Device, Identity, Subscription, status};
use idn_aoip_device::engine::{Engine, TxRun};
use idn_aoip_device::flowctl::FlowEvent;
use idn_aoip_device::mdns::Ports;
use idn_aoip_device::server::{Event, Server};
use idn_aoip_device::settings::Beat;
use idn_common::sync::LockOk as _;
use idn_open_protocol::api::{Output, OutputConfig, Publisher, PublisherConfig};
use idn_open_protocol::audio::Mixer;
use idn_open_protocol::node::Node;
use std::net::{Ipv4Addr, SocketAddr};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// The program `idn-aoip`: [`main_with`] with this process's arguments.
pub fn main() -> ExitCode {
    main_with(std::env::args().skip(1))
}

/// The helper `idn-aoip`'s whole program, with its arguments (not the program's name): to
/// be run in a process of its own, by a host program started with the helper's name
/// (`idn_common::paths::set_helper_program`), never inside a process that has other work.
/// It may end the process itself (`std::process::exit`: started again at once under the
/// Node when this machine's address changed); otherwise it returns its exit status once
/// stopped.
pub fn main_with(args: impl IntoIterator<Item = String>) -> ExitCode {
    // Freed memory given back to the system, not held by glibc (idn_common::memory).
    let _ = idn_common::memory::tune();
    let host = idn_open_protocol::discovery::hostname();
    let args = match args::parse(&host, args.into_iter()) {
        Ok(a) => a,
        Err(e) if e.is_empty() => {
            println!("{USAGE}\n\n{NOTICE}");
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            eprintln!("idn-aoip: {e}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    println!("{NOTICE}");
    idn_open_protocol::shutdown::install();
    match run(args, host) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("idn-aoip: {e}");
            ExitCode::FAILURE
        }
    }
}

/// The interface's IPv4 address: the one given, else the system's choice.
fn interface(given: Option<Ipv4Addr>) -> Result<Ipv4Addr, String> {
    if let Some(a) = given {
        return Ok(a);
    }
    idn_open_protocol::discovery::responder::HostInfo::local(None)
        .map(|h| h.addr)
        .map_err(|e| format!("no network interface ({e}); set --interface"))
}

/// What the device's helpers borrow from [`run`] once it is on the network: `run` owns
/// each piece and drops them in its own order.
#[derive(Clone, Copy)]
struct Shared<'a> {
    args: &'a args::Args,
    ip: Ipv4Addr,
    rings: &'static idn_common::netrings::Rings,
    clock: &'a Arc<SiteClock>,
    stop: &'a Arc<AtomicBool>,
    engine: &'a Arc<Engine>,
    server: &'a Arc<Server>,
    events: &'a std::sync::mpsc::Receiver<Event>,
    state_file: &'a std::path::Path,
    in_counts: &'a Arc<to_idn::Counts>,
    out_counts: &'a Arc<from_idn::Counts>,
    /// The threads looked at beside those waited for at the end: the clock's, the rings'
    /// and the groups' (one ended by a fault was noticed by nobody).
    workers: &'a [std::thread::JoinHandle<()>],
}

/// The IDN receiver while it runs: its router and the receiver itself.
type IdnReceiver = (
    idn_open_protocol::node::routing::Router,
    Arc<idn_open_protocol::node::routing::AudioReceiver>,
);

fn run(args: args::Args, host: String) -> Result<(), String> {
    let node = Arc::new(
        Node::connect("IDN AoIP").map_err(|e| format!("needs this machine's IDN Node ({e})"))?,
    );
    let (clock, stop, clock_thread) = site_clock()?;
    let ip = interface(args.interface)?;
    let aoip_dir = idn_common::paths::program_dir("aoip");
    let state_dir = aoip_dir.join(&args.device_name);
    // Renamed in the Node (or a new host name): the same device under its new name, its
    // state moved over, not a new device (a new device ID, every
    // subscription, name and multicast flow gone).
    let renamed_from = state::follow_rename(&aoip_dir, &args.device_name, args.ports)
        .map_err(|e| format!("the device's saved state: {e}; not started without it"))?;
    let _ = std::fs::create_dir_all(&state_dir);
    let state_file = state_dir.join("device.json");
    let receivers_ms = args.receivers_latency_ms.unwrap_or(args.latency_ms);
    let mut device = make_device(&args, ip, receivers_ms, &state_file, &renamed_from)?;
    let latency = u64::from(device.rx_latency_ns) * u64::from(rate()) / 1_000_000_000;

    // The rings, in shared memory, and where a desk finds them.
    let (rings, rings_file, rings_thread) = make_rings(&args, latency, &state_dir, &clock, &stop)?;

    // The engine, then the device on the network.
    let ring_sound = Arc::new(sound::RingSound::new(rings, args.rx, args.tx));
    let engine = Arc::new(
        Engine::start(clock.clone(), ring_sound.clone(), rate(), ip).map_err(|e| e.to_string())?,
    );
    let (ev_tx, ev_rx) = std::sync::mpsc::channel();
    let beat = beat_source(&engine, &clock, &ring_sound);
    let clock_status = clock_source(&clock);
    unclash_name(ip, args.ports, &mut device);
    // The name in use ("-2" or not; the start line gave the asked-for one).
    let name_in_use = device.identity.name.clone();
    let latency_in_use_ms = f64::from(device.rx_latency_ns) / 1e6;
    let server = start_server(device, args.ports, ev_tx, beat, clock_status)?;
    // Its goodbyes on a stop (SIGINT, SIGTERM).
    let on_stop = register_goodbyes(&stop, &engine, &server);
    say_on_network(&name_in_use, &args, latency_in_use_ms);

    // Transmit flows the device has (multicast ones kept from before) into the engine.
    let max_fpp = Arc::new(AtomicUsize::new(0));
    let start_tx = tx_starter(&server, &engine, &max_fpp);
    // A multicast flow's group checked and held before it sends (§2.6): another group
    // when someone holds it. On a thread of its own (groups::spawn).
    let (groups, groups_thread) = groups::spawn(server.clone(), ip, start_tx.clone())
        .map_err(|e| format!("the multicast groups' thread: {e}"))?;
    claim_multicast(&server, &groups);
    server.announce();
    // The network's devices read for the Site Manager (R.32 stage 1a): beside being one.
    idn_aoip_device::devices::start(
        ip,
        args.device_name.clone(),
        Ports::block(args.ports).arc,
        state_dir.clone(),
        server.mdns_heard(),
    );

    // IDN: the source and the receiver.
    let mut threads = Vec::new();
    let workers = [clock_thread, rings_thread, groups_thread];
    let in_counts = Arc::new(to_idn::Counts::default());
    let out_counts = Arc::new(from_idn::Counts::default());
    let sh = Shared {
        args: &args,
        ip,
        rings,
        clock: &clock,
        stop: &stop,
        engine: &engine,
        server: &server,
        events: &ev_rx,
        state_file: &state_file,
        in_counts: &in_counts,
        out_counts: &out_counts,
        workers: &workers,
    };
    let publisher = make_publisher(&node, &args)?;
    // The IDN source, kept to say where each of its channels comes from (§A.16).
    let idn_out = start_idn_source(sh, &publisher, &host, latency, &mut threads)?;
    // (Held while it runs: the routes go with it.)
    let idn_receiver = start_idn_receiver(sh, &node, &host, receivers_ms, &max_fpp, &mut threads)?;

    // The receive side.
    let (wake_tx, wake_rx) = std::sync::mpsc::channel();
    threads.push(spawn_subscriber(sh, wake_rx)?);
    let _ = wake_tx.send(());

    // Until stopped or --seconds: the device's events, a line every 10 s.
    let again = watch(
        sh,
        &start_tx,
        &groups,
        &wake_tx,
        &idn_out,
        &idn_receiver,
        &threads,
    );
    finish(sh, on_stop, threads, &rings_file, &state_dir, publisher);
    // Under the Node: started again at once; by hand: said, and ended with a failure.
    if again {
        if idn_common::switches::on("IDN_SUPERVISED") {
            std::process::exit(idn_common::supervisor::AGAIN_NOW);
        }
        return Err("this machine's network card or its address changed: start it again".into());
    }
    Ok(())
}

/// A site clock, the flag that stops following it, and the thread that follows it.
type FollowedClock = (Arc<SiteClock>, Arc<AtomicBool>, std::thread::JoinHandle<()>);

/// The site clock once usable, said where it comes from, and followed until the stop
/// flag returned with it is set, by the thread returned.
fn site_clock() -> Result<FollowedClock, String> {
    let clock = Arc::new(SiteClock::default());
    clock.wait_usable()?;
    match idn_open_protocol::node::clock::ptp_grandmaster() {
        Some(gm) => println!("site clock: PTP, leader {gm}"),
        None => println!(
            "site clock: this machine's own (no PTP leader): the other network's equipment won't line up with it; set the Node's clock-protocol to v1 or v2 as that network's leader speaks"
        ),
    }
    let stop = Arc::new(AtomicBool::new(false));
    let thread = clock.follow(stop.clone()).map_err(|e| e.to_string())?;
    Ok((clock, stop, thread))
}

/// The device as it starts: its identity, channels and latencies, with what it kept,
/// saved once set. The error: what it kept can't be read now.
fn make_device(
    args: &args::Args,
    ip: Ipv4Addr,
    receivers_ms: u32,
    state_file: &std::path::Path,
    renamed_from: &Option<String>,
) -> Result<Device, String> {
    // The device: its identity, channels, latencies; what it kept.
    // A port block set: a second device on this address, its own process ID (and so
    // device ID, §1.1).
    let process_id = args.ports.unwrap_or(0);
    // Its rate, from IDN (§N.40): everything below is made for it.
    clock::set_rate(args.rate);
    let mut device = Device::new(
        Identity::idn(&args.device_name, ip, process_id),
        args.rx,
        args.tx,
    );
    device.format.rate = rate();
    if let Some(w) = args.writers.clone() {
        device.writers = w;
    }
    // The card's own hardware address and speed, as controllers show them (without it
    // Dante Controller showed 00:00:00:00:00:00).
    if let Some(l) = idn_common::net::links().into_iter().find(|l| l.addr == ip) {
        if let Some(m) = l.mac {
            device.identity.mac = m;
        }
        if let Some(s) = l.speed_mbps {
            device.identity.link_mbps = s.min(10_000) as u16;
        }
    }
    device.rx_latency_ns = args.latency_ms * 1_000_000;
    device.tx_latency_ns = receivers_ms * 1_000_000;
    state::started_with_latency(device.rx_latency_ns);
    state::load(state_file, &mut device)
        .map_err(|e| format!("the device's saved state: {e}; not started without it"))?;
    if let Some(old) = renamed_from {
        // The name it is given now, over the one it kept.
        device.identity.name = args.device_name.clone();
        eprintln!(
            "idn-aoip: {old:?} renamed {:?}: its setup kept",
            args.device_name
        );
    }
    let cleaned = state::clean(&mut device);
    if cleaned > 0 {
        eprintln!(
            "idn-aoip: {cleaned} saved name(s) or subscription(s) outside the rules: set back"
        );
    }
    // In use from now on: flows, and the IDN source's time stamps.
    device.active_latency_ns = device.rx_latency_ns;
    // Kept from its first start (its device ID with it).
    if let Err(e) = state::save(state_file, &device) {
        eprintln!("idn-aoip: {e}");
    }
    if let Some(from) = &args.subscribe_from {
        for (i, c) in device.rx.iter_mut().enumerate() {
            c.subscription = Some(Subscription {
                channel: format!("TX {}", i + 1),
                device: from.clone(),
            });
            c.status = status::UNRESOLVED;
        }
        println!("subscribed {} channels from {from:?}", args.rx);
    }
    Ok(device)
}

/// The rings in shared memory, their file for a desk on this machine, and the thread
/// that keeps their sound going.
fn make_rings(
    args: &args::Args,
    latency: u64,
    state_dir: &std::path::Path,
    clock: &Arc<SiteClock>,
    stop: &Arc<AtomicBool>,
) -> Result<
    (
        &'static idn_common::netrings::Rings,
        std::path::PathBuf,
        std::thread::JoinHandle<()>,
    ),
    String,
> {
    let rings: &'static idn_common::netrings::Rings = Box::leak(Box::new(
        idn_common::netrings::Rings::create(args.rx, args.tx, rate(), latency as u32)
            .map_err(|e| format!("the rings' shared memory: {e}"))?,
    ));
    let rings_file = state_dir.join("rings");
    if let Err(e) = idn_common::fsutil::write_private(&rings_file, rings.descriptor().as_bytes()) {
        eprintln!(
            "idn-aoip: {}: {e} (a desk on this machine can't use the device directly)",
            rings_file.display()
        );
    }
    let thread =
        sound::keep(rings, args.rx, clock.clone(), stop.clone()).map_err(|e| e.to_string())?;
    Ok((rings, rings_file, thread))
}

/// The device's beat: whether the clock is usable, its flows' latest packets and its
/// channels' levels.
fn beat_source(
    engine: &Arc<Engine>,
    clock: &Arc<SiteClock>,
    ring_sound: &Arc<sound::RingSound>,
) -> idn_aoip_device::server::BeatSource {
    let beat_engine = engine.clone();
    let beat_clock = clock.clone();
    let beat_sound = ring_sound.clone();
    Arc::new(move || {
        let usable = beat_clock.followed();
        // (Room for them before the engine's lock.)
        let mut slots: Vec<u32> = Vec::with_capacity(256);
        slots.extend(
            beat_engine
                .rx
                .lock_ok()
                .values()
                .map(|r| r.most_late.swap(0, Ordering::Relaxed) as u32),
        );
        let (tx_levels, rx_levels) = beat_sound.take_levels();
        Beat {
            clock_ppb: usable.then_some(0),
            tx_levels,
            rx_levels,
            rx_latency: (!slots.is_empty()).then_some((rate(), slots)),
        }
    })
}

/// The clock's state for the device: whether it is usable, and its leader.
fn clock_source(clock: &Arc<SiteClock>) -> idn_aoip_device::server::ClockSource {
    let leader_clock = clock.clone();
    Arc::new(move || {
        let usable = leader_clock.followed();
        let leader = (*leader_clock.leader.read().ok()?)?;
        Some((usable, 0, leader))
    })
}

/// The device's name, with "-2" when another device on the network answers for it.
fn unclash_name(ip: Ipv4Addr, ports: Option<u16>, device: &mut Device) {
    // A name another device on the network already answers for (two machines from one
    // image, a device of that name): this one takes "-2" and says so.
    if idn_aoip_device::mdns::resolve(
        ip,
        &device.identity.name,
        "_netaudio-arc",
        Duration::from_millis(600),
    )
    .is_some_and(|r| r.addr != std::net::SocketAddr::from((ip, Ports::block(ports).arc)))
    {
        let base: String = device.identity.name.chars().take(29).collect();
        let next = format!("{base}-2");
        eprintln!(
            "idn-aoip: the name {:?} is another device's on this network: {next:?} instead",
            device.identity.name
        );
        state::clash_name(&device.identity.name, &next);
        device.identity.name = next;
    }
}

/// The device on the network, with this program's version.
fn start_server(
    device: Device,
    ports: Option<u16>,
    ev_tx: std::sync::mpsc::Sender<Event>,
    beat: idn_aoip_device::server::BeatSource,
    clock_status: idn_aoip_device::server::ClockSource,
) -> Result<Arc<Server>, String> {
    let version = env!("CARGO_PKG_VERSION")
        .split('.')
        .map(|p| p.parse::<u16>().unwrap_or(0))
        .collect::<Vec<_>>();
    let server = Arc::new(
        Server::start(
            device,
            Ports::block(ports),
            ev_tx,
            beat,
            clock_status,
            (
                *version.first().unwrap_or(&0) as u8,
                *version.get(1).unwrap_or(&0) as u8,
                *version.get(2).unwrap_or(&0),
            ),
        )
        .map_err(|e| format!("the device on the network: {e}"))?,
    );
    Ok(server)
}

/// On a stop: the stop flag set, the flows stopped and the device's goodbyes said.
fn register_goodbyes(
    stop: &Arc<AtomicBool>,
    engine: &Arc<Engine>,
    server: &Arc<Server>,
) -> idn_open_protocol::shutdown::Registration {
    let (st, en, sv) = (stop.clone(), engine.clone(), server.clone());
    idn_open_protocol::shutdown::register(move || {
        st.store(true, Ordering::Relaxed);
        // Before the goodbyes, which take up to a second: nothing writes the rings any
        // more, and the flows sent their last 0.7 s again.
        en.stop();
        sv.shutdown();
    })
}

/// The start line: the name, channels, latency and rate on the network.
fn say_on_network(name_in_use: &str, args: &args::Args, latency_in_use_ms: f64) {
    println!(
        "on the network as {:?}: {} channels in, {} out, {} ms latency, {} Hz",
        name_in_use,
        args.rx,
        args.tx,
        latency_in_use_ms,
        rate()
    );
}

/// Starts the device's transmit flow `i` in the engine (a multicast one once its group
/// is held).
fn tx_starter(
    server: &Arc<Server>,
    engine: &Arc<Engine>,
    max_fpp: &Arc<AtomicUsize>,
) -> impl Fn(usize) + Clone + Send + 'static {
    let (server, engine, max_fpp) = (server.clone(), engine.clone(), max_fpp.clone());
    move |i: usize| {
        let d = server.device.lock_ok();
        let Some(f) = d.tx_flows.flows.get(i).and_then(|f| f.as_ref()) else {
            return;
        };
        // (A multicast flow sends once its group is checked and held: started then.)
        if f.multicast && !f.held {
            return;
        }
        max_fpp.fetch_max(usize::from(f.fpp), Ordering::Release);
        // (Made before the engine's lock, one it replaces let go after it.)
        let run = TxRun::new(
            SocketAddr::from(f.to),
            f.channels.clone(),
            f.bytes,
            f.fpp,
            f.multicast,
        );
        let old = engine.tx.lock_ok().insert((i + 1) as u16, run);
        drop(old);
    }
}

/// The groups of the multicast flows the device kept, asked for.
fn claim_multicast(server: &Server, groups: &std::sync::mpsc::Sender<groups::Ask>) {
    let multicast: Vec<usize> = server
        .device
        .lock_ok()
        .tx_flows
        .flows
        .iter()
        .enumerate()
        .filter_map(|(i, f)| f.as_ref().filter(|f| f.multicast).map(|_| i))
        .collect();
    for i in multicast {
        let _ = groups.send(groups::Ask::Claim((i + 1) as u16));
    }
}

/// The IDN source's publisher, when the device has channels in.
fn make_publisher(node: &Node, args: &args::Args) -> Result<Option<Publisher>, String> {
    if args.rx > 0 {
        // With the machine's site identity, as the desk's and the plugins' sources (lab
        // round: published without it, the site's own machines didn't see the
        // source, and a pool input's IDN route found "no source").
        let cfg = PublisherConfig {
            secure: Some(node.secure_config()),
            link: Some(node.link_config()),
            discovery_server: node
                .status()
                .ok()
                .and_then(|s| s.attr("server").map(str::to_owned))
                .filter(|s| !s.is_empty()),
            ..Default::default()
        };
        Ok(Some(
            Publisher::new(cfg).map_err(|e| format!("publisher: {e}"))?,
        ))
    } else {
        Ok(None)
    }
}

/// The IDN source and its thread, when there is a publisher.
fn start_idn_source(
    sh: Shared,
    publisher: &Option<Publisher>,
    host: &str,
    latency: u64,
    threads: &mut Vec<std::thread::JoinHandle<()>>,
) -> Result<Option<Arc<Output>>, String> {
    let Shared {
        args,
        rings,
        clock,
        stop,
        engine,
        server,
        in_counts,
        ..
    } = sh;
    let mut idn_out: Option<Arc<Output>> = None;
    if let Some(p) = publisher {
        let out = Arc::new(
            Output::new(p, OutputConfig::new(&args.name)).map_err(|e| format!("output: {e}"))?,
        );
        out.set_audio_origin(&state::origin(&server.device.lock_ok().clone()));
        idn_out = Some(out.clone());
        threads.push(
            to_idn::spawn(
                rings,
                args.rx,
                out,
                latency,
                engine.rx.clone(),
                clock.clone(),
                stop.clone(),
                in_counts.clone(),
            )
            .map_err(|e| e.to_string())?,
        );
        println!("into IDN as the source \"{host} ({})\"", args.name);
    }
    Ok(idn_out)
}

/// The routable IDN receiver and the thread that writes its mix into the rings, when
/// the device has channels out.
fn start_idn_receiver(
    sh: Shared,
    node: &Arc<Node>,
    host: &str,
    receivers_ms: u32,
    max_fpp: &Arc<AtomicUsize>,
    threads: &mut Vec<std::thread::JoinHandle<()>>,
) -> Result<Option<IdnReceiver>, String> {
    let Shared {
        args,
        rings,
        clock,
        stop,
        out_counts,
        ..
    } = sh;
    let mut idn_receiver = None;
    if args.tx > 0 {
        let receivers_latency = (receivers_ms * rate() / 1000) as usize;
        let lead = from_idn::lead(0);
        let mixer = Mixer::new(rate(), args.tx as u16, host);
        mixer.set_output_delay(from_idn::output_delay(lead, receivers_latency));
        let floor = Arc::new(AtomicU32::new(from_idn::lane_floor_ms(
            lead,
            receivers_latency,
        )));
        idn_receiver = Some(from_idn::receiver(
            node,
            &args.name,
            args.tx as u16,
            &mixer,
            floor.clone(),
        )?);
        threads.push(
            from_idn::spawn(
                rings,
                mixer,
                from_idn::Writer {
                    clock: clock.clone(),
                    stop: stop.clone(),
                    counts: out_counts.clone(),
                    max_fpp: max_fpp.clone(),
                    tx: args.tx,
                    receivers_latency,
                    floor,
                },
            )
            .map_err(|e| e.to_string())?,
        );
        println!(
            "from IDN: the receiver {:?} in the routing matrix",
            args.name
        );
    }
    Ok(idn_receiver)
}

/// The thread that follows the device's subscriptions, woken by `wake_rx`.
fn spawn_subscriber(
    sh: Shared,
    wake_rx: std::sync::mpsc::Receiver<()>,
) -> Result<std::thread::JoinHandle<()>, String> {
    let sub = subscriber::Subscriber {
        server: sh.server.clone(),
        engine: sh.engine.clone(),
        ip: sh.ip,
        stop: sh.stop.clone(),
    };
    std::thread::Builder::new()
        .name("idn-aoip-subscribe".into())
        .spawn(move || sub.run(wake_rx))
        .map_err(|e| e.to_string())
}

/// The device's events until stopped, `--seconds` up, a thread ended or the address
/// gone, a line every 10 s: true when it should start again on a new address.
fn watch(
    sh: Shared,
    start_tx: &impl Fn(usize),
    groups: &std::sync::mpsc::Sender<groups::Ask>,
    wake_tx: &std::sync::mpsc::Sender<()>,
    idn_out: &Option<Arc<Output>>,
    idn_receiver: &Option<IdnReceiver>,
    threads: &[std::thread::JoinHandle<()>],
) -> bool {
    let Shared {
        args,
        ip,
        engine,
        server,
        stop,
        events: ev_rx,
        state_file,
        out_counts,
        workers,
        ..
    } = sh;
    let started = Instant::now();
    // The address it chose itself gone from the machine (DHCP gave another): started again
    // on the new one (it stayed on the old address, not listed). An
    // address given with --interface is kept: it is the person's choice. A card out and in
    // again with the same address: started again on it, given or not.
    let mut address_gone: u32 = 0;
    let mut again = false;
    // The card it runs on, by its MAC and name: the new address is looked for on it alone
    // (a pulled cable restarted it on Wi-Fi or a container bridge, for good).
    let card = address::Card::of(ip);
    let mut next = Instant::now() + Duration::from_secs(10);
    let mut save_due: Option<Instant> = None;
    // Why the last save failed, as said.
    let mut save_said: Option<String> = None;
    // The routes the desk's channels leave out, as last said (R.33; `None`: no desk).
    let mut routes_said: Option<Vec<idn_open_protocol::node::routing::Route>> = None;
    let mut out_said = from_idn::Said::default();
    while !stop.load(Ordering::Relaxed) {
        match ev_rx.recv_timeout(Duration::from_millis(200)) {
            Ok(ev) => on_event(ev, start_tx, engine, groups, wake_tx, &mut save_due),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(_) => break,
        }
        // Flows whose receiver went quiet (no keepalives for 4 s): their numbers free in
        // the device too, and off the flow pages.
        expire_flows(engine, server);
        // A route to a channel the desk has is left out while it does: said once each time
        // that list changes (not each block).
        out_said.say(out_counts, args.tx);
        say_routes(idn_receiver, out_counts, &mut routes_said);
        if save_due.is_some_and(|t| Instant::now() >= t) {
            save_due = save_with_origin(server, state_file, idn_out, &mut save_said)
                .then(|| Instant::now() + SAVE_AGAIN);
        }
        if args
            .seconds
            .is_some_and(|s| started.elapsed() >= Duration::from_secs(s))
        {
            break;
        }
        if let Some(name) = server.dead() {
            eprintln!("idn-aoip: the thread {name:?} ended; stopping");
            break;
        }
        if let Some(name) = engine.dead() {
            eprintln!("idn-aoip: the thread {name:?} ended; stopping");
            break;
        }
        if let Some(t) = threads.iter().chain(workers).find(|t| t.is_finished())
            && !stop.load(Ordering::Relaxed)
        {
            eprintln!(
                "idn-aoip: the thread {:?} ended; stopping",
                t.thread().name().unwrap_or("?")
            );
            break;
        }
        if Instant::now() >= next {
            // (From now: after a stall the looks don't come back to back.)
            next = Instant::now() + Duration::from_secs(10);
            if let Some(card) = &card {
                let change = card.changed(ip, args.interface.is_some());
                address_gone = if change.is_some() {
                    address_gone + 1
                } else {
                    0
                };
                // At two looks in a row (10–20 s): not a moment's flap.
                if address_gone >= 2 {
                    match change {
                        Some(address::Change::Replugged) => eprintln!(
                            "idn-aoip: the network card with {ip} was away and is back; starting again on it"
                        ),
                        _ => eprintln!(
                            "idn-aoip: this machine's address {ip} is gone; starting again on its new one"
                        ),
                    }
                    again = true;
                    break;
                }
            }
            say_status(sh, started);
        }
    }
    again
}

/// One of the device's events: a flow started, changed or stopped, or a change kept
/// (saved soon after).
fn on_event(
    ev: Event,
    start_tx: &impl Fn(usize),
    engine: &Engine,
    groups: &std::sync::mpsc::Sender<groups::Ask>,
    wake_tx: &std::sync::mpsc::Sender<()>,
    save_due: &mut Option<Instant>,
) {
    match ev {
        Event::Flow(FlowEvent::Started(i) | FlowEvent::Changed(i)) => start_tx(i),
        Event::Flow(FlowEvent::Stopped(i)) => {
            engine.tx.lock_ok().remove(&((i + 1) as u16));
        }
        Event::Changed(c) => {
            use idn_aoip_device::arc::Change;
            match c {
                Change::FlowCreated(n) => {
                    let _ = groups.send(groups::Ask::Claim(n));
                }
                Change::FlowDeleted(n) => {
                    engine.tx.lock_ok().remove(&n);
                    let _ = groups.send(groups::Ask::Release(n));
                }
                Change::Subscription(_) => {
                    let _ = wake_tx.send(());
                }
                Change::Latency(ns) => println!(
                    "receive latency set to {:.1} ms: kept, used from the next start",
                    f64::from(ns) / 1e6
                ),
                _ => {}
            }
            *save_due = Some(Instant::now() + Duration::from_millis(500));
        }
    }
}

/// The engine's expired flows freed in the device, but for those set up again.
fn expire_flows(engine: &Engine, server: &Server) {
    for (n, to) in engine.take_expired() {
        // Set up again by its receiver before this saw it expire (it is in the engine
        // again, to the same address): the new flow, kept (its entry
        // was freed while the engine sent it, and the number given to another).
        if engine.tx.lock_ok().get(&n).is_some_and(|f| f.to == to) {
            continue;
        }
        if server.device.lock_ok().tx_flows.expired(n, to) {
            println!("flow {n} to {to}: no keepalives for 4 s; stopped");
        }
    }
}

/// The routes the desk's channels leave out, said when that list changes.
fn say_routes(
    idn_receiver: &Option<IdnReceiver>,
    out_counts: &from_idn::Counts,
    routes_said: &mut Option<Vec<idn_open_protocol::node::routing::Route>>,
) {
    if let Some((_, rx)) = idn_receiver {
        match idn_common::netrings::Claim::of_word(out_counts.desk.load(Ordering::Relaxed)) {
            None => *routes_said = None,
            Some(k) => {
                let now = from_idn::routes_taken(&rx.routes(), Some(k));
                let changed = match &*routes_said {
                    None => !now.is_empty(),
                    Some(was) => *was != now,
                };
                if changed {
                    println!("{}", from_idn::routes_taken_line(&now));
                }
                *routes_said = Some(now);
            }
        }
    }
}

/// A save that failed is tried again after this long.
const SAVE_AGAIN: Duration = Duration::from_secs(30);

/// The device saved, and the IDN source's origin set from it. True when the save failed and
/// is to be tried again: why is said once per reason (`said`).
fn save_with_origin(
    server: &Server,
    state_file: &std::path::Path,
    idn_out: &Option<Arc<Output>>,
    said: &mut Option<String>,
) -> bool {
    // A copy saved: the device isn't held while the disk writes.
    let copy = server.device.lock_ok().clone();
    let failed = state::save(state_file, &copy).err();
    let again = failed.is_some();
    if failed != *said {
        match &failed {
            Some(e) => eprintln!(
                "idn-aoip: {e}; tried again every {} s",
                SAVE_AGAIN.as_secs()
            ),
            None => println!("the device's settings are saved again"),
        }
        *said = failed;
    }
    // Its subscriptions may have changed: the IDN source's origin with them.
    if let Some(o) = idn_out {
        o.set_audio_origin(&state::origin(&copy));
    }
    again
}

/// The line every 10 s: blocks, skips and peaks each way, packets, flows and the clock.
fn say_status(sh: Shared, started: Instant) {
    let Shared {
        args,
        clock,
        engine,
        in_counts,
        out_counts,
        ..
    } = sh;
    let take = |a: &AtomicU32| {
        let p = f32::from_bits(a.swap(0, Ordering::Relaxed));
        if p > 0.0 {
            format!("{:.1} dBFS", 20.0 * p.log10())
        } else {
            "silent".into()
        }
    };
    let c = &engine.counts;
    // (Counted before the line is written, each lock let go at once: as arguments of the
    // `println!` both were held until it was out, and a blocked output stopped the sound.)
    let flows_in = engine.rx.lock_ok().len();
    let flows_out = engine.tx.lock_ok().len();
    println!(
        "{:5.0} s: in {} blocks ({} skips, peak {}), out {} blocks ({} skips, {} late, peak {}), packets {} sent {} received {} dropped, {} flows in {} out, clock {}{}",
        started.elapsed().as_secs_f64(),
        in_counts.blocks.load(Ordering::Relaxed),
        in_counts.skipped.load(Ordering::Relaxed),
        take(&in_counts.peak),
        out_counts.blocks.load(Ordering::Relaxed),
        out_counts.skipped.load(Ordering::Relaxed),
        out_counts.late.load(Ordering::Relaxed),
        take(&out_counts.peak),
        c.sent.load(Ordering::Relaxed),
        c.received.load(Ordering::Relaxed),
        c.dropped.load(Ordering::Relaxed),
        flows_in,
        flows_out,
        clock.state(),
        // The desk in the rings (R.33): the transmit channels it has.
        match idn_common::netrings::Claim::of_word(out_counts.desk.load(Ordering::Relaxed)) {
            Some(k) => format!(", the desk on TX {k} of {}", args.tx),
            None => String::new(),
        },
    );
}

/// Stopped: its flows ended, the device saved and gone from the network, its threads waited for, its
/// files taken away and the publisher dropped.
fn finish(
    sh: Shared,
    on_stop: idn_open_protocol::shutdown::Registration,
    threads: Vec<std::thread::JoinHandle<()>>,
    rings_file: &std::path::Path,
    state_dir: &std::path::Path,
    publisher: Option<Publisher>,
) {
    let Shared {
        stop,
        engine,
        server,
        state_file,
        ..
    } = sh;
    stop.store(true, Ordering::Relaxed);
    // First of all: with the rings no longer written, the flows sent their last 0.7 s again.
    engine.stop();
    {
        // A copy saved: the device isn't held while the disk writes.
        let copy = server.device.lock_ok().clone();
        if let Err(e) = state::save(state_file, &copy) {
            eprintln!("idn-aoip: {e}");
        }
    }
    server.shutdown();
    drop(on_stop);
    for t in threads {
        let _ = t.join();
    }
    let _ = std::fs::remove_file(rings_file);
    // Its list of the network goes with it.
    let _ = std::fs::remove_file(state_dir.join("devices.xml"));
    drop(publisher);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `--help` and a bad option answer from the arguments given, as the program does
    /// (0 and 2), without starting anything.
    #[test]
    fn help_and_a_bad_option_end_as_the_program_does() {
        let code = |a: &str| format!("{:?}", main_with([a.to_owned()]));
        assert_eq!(code("--help"), format!("{:?}", ExitCode::SUCCESS));
        assert_eq!(code("--bogus"), format!("{:?}", ExitCode::from(2)));
    }
}
