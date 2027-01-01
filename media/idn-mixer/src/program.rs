//! `idn mixer`: the virtual mixing desk as a program (spec/extensions/idn-mixer.md §M.1),
//! with an HTTP/JSON API and push channel on this machine (and, with a password, on the
//! network). No UI of its own: the UI is the client's.
//!
//!   idn mixer [--name NAME] [--channels N] [--port N] [--no-node]
//!             [--lan-password - | --lan-password-env VAR] [--lan-port N] [--no-lan]

use crate::{Console, ConsoleConfig};
use idn_web::{self as web, Handler, PasswordGate, Request, Response, serve};
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

const USAGE: &str = "\
usage: idn mixer [--name NAME] [--channels N] [--inputs N] [--outputs N] [--port N] [--block 32|64|128|256] [--rate 44100|48000|96000] [--no-node]
                 [--lan-password - | --lan-password-env VAR] [--lan-port N] [--no-lan]
                 [--card-in DEVICE [--card-in-channels N] [--card-in-first CH]]
                 [--card-out DEVICE] [--list-cards] [--surface MIDI-PORT] [--list-midi]
                 [--x32 ADDRESS|auto]
                 [--network-audio DEVICE [--network-audio-first CH] [--network-audio-outputs N]]
                 [--osc PORT] [--osc-allow IP,IP…]
                 [--recordings DIR] [--library DIR] [--tracks DIR] [--iem-port N | --no-iem-net] [--iem-interface IPV4]
       idn mixer --offline RECORDING-FOLDER [--state DIR] [--exports DIR] [--library DIR]
                 [--card-out DEVICE] [--mix NAME] [--edit NAME] [--mirror] [--port N] [--lan-port N] [--name NAME] [--block N]

  A mixing desk on the IDN routing matrix: the routable receiver NAME (default \"Mixer\")
  on this machine's IDN Node with --inputs desk inputs (default 64), patched to N
  processing channels (default 32; a channel whose input nothing is routed to is parked)
  with trim, delay, filters, gate, EQ, compressor, limiter, fader, pan and sends; a main
  bus, 16 aux buses, eight groups, eight matrix mixes, eight effects and the headphones (solo and
  listen), patched to --outputs channels (default 64) of the source NAME, which the
  routing matrix routes onward.
  CLAP and VST3 plugins go on channels and buses as inserts; they run in the helper
  program idn-plugin-host (next to this one), started again if a plugin crashes it.
  With no Node answering in 10 s, the desk runs but its outputs take no receiver: they
  would be unencrypted. --no-node: no Node is asked, and they are.
  Its API is on http://127.0.0.1:PORT/api/v1/ (default 29214; the push channel
  GET /api/v1/events, a WebSocket); it has no UI of its own. With a password (8
  characters at least, a shorter one refused with a message; read from standard input with --lan-password -, or from the environment variable VAR) also
  on the network over HTTPS (port 29215); on a machine in a site, that port opens
  without a password too and takes the Site Manager's tokens (Authorization: Bearer
  idn1…; read-only or full control); --no-lan keeps it closed. Every change (API, OSC,
  surface, cues) is written in audit.jsonl in the state directory (GET /api/v1/audit).
  --rate: the desk's sample rate (default: its own from Setup, else the machine's, else
  48000; §N.40).
  --block: samples a block, 32 (0.67 ms), 64 (1.33 ms), 128 (2.67 ms, the default;
  IDN_DESK_BLOCK sets a machine's) or 256 (5.33 ms: heavy plugin chains, slower PCs);
  smaller is lower latency and more CPU; without it, as the desk's Setup last chose.
  --card-in: a sound card's inputs straight onto the desk, from channel CH (default 1);
  --card-out: the desk's outputs on a sound card, in order (a stereo card: the main mix).
  DEVICE is a name from --list-cards, \"default\", or \"x32\" (a Behringer X32's X-USB
  card: --card-in x32 --card-out x32 takes its 32 channels each way). The desk's clock
  follows site time (PTP), else the card (--card-in's), else its own.
  --x32: the X32 whose preamps the desk controls over Ethernet (gain, 48 V, X32 polarity;
  OSC on UDP 10023): its IP address or host name, or \"auto\" (the first found on the
  LAN); kept as the desk's setting. A channel taking one of the X32's USB channels
  (--card-in x32) then shows and sets the preamp behind it.
  --network-audio: a network-audio device on this machine (idn-aoip's --device-name) as
  the desk's sound card, for mixing live: its receive channels straight onto the desk
  from channel CH (default 1), the desk's outputs on its transmit channels in order, with
  no buffer between (the desk and the device count the same site clock). The desk has
  only the transmit channels its outputs go on (its first N outputs with
  --network-audio-outputs N, else as many as both have): IDN's routes to the device keep
  playing on the others. Not with a sound card (--card-in, --card-out): the desk has one
  clock.
  --surface: a Mackie Control
  surface on the MIDI ports whose names contain MIDI-PORT (see --list-midi).
  --osc: OSC control on UDP PORT (all interfaces; no password, so a trusted network or
  --osc-allow the only senders listened to).
  --recordings: the desk's own folder for multitrack recordings (default: recordings in
  the state directory).
  --library: the media library's root folder on this machine (default: the IDN Node's
  media folder when it is the site's library); recordings go in its Recordings unless
  the desk's recordings_place is \"folder\".
  --tracks: the track player's tracks, a folder each (default: tracks in the state
  directory).
  --offline: an offline desk on a recording's folder: it plays the recording through its
  channels on the settings saved with it, and makes exports (--exports: their folder on
  this machine, outside the media library; default: exports in its state folder;
  --library: the media library's root folder, whose Exports they are stored in when
  asked). --mix: the mix version it opens (its
  own mix over the recording's moves: where the recording has it, else a new one kept on
  this machine only, in its state folder; a recording still being made is always mixed
  in one, \"follow\" when none is named). --edit: the edit list it opens (§M.37: cuts,
  moves and fades of the recording, its files never changed; where the recording has it,
  else none: edit_open with a store makes one). --mirror: the folder is a mirror this
  machine's Node keeps of a recording in the site's library: the Node is asked before an
  edit list is made (none is made of a name the library has, or another machine has
  open). It takes no inputs and sends nothing to the
  network but the output endpoints it is given. Its own state folder (--state; default:
  offline in the desk's), and its own ports beside a live desk (API 29226, network
  29227) unless --port and --lan-port give others. In a site, its network port takes the site's tokens.
  --iem-port: the UDP port phones take the IEM flow on (§M.26; default 29224, the
  network desk's 29225; taken, another free one, as GET /api/v1/iem says); --no-iem-net:
  no Opus flow for phones (the IEM source for wired listeners stays).
  --iem-interface: the local IPv4 address whose interface the phones' multicast copy
  leaves by (default: the IDN Node's interface, else the one towards the Site Manager,
  else the default route's; a machine on a LAN and an overlay sends on the LAN).
  Its failures (sources lost, a backup input taking over, plugins, the recorder, the X32,
  the sound card, the DSP over its time, IEM phones dropped) are typed events on the push
  channel and in the Site Manager's log; GET /api/v1/events/recent lists the newest.";

/// Where snapshots and the network API's certificate are kept. A desk in a network audio
/// device's channels (the Node's network desk) keeps its own, beside the session desk's
/// (run under one account, each saved over the other's desk).
fn state_dir(network: bool) -> std::path::PathBuf {
    let root = idn_common::paths::program_dir("mixer");
    if network { root.join("network") } else { root }
}

/// The offline desk's own state folder (§M.33): never a live desk's.
fn offline_state_dir() -> std::path::PathBuf {
    idn_common::paths::program_dir("mixer").join("offline")
}

/// What the command line asked for (the desk's own settings in `cfg`, the program's
/// beside them).
struct Args {
    cfg: ConsoleConfig,
    /// `--channels` was given (else the count set from the desk wins, §M.28).
    channels_given: bool,
    /// The API's port on this machine.
    port: u16,
    use_node: bool,
    /// `--no-node`: no Node asked, so nothing encrypted (an offline desk has no `use_node`
    /// either, but takes the site's encryption for its endpoints).
    no_node: bool,
    /// The recording's folder an offline desk starts on (`--offline`).
    offline: Option<std::path::PathBuf>,
    /// The state folder given (`--state`).
    state: Option<std::path::PathBuf>,
    /// An offline desk's mix version (`--mix`).
    mix: Option<String>,
    /// An offline desk's edit list (`--edit`).
    edit: Option<String>,
    /// An offline desk's recording is a mirror its Node keeps (`--mirror`).
    mirror: bool,
    lan_password: Option<String>,
    lan_port: u16,
    no_lan: bool,
    surface: Option<String>,
    iem_port: Option<u16>,
    no_iem: bool,
    osc: Option<u16>,
    osc_allow: Vec<std::net::IpAddr>,
}

/// Reads the command line. `None`: it was answered already (`--help`, `--version`,
/// `--list-cards`, `--list-midi`), nothing to start. Bad or missing values print the
/// usage and end the program.
fn parse_args() -> Option<Args> {
    let mut a = Args {
        cfg: ConsoleConfig::default(),
        channels_given: false,
        port: idn_common::ports::DESK,
        use_node: true,
        no_node: false,
        offline: None,
        state: None,
        mix: None,
        edit: None,
        mirror: false,
        lan_password: None,
        lan_port: idn_common::ports::DESK_LAN,
        no_lan: false,
        surface: None,
        iem_port: None,
        no_iem: false,
        osc: None,
        osc_allow: Vec::new(),
    };
    let (mut port, mut lan_port) = (None, None);
    let cfg = &mut a.cfg;
    // (Bad or missing values print the usage and stop; `--version` answers.)
    let mut it = idn_open_protocol::cli::Args::new(USAGE);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--name" => cfg.name = it.value::<String>(&arg),
            "--channels" => {
                cfg.channels = it.value(&arg);
                a.channels_given = true;
            }
            "--inputs" => cfg.inputs = it.value(&arg),
            "--outputs" => cfg.outputs = it.value(&arg),
            "--port" => port = Some(it.value(&arg)),
            // The desk's sample rate (§N.40): asked for (wins over its saved one), or the
            // machine's as its Node gave it (a Node service starts again on a new one).
            "--rate" => match idn_open_protocol::node::rate::parse(&it.value::<String>(&arg)) {
                Some(r) => cfg.rate = Some(r),
                None => {
                    idn_common::err_line!("idn-mixer: --rate: 44100, 48000 or 96000");
                    idn_common::log::exit(2);
                }
            },
            "--machine-rate" => {
                cfg.machine_rate = idn_open_protocol::node::rate::parse(&it.value::<String>(&arg))
            }
            "--block" => {
                let b: usize = it.value(&arg);
                if !crate::desk::BLOCKS.contains(&b) {
                    idn_common::err_line!("idn-mixer: --block: 32, 64, 128 or 256 samples");
                    idn_common::log::exit(2);
                }
                cfg.block = Some(b);
            }
            "--no-node" => {
                a.use_node = false;
                a.no_node = true;
            }
            "--recordings" => cfg.recordings = Some(it.value::<String>(&arg).into()),
            "--library" => cfg.library = Some(it.value::<String>(&arg).into()),
            "--tracks" => cfg.tracks = Some(it.value::<String>(&arg).into()),
            // An offline desk on a recording's folder (§M.33): no Node, nothing sent.
            "--offline" => {
                a.offline = Some(it.value::<String>(&arg).into());
                a.use_node = false;
                a.no_iem = true;
            }
            "--state" => a.state = Some(it.value::<String>(&arg).into()),
            "--mix" => a.mix = Some(it.value::<String>(&arg)),
            "--edit" => a.edit = Some(it.value::<String>(&arg)),
            "--mirror" => a.mirror = true,
            "--exports" => cfg.exports = Some(it.value::<String>(&arg).into()),
            "--iem-port" => a.iem_port = Some(it.value(&arg)),
            "--no-iem-net" => a.no_iem = true,
            "--iem-interface" => cfg.iem.interface = Some(it.value(&arg)),
            "--card-in" => {
                let d = it.value::<String>(&arg);
                cfg.card_in.get_or_insert_with(Default::default).device =
                    (d != "default").then_some(d);
            }
            // (A bad count printed the usage as every number does: it was taken as all the
            // card's channels without a word.)
            "--card-in-channels" => {
                cfg.card_in.get_or_insert_with(Default::default).channels =
                    Some(it.value::<u16>(&arg))
            }
            "--card-in-first" => {
                cfg.card_in.get_or_insert_with(Default::default).first =
                    it.value::<usize>(&arg).max(1) - 1
            }
            "--x32" => cfg.x32 = Some(it.value::<String>(&arg)),
            "--card-out" => {
                let d = it.value::<String>(&arg);
                cfg.card_out = Some(crate::card::CardOut {
                    device: (d != "default").then_some(d),
                });
            }
            "--network-audio" => {
                cfg.network_audio
                    .get_or_insert_with(Default::default)
                    .device = it.value::<String>(&arg)
            }
            "--network-audio-first" => {
                cfg.network_audio.get_or_insert_with(Default::default).first =
                    it.value::<usize>(&arg).max(1) - 1
            }
            "--network-audio-outputs" => {
                cfg.network_audio
                    .get_or_insert_with(Default::default)
                    .outputs = Some(it.value::<usize>(&arg))
                    .filter(|&n| n > 0)
                    .or_else(|| {
                        idn_common::err_line!(
                            "idn-mixer: --network-audio-outputs N: 1 or more\n{USAGE}"
                        );
                        idn_common::log::exit(2)
                    })
            }
            "--surface" => a.surface = Some(it.value::<String>(&arg)),
            "--osc" => {
                a.osc = Some(it.value::<String>(&arg).parse().unwrap_or_else(|_| {
                    idn_common::err_line!("idn-mixer: --osc PORT\n{USAGE}");
                    idn_common::log::exit(2)
                }))
            }
            "--osc-allow" => {
                for ip in it
                    .value::<String>(&arg)
                    .split(',')
                    .filter(|ip| !ip.trim().is_empty())
                {
                    a.osc_allow.push(ip.trim().parse().unwrap_or_else(|_| {
                        idn_common::err_line!(
                            "idn-mixer: --osc-allow: {ip:?} is not an IP address"
                        );
                        idn_common::log::exit(2)
                    }));
                }
            }
            "--list-midi" => {
                list_midi();
                return None;
            }
            "--list-cards" => {
                list_cards();
                return None;
            }
            "--lan-port" => lan_port = Some(it.value(&arg)),
            "--no-lan" => a.no_lan = true,
            "--lan-password" => {
                a.lan_password = Some(
                    web::lan::password_arg(&it.value::<String>(&arg)).unwrap_or_else(|e| {
                        idn_common::err_line!("idn-mixer: {e}");
                        idn_common::log::exit(2)
                    }),
                )
            }
            "--lan-password-env" => {
                let var = it.value::<String>(&arg);
                // Said when it isn't there (the desk started without a
                // password, the network port closed, and nothing said why). Its value is
                // never printed.
                a.lan_password = match std::env::var(&var) {
                    Ok(p) => Some(p),
                    Err(std::env::VarError::NotPresent) => {
                        idn_common::err_line!(
                            "idn-mixer: --lan-password-env: {var} is not set: no password"
                        );
                        None
                    }
                    Err(std::env::VarError::NotUnicode(_)) => {
                        idn_common::err_line!(
                            "idn-mixer: --lan-password-env: {var} is not text: no password"
                        );
                        None
                    }
                };
            }
            "-h" | "--help" => {
                println!("{USAGE}");
                return None;
            }
            "--version" => {
                println!(
                    "idn-mixer {} - {}",
                    env!("CARGO_PKG_VERSION"),
                    idn_open_protocol::build_line()
                );
                return None;
            }
            other => {
                idn_common::err_line!("idn-mixer: unknown argument {other:?}\n{USAGE}");
                idn_common::log::exit(2)
            }
        }
    }
    one_clock(&a.cfg);
    (a.port, a.lan_port) = ports(port, lan_port, a.offline.is_some());
    Some(a)
}

/// The API's port on this machine and the network's: those given, whichever they are (an
/// offline desk given the live desk's own port took another without a word), else the live
/// desk's, or an offline desk's own beside it.
fn ports(port: Option<u16>, lan_port: Option<u16>, offline: bool) -> (u16, u16) {
    use idn_common::ports::{DESK, DESK_LAN, OFFLINE_DESK, OFFLINE_DESK_LAN};
    let (own, own_lan) = if offline {
        (OFFLINE_DESK, OFFLINE_DESK_LAN)
    } else {
        (DESK, DESK_LAN)
    };
    (port.unwrap_or(own), lan_port.unwrap_or(own_lan))
}

/// `--list-midi`: the MIDI ports a surface can be on.
fn list_midi() {
    match crate::surface::ports() {
        Ok((i, o)) => {
            i.iter().for_each(|p| println!("in   {p}"));
            o.iter().for_each(|p| println!("out  {p}"));
        }
        Err(e) => idn_common::err_line!("idn-mixer: {e}"),
    }
}

/// `--list-cards`: the sound cards, an X32's said with the flags that take it whole.
fn list_cards() {
    match idn_audio::devices() {
        Ok(list) => {
            for d in list {
                let io = |s: &Option<idn_audio::StreamInfo>, def: bool, what: &str| {
                    s.as_ref()
                        .map(|s| {
                            format!(
                                " {what} {} ch{}",
                                s.channels,
                                if def { " (default)" } else { "" }
                            )
                        })
                        .unwrap_or_default()
                };
                // An X32 (R.27): said, with the flags that take it whole.
                let x32 = if idn_audio::is_x32(&d.name) || idn_audio::is_x32(&d.id) {
                    "  <- X32 / X-USB: --card-in x32 --card-out x32 (32 in, 32 out)"
                } else {
                    ""
                };
                println!(
                    "{}  [{}]{}{}{x32}",
                    d.name,
                    d.id,
                    io(&d.input, d.default_input, "in"),
                    io(&d.output, d.default_output, "out")
                );
            }
        }
        Err(e) => idn_common::err_line!("idn-mixer: {e}"),
    }
}

/// One clock: a sound card's, or site time with a network-audio device (both asked for:
/// the program ends).
fn one_clock(cfg: &ConsoleConfig) {
    if let Some(n) = &cfg.network_audio {
        if cfg.card_in.is_some() || cfg.card_out.is_some() {
            idn_common::err_line!(
                "idn-mixer: --network-audio with --card-in or --card-out: the desk follows one clock (the card's, or site time with the device)"
            );
            idn_common::log::exit(2);
        }
        if n.device.is_empty() {
            idn_common::err_line!("idn-mixer: --network-audio DEVICE\n{USAGE}");
            idn_common::log::exit(2);
        }
    }
}

/// How long the desk waits at its start for a Node that doesn't answer yet (both started
/// with the machine, the desk first).
const NODE_WAIT: Duration = Duration::from_secs(10);

/// The machine's Node, asked again with growing waits for `wait` at the most (not at all
/// where the Node is turned off for the program, `IDN_NODE=off`).
fn connect_node(wait: Duration) -> std::io::Result<idn_open_protocol::node::Node> {
    let until = std::time::Instant::now() + wait;
    let mut waits =
        idn_common::backoff::Backoff::new(Duration::from_millis(500), Duration::from_secs(4));
    loop {
        let e = match idn_open_protocol::node::Node::connect("idn-mixer") {
            Ok(n) => return Ok(n),
            Err(e) => e,
        };
        let left = until.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() || idn_open_protocol::node::endpoints().is_empty() {
            return Err(e);
        }
        std::thread::sleep(waits.next().min(left));
    }
}

/// The encryption of a desk whose Node didn't answer: its connections are refused, not
/// left unencrypted (`engine::waiting_config`), until it does ([`take_node_later`]).
/// `None` (unencrypted) where the Node is turned off for the program.
fn without_node() -> Option<idn_open_protocol::secure::SecureConfig> {
    if idn_open_protocol::node::endpoints().is_empty() {
        return None;
    }
    idn_common::err_line!(
        "idn-mixer: its outputs take no receiver until the IDN Node answers (--no-node: \
         without one, and unencrypted)"
    );
    Some(crate::engine::waiting_config())
}

/// How often a Node that wasn't running at the start is looked for.
const NODE_RETRY: Duration = Duration::from_secs(5);

/// How often a Node that answered and refused this program is asked again (each try is a
/// line in its log), and one of which the desk couldn't take all.
const NODE_REFUSED_RETRY: Duration = Duration::from_secs(60);

/// Looks for the machine's Node on a thread of its own until it answers, and gives it
/// to the desk that waits for it ([`Console::take_node`]).
fn take_node_later(console: Arc<Console>) {
    use std::io::ErrorKind::{PermissionDenied, Unsupported};
    let spawned = std::thread::Builder::new()
        .name("idn-mixer-node-wait".into())
        .spawn(move || {
            let (mut wait, mut said) = (NODE_RETRY, None);
            // Once connected, that one is kept: the desk may need more than one try.
            let mut node: Option<Arc<idn_open_protocol::node::Node>> = None;
            while console.waits_for_node() {
                std::thread::sleep(wait);
                let taken = if let Some(n) = &node {
                    console.take_node(n.clone())
                } else {
                    match idn_open_protocol::node::Node::connect("idn-mixer") {
                        Ok(n) => console.take_node(node.insert(Arc::new(n)).clone()),
                        Err(e) if !matches!(e.kind(), Unsupported | PermissionDenied) => {
                            wait = NODE_RETRY;
                            continue;
                        }
                        Err(e) => Err(e),
                    }
                };
                let Err(e) = taken else {
                    idn_common::err_line!(
                        "idn-mixer: the IDN Node answers now: the outputs take receivers, with \
                         its encryption, and inputs come from the routing matrix"
                    );
                    return;
                };
                wait = NODE_REFUSED_RETRY;
                let text = e.to_string();
                if said.as_ref() != Some(&text) {
                    let what = if node.is_some() {
                        "the IDN Node answers now, but the desk couldn't take all of it"
                    } else {
                        "the IDN Node refuses this program"
                    };
                    idn_common::err_line!(
                        "idn-mixer: {what}: {text} (trying again every {} s)",
                        wait.as_secs()
                    );
                    said = Some(text);
                }
            }
        });
    if let Err(e) = spawned {
        idn_common::err_line!("idn-mixer: the IDN Node isn't looked for again ({e})");
    }
}

/// The desk's settings as the program completes them: the Node (and its trust), the state
/// directory, the channel count set from the desk, the daily copies, the IEM flow's port,
/// the network desk's recordings.
fn complete_config(a: &mut Args) {
    let cfg = &mut a.cfg;
    if a.use_node {
        match connect_node(NODE_WAIT) {
            Ok(n) => {
                let n = Arc::new(n);
                cfg.secure = Some(n.secure_config());
                cfg.node = Some(n);
            }
            Err(e) => {
                idn_common::err_line!(
                    "idn-mixer: no IDN Node ({e}): no inputs from the routing matrix"
                );
                cfg.secure = without_node();
            }
        }
    }
    // (One folder of local mix versions for the machine's desks; a desk given a state
    // folder of its own keeps its own there.)
    if a.state.is_none() {
        cfg.versions = Some(state_dir(false).join("versions"));
    }
    cfg.state_dir = Some(match (&a.state, a.offline.is_some()) {
        (Some(d), _) => d.clone(),
        (None, true) => offline_state_dir(),
        (None, false) => state_dir(cfg.network_audio.is_some()),
    });
    // An offline desk in a site: its API takes the site's tokens and its endpoints are
    // encrypted as the site's, both asked of the Node; nothing else of the Node's is
    // used (no inputs, no receiver, no registration).
    if a.offline.is_some() && !a.no_node {
        match connect_node(Duration::ZERO) {
            Ok(n) => {
                cfg.secure = Some(n.secure_config());
                cfg.token_check = Some(
                    web::TokenCheck::builder("desk")
                        .membership(move || Some(n.enrollment().clone()))
                        .build(),
                );
            }
            Err(e) => {
                idn_common::err_line!("idn-mixer: no IDN Node ({e})");
                cfg.secure = without_node();
            }
        }
    }
    // The channel count set from the desk (`channel_count`, §M.28), unless given here.
    if !a.channels_given
        && let Some(n) = cfg
            .state_dir
            .as_deref()
            .and_then(crate::saved_channel_count)
    {
        cfg.channels = n;
    }
    // Its settings copied once a day, 14 days kept (idn-node.md §N.42).
    if let Some(d) = &cfg.state_dir {
        idn_common::fsutil::keep_daily_settings_copies(d.clone());
    }
    // The IEM flow's UDP port (§M.26): the network desk's beside the session desk's.
    cfg.iem.port = (!a.no_iem).then(|| {
        a.iem_port.unwrap_or(if cfg.network_audio.is_some() {
            idn_common::ports::NET_DESK_IEM
        } else {
            idn_common::ports::IEM
        })
    });
    // The network desk's recordings where they were (its own folder is for its setup).
    if cfg.network_audio.is_some() && cfg.recordings.is_none() {
        cfg.recordings = Some(state_dir(false).join("recordings"));
    }
    // The media library (§M.34): given, else the Node's media folder when it is the
    // site's library. (Asked, not in the Node's command: a new one restarted the desk.)
    if cfg.library.is_none() {
        cfg.library = cfg.node.as_deref().and_then(node_library);
    }
}

/// The Node's media folder, when it is the site's library and this program can write
/// recordings in it (the Node may run as another user).
fn node_library(n: &idn_open_protocol::node::Node) -> Option<std::path::PathBuf> {
    use idn_library::recording;
    let root = recording::node_library(n).ok().flatten()?;
    match recording::can_record_in(&root) {
        Ok(()) => Some(root),
        // (Its disk not there now: recordings are refused until it is back, never made
        // elsewhere unasked for good.)
        Err(e) if idn_common::code::code_of(&e) == idn_common::code::Code::Busy => {
            idn_common::err_line!("idn-mixer: the library {}: {e}", root.display());
            Some(root)
        }
        Err(e) => {
            idn_common::err_line!(
                "idn-mixer: the library's {}: {e}: recordings go in the desk's folder",
                root.join(recording::FOLDER).display()
            );
            None
        }
    }
}

/// The control surface, kept for as long as the program runs, opened again while it is
/// missing or gone (a surface not plugged in at the start, or unplugged and
/// back, stayed dead until the desk started again).
fn keep_surface(console: Arc<Console>, name: String) {
    let _ = std::thread::Builder::new()
        .name("idn-mixer-surface-keep".into())
        .spawn(move || {
            let mut current: Option<crate::surface::Surface> = None;
            let mut said = false;
            loop {
                if current.as_ref().is_none_or(|s| !s.alive()) {
                    if current.take().is_some() {
                        idn_common::err_line!(
                            "idn-mixer: control surface {name:?} gone: opening it again"
                        );
                    }
                    match crate::surface::Surface::start(console.clone(), &name) {
                        Ok(s) => {
                            idn_common::out_line!("idn-mixer: control surface on {name:?}");
                            current = Some(s);
                            said = false;
                        }
                        Err(e) if !said => {
                            idn_common::err_line!("idn-mixer: control surface: {e} (trying again)");
                            said = true;
                        }
                        Err(_) => {}
                    }
                }
                std::thread::sleep(std::time::Duration::from_secs(5));
            }
        });
}

/// OSC control on UDP `port`, if asked for (kept while the program runs).
fn start_osc(
    console: &Arc<Console>,
    port: Option<u16>,
    allow: Vec<std::net::IpAddr>,
) -> Option<crate::osc::Osc> {
    let open = allow.is_empty();
    port.and_then(
        |port| match crate::osc::Osc::start(console.clone(), port, allow) {
            Ok(o) => {
                idn_common::out_line!("idn-mixer: OSC control on UDP port {}", o.port());
                if open {
                    idn_common::err_line!(
                        "idn-mixer: OSC has no password: every machine on this network can move \
                         the desk (--osc-allow IP,IP…: only those)"
                    );
                }
                Some(o)
            }
            Err(e) => {
                idn_common::err_line!("idn-mixer: {e}");
                None
            }
        },
    )
}

/// The network's front, as `network_front` makes it.
struct Front {
    /// The password's logins and the site's tokens; `None`: the network port stays shut.
    gate: Option<PasswordGate>,
    /// The site's tokens, for one carried to this machine's port (even with `--no-lan`).
    local_tokens: Option<Arc<web::TokenCheck>>,
    /// The site's tokens the network takes (`None` with `--no-lan`).
    tokens: Option<Arc<web::TokenCheck>>,
    /// A password was given and taken.
    has_password: bool,
}

/// The network's front: the password's logins, and the site's tokens (with a Node).
fn network_front(console: &Console, lan_password: Option<String>, no_lan: bool) -> Front {
    // (This machine's port checks a token it carries even with the network's front off.)
    let local_tokens = console.token_check();
    let tokens = local_tokens.clone().filter(|_| !no_lan);
    // A password under the minimum is refused, but the program runs on (a service that
    // stopped would be restarted again and again): the network then
    // takes only site tokens.
    let password = lan_password
        .filter(|p| !p.is_empty() && !no_lan)
        .filter(|p| {
            web::check_password_rules(p)
                .map_err(|e| idn_common::err_line!("idn-mixer: LAN password not taken: {e}"))
                .is_ok()
        });
    let has_password = password.is_some();
    let gate = match (password, tokens.clone()) {
        (Some(p), t) => {
            let g = PasswordGate::new(
                &p,
                web::login_life(),
                web::guard::DESK.session(),
                web::guard::DESK.header,
            )
            .unwrap_or_else(|e| {
                idn_common::err_line!("idn-mixer: {e}");
                idn_common::log::exit(1)
            });
            Some(match t {
                Some(t) => g.with_tokens(t),
                None => g,
            })
        }
        (None, Some(t)) => Some(PasswordGate::tokens_only(
            t,
            web::guard::DESK.session(),
            web::guard::DESK.header,
        )),
        (None, None) => None,
    };
    Front {
        gate,
        local_tokens,
        tokens,
        has_password,
    }
}

pub fn main() {
    idn_open_protocol::log::set_logger(idn_open_protocol::log::eprint_logger);
    // Its log file and crash reports (§N.16).
    idn_open_protocol::diag::init("idn-mixer");
    let Some(mut args) = parse_args() else {
        return;
    };
    // (A recording's file at the program's size limit is an error of that recording: the
    // whole desk ended there.)
    idn_open_protocol::shutdown::file_size_limit_is_an_error();
    let port = args.port;
    // The API's port before anything starts: taken, the program ends cleanly here.
    let listener = TcpListener::bind(("127.0.0.1", port)).unwrap_or_else(|e| {
        idn_common::err_line!("idn-mixer: port {port}: {e}");
        idn_common::log::exit(1)
    });
    complete_config(&mut args);
    let Args {
        cfg,
        lan_password,
        lan_port,
        no_lan,
        surface,
        osc,
        osc_allow,
        offline,
        mix,
        edit,
        mirror,
        ..
    } = args;
    let started = match offline {
        Some(recording) => Console::start_offline(crate::engine::OfflineConfig {
            // (Its own default name, unless one was given.)
            name: (cfg.name != ConsoleConfig::default().name).then(|| cfg.name.clone()),
            recording,
            settings: None,
            state_dir: cfg.state_dir.clone(),
            card_out: cfg.card_out.clone(),
            exports: cfg.exports.clone(),
            versions: cfg.versions.clone(),
            library: cfg.library.clone(),
            plugin_host: cfg.plugin_host.clone(),
            block: cfg.block,
            token_check: cfg.token_check.clone(),
            secure: cfg.secure.clone(),
            mdns: cfg.mdns,
            discovery_server: cfg.discovery_server.clone(),
            mix,
            edit,
            mirror,
        }),
        None => Console::start(cfg.clone()),
    };
    let console = Arc::new(started.unwrap_or_else(|e| {
        idn_common::err_line!("idn-mixer: {e}");
        idn_common::log::exit(1)
    }));
    if console.waits_for_node() {
        take_node_later(console.clone());
    }
    if let Some(name) = surface {
        keep_surface(console.clone(), name);
    }
    let _osc = start_osc(&console, osc, osc_allow);
    // Snapshots from switchers' cue lists over IDN, from the site's machines (§M.21).
    let _cues = crate::cues::Cues::start(console.clone())
        .map_err(|e| idn_common::err_line!("idn-mixer: cue snapshots: {e}"))
        .ok();
    let Front {
        gate,
        local_tokens,
        tokens,
        has_password,
    } = network_front(&console, lan_password, no_lan);
    let api = Arc::new(Api {
        console,
        gate,
        tokens: local_tokens,
    });
    let stop = Arc::new(AtomicBool::new(false));
    let handler: Handler = {
        let api = api.clone();
        Arc::new(move |r: Request| api.handle(r))
    };
    serve(listener, None, handler, stop.clone()).unwrap_or_else(|e| {
        idn_common::err_line!("idn-mixer: {e}");
        idn_common::log::exit(1)
    });
    // On the network: at once with a password; else once the machine is in a site (its
    // tokens can be checked).
    if api.gate.is_some() {
        let handler: Handler = {
            let api = api.clone();
            Arc::new(move |r: Request| api.lan_request(r))
        };
        web::lan::start_when(
            &cfg.state_dir
                .clone()
                .unwrap_or_else(|| state_dir(cfg.network_audio.is_some())),
            "IDN Mixer",
            lan_port,
            stop.clone(),
            handler,
            move || has_password || tokens.as_ref().is_some_and(|t| t.available()),
            |m| idn_common::out_line!("idn-mixer: {m}"),
        );
    }
    idn_common::out_line!(
        "idn-mixer: {:?}, {} channels; API http://127.0.0.1:{port}/api/v1/",
        cfg.name,
        cfg.channels
    );
    idn_open_protocol::shutdown::install();
    loop {
        std::thread::park();
    }
}

struct Api {
    console: Arc<Console>,
    gate: Option<PasswordGate>,
    /// The site's tokens, for one carried to this machine's port.
    tokens: Option<Arc<web::TokenCheck>>,
}

impl Api {
    fn lan_request(&self, r: Request) -> Response {
        web::lan::front(
            self.gate.as_ref(),
            r,
            &|m| idn_common::err_line!("idn-mixer: {m}"),
            |r, who| self.handle_as(r, who),
        )
    }

    /// A request on this machine: everything allowed, audited as `local`; a token, if it
    /// carries one, is checked and the request runs as its holder, with its scope (as the
    /// display's).
    fn handle(&self, r: Request) -> Response {
        let who = match self.tokens.as_ref().and_then(|t| t.who(&r)) {
            Some(Ok(w)) => w,
            Some(Err(e)) => return web::auth::refused(&e),
            None => web::Who::local(&r),
        };
        self.handle_as(r, who)
    }

    /// A request from `who`: the shared engine front with the desk's own (its pages, its
    /// scoped tokens, its lock; `engine/front.rs`); a read-only caller's changes refused
    /// (403), every change written in the audit as theirs (idn-site-manager.md §SM.3.5, §M.25).
    fn handle_as(&self, r: Request, who: web::Who) -> Response {
        web::engine::handle_as(&self.console, r, who)
    }
}

#[cfg(test)]
mod tests;
