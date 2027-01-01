//! The `idn-node` program as a call ([`main`], [`main_at`]): the per-machine service that
//! holds the machine's IDN site identity, with an HTTP API on localhost
//! (spec/extensions/idn-node.md), and its commands. A host program that carries IDN's
//! helpers in its own executable runs it as the helper `idn-node`
//! ([`idn_common::paths::set_helper_program`]); [`node_program`] is how this program is
//! started again (the service, the SQL module's workers).

use crate::host::{Place, serve};
use crate::{drivers, group_setup, service, setup, virtual_screen};
use idn_common::paths::Helper;
use idn_open_protocol::node::Node;
use idn_open_protocol::xml::Element;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, OnceLock};

/// How this process was started when it runs the `idn-node` program ([`main_at`]): its
/// own file and the arguments before the program's own (none for the program itself;
/// `--idn-helper idn-node` for a host's helper started so).
static OWN_START: OnceLock<(PathBuf, Vec<String>)> = OnceLock::new();

/// How the `idn-node` program is started from this process, ready for its arguments
/// (`run`, `sql-worker`): through the host program that carries the helpers when one is
/// set; else, in a process that runs the program ([`main_at`]), as this process was
/// started; else the program `idn-node` in IDN's programs folder (a host that runs the
/// Node with `crate::host::start` and sets no helper program).
pub fn node_program() -> Helper {
    node_program_from(
        idn_common::paths::helper("idn-node"),
        OWN_START.get().cloned(),
    )
}

/// [`node_program`] with the helper and this process's own start given (the tests').
fn node_program_from(helper: Helper, own: Option<(PathBuf, Vec<String>)>) -> Helper {
    if !helper.before.is_empty() {
        return helper;
    }
    match own {
        Some((program, before)) => Helper {
            program,
            before,
            env: Vec::new(),
        },
        None => helper,
    }
}

const USAGE: &str = "\
usage: idn-node run [--user] [--state DIR] [--endpoint PATH] [--panel-port N] [--lan-panel-port N]
                   [--api-listen ADDRESS:PORT|off]
       idn-node status | code | retry
       idn-node join CODE | join --token IDNJ1-… | leave
       idn-node secret set NAME --stdin
       idn-node module set NAME FILE | module on NAME | module off NAME
       idn-node token --new
       idn-node update carrier [--state DIR] PRODUCT --key HEX --run \"COMMAND … {package} …\" [--installed-version V]
       idn-node update carrier [--state DIR] [--clear]
       idn-node set [name=NAME] [server=HOST[:PORT]] [interface=IPV4] [passphrase=TEXT|-]
                   [require=true|false [confirm=yes]] [lan-password=TEXT|-]
                   [auto-site=true|false] [video-threads=N|auto] [video-parallel-decode=on|off] [video-processor=auto|gpu|cpu] [video-format=auto|speedhq|h264|hevc|av1]
                   [video-encoding=auto|offer|cpu|force] [video-decoding=auto|gpu|software]
                   [video-ndi=speedhq|h264|hevc] [video-precision=exact|fast]
                   [clock=on|off] [clock-domain=N] [clock-protocol=auto|v2|v1|both] [clock-priority=N|auto]
                   [clock-leader=ID,ID (the only clocks it may follow; empty: any)]
                   [audio-rate=44100|48000|96000|site]
                   [audio-mic=on|off] [audio-mic-name=NAME] [audio-mic-device=DEV]
                   [audio-speaker=on|off] [audio-speaker-name=NAME]
                   [approve-programs=on|off] [link-requests=on|off] [program-allow=PATH] [program-block=PATH] [program-forget=PATH]
                   [audio-apps=\"program=Name, …\"] [capture-screens=\"1=Name, …\"]
                   [capture-webcams=\"device=Name, …\"] [sitelink-mode=off|remote]
                   [sitelink-limit=MBIT/S] [sitelink-groups=G,G] [sitelink-sound=auto|pcm|opus]
                   [aes67-sends=\"SOURCE=Stream|ch=N; …\"] [aes67-recvs=\"Stream=Name|low; …\"]
                   [listen-channels=\"Name=SOURCE; …\"] [listen-port=N] [listen-title=TEXT] [listen-kbps=K]
                   [routers=\"Name=SOURCE; …\"] [route=\"Name=SOURCE\"]
                   [sitemanager-on=true|false (this machine runs the site)] [sitemanager-port=N]
                   [sitemanager-http-port=N] [sitemanager-quic-port=N|off] (its link: 8080, 29206)
                   [sitemanager-password=TEXT|- (its panel's site password)]
                   [apps-switcher=on|off] [apps-mixer=on|off] [apps-display=on|off] (started when someone logs on)
                   [apps-display-boot=on|off] (Linux: the display service from boot, no desktop)
                   [apps-restart-window=SECONDS] (how far back restarts are counted; empty: 3600)
                   [panel-pin=PIN (empty: none)]
                   [service-on=ID] [service-off=ID]
       idn-node routes
       idn-node route RECEIVER CH TRANSMITTER TX_CH | idn-node route RECEIVER CH -
       idn-node link [list | find | ask COMPUTER | accept [--remember] | reject | remove KEY]
       idn-node service install | service uninstall
       idn-node group-setup | group-remove   (Windows, as administrator)
       idn-node virtual-screen [add WxH[@HZ] [--connector C] | remove [C] | status]   (as root / administrator)
       idn-node driver [install|remove display|audio | status]   (Windows, as administrator)
       idn-node library dump FOLDER   (a library's or share's index as JSON)
       idn-node version

  run        runs the Node in the foreground (what the service manager starts). --user keeps
             its state in your own directories and listens on your own endpoint, for a
             machine where the service isn't installed. --api-listen: the local API for
             programs, a loopback address (default 127.0.0.1:29208; with --user, off
             unless given); off: no link, modules or local API in this Node.
  status     shows the machine's name, site, enrolment and connected programs.
  code       shows the pairing code while the server's operator approves this machine.
  retry      asks the site authority again now.
  join       joins the site with a join code its Site Manager issued (\"482 913\" or 482913;
             single use, 10 minutes), where the site takes codes; waits for the answer.
             join --token IDNJ1-…: with an enrolment token, for a machine that reaches
             its Site Manager over the link (QUIC or a WebSocket, outbound only).
             --token -: read from standard input, @FILE: from a file (neither shows in
             process listings); join alone takes env IDN_JOIN_TOKEN.
  secret     secret set NAME --stdin: a secret the modules' settings name
             (${secret:NAME}), its value read from standard input (one line).
  module     module set NAME FILE: a module settings file (TOML; checked before it is
             taken) as modules/NAME.toml (NAME node: node.toml); module on|off NAME turns
             every module in that file on or off. Modules are off until turned on.
  token      token --new: a new token for the local API for programs (127.0.0.1:29208);
             the old one stops working; restart the Node and give it to the programs.
             join --token, secret, module and token act on the running service through
             that API, as root / administrator (they wait up to 30 s for the service;
             --state DIR: the Node's state folder, --user: a Node run with --user,
             --api ADDRESS:PORT: its local API; a Node run with --state or --api-listen
             needs the same here).
  update     update carrier: the application that installed IDN here registers itself (as
             root / an elevated administrator, written to the Node's state directly, with
             or without the service; before the service starts and again after each
             install): the Site Manager
             then sends this machine that application's signed releases (product
             PRODUCT, signed with the key whose public half is HEX, as `idn-release
             pubkey` prints it, or one of IDN's), and the Node runs COMMAND to install one,
             {package} put as the downloaded package's path and {version} as its version
             (no shell: quote a path with spaces). --installed-version V: the
             application's version now (its installer registers again after an install,
             which tells the Node it went in). Alone: shows the carrier; --clear: none (offers refused).
             IDN makes no updates of its own.
  leave      leaves the active site: it is told, its certificates and settings go here.
  sites      the sites this machine remembers, one active (set server=ADDRESS to join
             another: the active one stays remembered). switch SITE makes a remembered
             site active without asking it again; forget SITE deletes one not active (SITE:
             its name, id or slot as sites shows them). sites-auto-switch=off stops
             switching by itself when the active site is out of reach and one other is
             found (sites-switch-after=SECONDS, 120; sites-max=N remembered, 8).
  set        changes settings; an empty value clears one (server=). passphrase=- and
             lan-password=- read the value from standard input (or IDN_NODE_INPUT when set;
             under sudo: sudo --preserve-env=IDN_NODE_INPUT), keeping it out of process listings. A LAN password turns on the API on the network (https, port 29201);
             lan-password= turns it off. auto-site=false stops looking for the site.
             require=true blocks every NDI device and asks to confirm (confirm=yes in scripts).
             video-…: the machine's video settings for every IDN program here (a program's
             own setting wins); an empty value goes back to the default.
             audio-…: this computer's sound bridges, run by the session agent (idn-session): the
             IDN Microphone (routed sound into a virtual cable, for programs to record)
             and programs' sound as IDN sources (audio-apps=\"spotify=Spotify, chrome\").
             capture-…: screens and webcams as IDN sources, run the same way
             (capture-webcams=\"HD Pro Webcam C920=Pulpit\"; idn capture devices lists them).
             sitelink-…: a remote site's link to the main site (idn link), on this
             machine's link to the Site Manager (sitelink-mode=remote; the main site's
             gateway is the Site Manager's site media); limit 40 Mbit/s each way by default.
             aes67-…: AES67 streams, run by the Node service itself from boot:
             aes67-sends=\"BOOTH (Program)=Program|ch=2\" sends an IDN source as the AES67
             stream Program (|group=239.69.1.2 picks its multicast group);
             aes67-recvs=\"Stage box 1=Stage\" receives the announced stream Stage box 1
             as the IDN source Stage (|low: 2 ms blocks). `idn audio aes67 list` shows
             the announced streams. Separate entries with ; (names may hold commas).
             panel-pin: the PIN a control app's simple mode uses (to leave it at the
             switcher and the mixer) on this machine; empty: just the button. Refused when the Site
             Manager holds it.
             listen-…: listening on phones, run by the Node service itself from boot:
             listen-channels=\"English=BOOTH (Mixer); Español=BOOTH (Mixer)|ch=39\"
             offers those sources' sound (|ch=N: channels N and N+1) to phones
             over WHEP on http://THIS-MACHINE:29216/ (listen-port); listen-title is the
             title it gives (the phones' page and its QR code come from a control app).
             netaudio-…: this machine as a device on a network of Dante-compatible
             equipment (unofficial; the program idn-aoip), run by the Node service from
             boot: netaudio-on=true, netaudio-channels=N (1-128, default 64),
             netaudio-device=NAME, netaudio-interface=ADDRESS, netaudio-latency=MS,
             netaudio-receivers-latency=MS; netaudio-desk=true runs the sound desk in the
             device's channels directly, for mixing live (netaudio-desk-name,
             netaudio-desk-block=32|64|128|256, netaudio-desk-outputs=N: the desk on
             the first N channels, routes on the rest); netaudio-read-only=true makes the
             site's network devices read only from the Site Manager;
             netaudio-locked=true lets no controller change this device,
             netaudio-controllers=ADDRESS,ADDRESS those there only (empty: any).
             routers=\"Lobby=BOOTH (Program); Stage=\" runs routers from boot: sources
             with no media of their own whose receivers (IDN or NDI) are sent to the
             source each names, and follow it when it is switched (route=\"Lobby=CAM-1
             (Main)\"), without reconnecting.
             service-off=ID switches a service off and keeps its settings, service-on=ID
             back on; `idn-node status` lists the services with their ids and state.
             approve-programs=on: a program not seen before signs nothing (no encryption, no
             site sessions, no settings) until allowed with program-allow=PATH (its
             executable, as `idn-node status` shows) or through the Node's API;
             program-block=PATH refuses it (with approve-programs off too), program-forget=PATH asks again. The IDN programs
             installed next to idn-node are allowed by themselves.
             clock…: the site clock (PTP): on by default, domain 0, priority1 automatic
             (200 on the machine hosting the site's server, else 248; real grandmasters
             use 128 or less and win), protocol v2 (AES67). clock-protocol=v1 for
             Dante-compatible equipment without AES67 (priority doesn't apply: v1 ranks
             it 128); both on the one machine that joins those networks to the site.
  routes     shows this machine's sound transmitters and routable receivers, with routes.
  route      routes receiver RECEIVER's channel CH to TRANSMITTER (a source, HOST (name)) channel
             TX_CH, or clears it with -; channels count from 1. The IDN Site Manager's
             routing matrix does the same for every machine of the site.
  link       linked computers, without a site (a computer in a site uses the
             site instead): list them, and a request to link waiting here; find the
             computers that take links; ask one (its name as find shows it, or
             ADDRESS:PORT): both show the same code, its person accepts or rejects;
             accept a request waiting here (once the codes match: --remember keeps the
             link, else it lasts until the last connection between the two ends) or
             reject it; remove a link (its key as list shows it). link-requests=off:
             other computers can't ask this one. Linked computers encrypt between them
             and may use each other's keyboard and mouse (a screen with |control).
  service    service install registers and starts the service (as administrator /
             root; one there already is stopped, pointed at this program and started);
             service uninstall stops and removes it (the state directory stays).
  group-setup  makes the local group idn when missing (its members' programs share
             pictures and sound through memory) and adds the user signed in at the
             console; others join with net localgroup idn NAME /add. group-remove
             removes it when group-setup made it. (Linux: install makes the group.)
  virtual-screen  a screen with nothing plugged in (Linux): a free connector of the GPU
             forced on with a monitor description made for the mode (3840x2160@60; faster
             modes such as 3840x2160@120 in a DisplayID block), so the desktop draws a real screen there
             to capture. Changes the kernel's parameters (kernelstub or GRUB) and the
             initramfs; takes effect at the next start. remove: the Node's ones (or C).
             Windows: the bundled Virtual Display Driver, one more screen each add
             (WxH@HZ offered first; installed with the first, removed with the last).
  driver     the drivers bundled for Windows: display (the Virtual Display Driver) and
             audio (the Virtual Audio Driver, IDN's virtual sound card, Windows 11).

  Programs find the Node at IDN_NODE if set (IDN_NODE=off: not at all), else the service's
  endpoint, else the user-mode one.";

/// The `idn-node` program: [`main_at`] for a program of its own (`idn-node COMMAND …`).
pub fn main() -> ExitCode {
    main_at(1)
}

/// The whole `idn-node` program, for a host program that carries it in its own executable
/// and is started with `idn-node` as the helper's name
/// ([`idn_common::paths::set_helper_program`]): `before` is how many of this process's
/// arguments come before the program's own (the program itself counted: 1 for `idn-node
/// COMMAND …`, 3 for `host --flag idn-node COMMAND …`). To be run in a process of its
/// own; it may end the process itself.
pub fn main_at(before: usize) -> ExitCode {
    // Freed memory given back to the system, not held by glibc (idn_common::memory).
    let _ = idn_common::memory::tune();
    // Run by the Node itself or by polkit: nothing else of the program (no log, no
    // state).
    match std::env::args().nth(before).as_deref() {
        // The SQL module's worker (§N.47.6), started as a connection's identity: jobs on
        // stdin, answers on stdout, its log lines on stderr (to the Node's log).
        Some("sql-worker") => idn_common::log::exit(crate::link::sql::worker::serve_stdio()),
        // The polkit rule's question (Linux service, §N.47.4).
        Some("polkit-check") => {
            setup::polkit_check(&std::env::args().skip(before + 1).collect::<Vec<_>>())
        }
        _ => {}
    }
    if let Ok(exe) = std::env::current_exe() {
        let own = std::env::args_os()
            .take(before)
            .skip(1)
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let _ = OWN_START.set((exe, own));
    }
    idn_open_protocol::cli::set_tool("idn-node", before);
    let mut args = idn_open_protocol::cli::Args::new(USAGE);
    let cmd = args.next();
    let code = match cmd.as_deref() {
        Some("run") => run(args),
        Some("status") => status(),
        Some("code") => pairing_code(),
        Some("retry") => simple("retry"),
        Some("join") => {
            // (`--token` and the target's options in any order: `join --state DIR --token T`
            // took the token for a join code.)
            let (t, rest) = setup::Target::from_args(&mut args);
            match rest
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .as_slice()
            {
                // (`-`: from standard input; `@FILE`: from a file.)
                ["--token", token] => idn_common::secret::from_argument(token)
                    .and_then(|token| setup::join_token(&t, &token)),
                [] | ["--token"] => match idn_common::switches::value("IDN_JOIN_TOKEN") {
                    Some(token) => setup::join_token(&t, &token),
                    None => args.fail("join CODE | join --token IDNJ1-…|-|@FILE"),
                },
                // "482 913" as two words, or one.
                [first, ..] if !rest.iter().any(|w| w.starts_with("--")) => {
                    let _ = first;
                    join(&rest.concat())
                }
                _ => args.fail("join CODE | join --token IDNJ1-…"),
            }
        }
        Some("secret") => {
            let (t, rest) = setup::Target::from_args(&mut args);
            match rest
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .as_slice()
            {
                ["set", name, "--stdin"] => setup::secret_set(&t, name),
                _ => args.fail("secret set NAME --stdin"),
            }
        }
        Some("module") => {
            let (t, rest) = setup::Target::from_args(&mut args);
            match rest
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .as_slice()
            {
                ["set", name, file] => setup::module_set(&t, name, std::path::Path::new(file)),
                ["on", name] => setup::module_switch(&t, name, true),
                ["off", name] => setup::module_switch(&t, name, false),
                _ => args.fail("module set NAME FILE | module on NAME | module off NAME"),
            }
        }
        Some("token") => {
            let (t, rest) = setup::Target::from_args(&mut args);
            setup::new_token(&t, &rest)
        }
        Some("leave") => simple("site_leave"),
        Some("sites") => sites(),
        Some(c @ ("switch" | "forget")) => match args.next() {
            Some(a) => {
                let which = args.fold(a, |w, more| w + " " + &more);
                let name = if c == "switch" {
                    "site_switch"
                } else {
                    "site_forget"
                };
                connect()
                    .and_then(|h| h.request(Element::new(name).with_attr("site", &which)))
                    .map(|_| println!("ok"))
            }
            None => args.fail(&format!("{c} SITE")),
        },
        Some("set") => set(args),
        Some("routes") => routes(),
        Some("link") => link(args),
        Some("route") => route(args),
        #[cfg(target_os = "linux")]
        Some("virtual-screen") => virtual_screen::command(args),
        #[cfg(windows)]
        Some("virtual-screen") => virtual_screen::windows::command(args),
        #[cfg(not(any(target_os = "linux", windows)))]
        Some("virtual-screen") => Err(std::io::Error::other("virtual screens: Linux and Windows")),
        Some("driver") => drivers::command(args),
        Some("group-setup") => group_setup::setup(),
        Some("group-remove") => group_setup::remove(),
        Some("version" | "--version") => {
            println!(
                "idn-node {} - {}",
                env!("CARGO_PKG_VERSION"),
                idn_open_protocol::build_line()
            );
            Ok(())
        }
        Some("service") => match args.next().as_deref() {
            Some("install") => service::install(),
            Some("uninstall") => service::uninstall(),
            // Started by the Windows service manager.
            None => service::run_as_service(),
            Some(_) => args.fail("service install | service uninstall"),
        },
        // The application carrying IDN here (idn-node.md §N.12).
        Some("update") => {
            let (t, rest) = setup::Target::from_args(&mut args);
            match rest.split_first() {
                Some((c, rest)) if c == "carrier" => setup::update_carrier(&t, rest),
                _ => args.fail(
                    "update carrier [--state DIR] PRODUCT --key HEX --run \"COMMAND {package}\" [--installed-version V] | update carrier [--state DIR] [--clear]",
                ),
            }
        }
        // A library's index as readable JSON (its files are kept in a compact form), for
        // support: read only, the library may be running.
        Some("library") => match (args.next().as_deref(), args.next()) {
            (Some("dump"), Some(folder)) if args.next().is_none() => {
                idn_library::index::readable_index(std::path::Path::new(&folder))
                    .map(|j| println!("{j}"))
            }
            _ => args.fail("library dump FOLDER"),
        },
        Some("--help" | "-h") => args.help(),
        _ => args.fail("missing or unknown command"),
    };
    match code {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            idn_common::err_line!("idn-node: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run(mut args: idn_open_protocol::cli::Args) -> std::io::Result<()> {
    let (mut user, mut state, mut endpoint, mut panel_port, mut lan_port) = (
        false,
        None::<PathBuf>,
        None::<String>,
        None::<u16>,
        None::<u16>,
    );
    // (`None`: not given; the service's Node takes the default address, a user's none.)
    let mut api: Option<Option<std::net::SocketAddr>> = None;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--user" => user = true,
            "--state" => state = Some(args.value::<String>("--state").into()),
            "--endpoint" => endpoint = Some(args.value("--endpoint")),
            "--panel-port" => panel_port = Some(args.value("--panel-port")),
            "--lan-panel-port" => lan_port = Some(args.value("--lan-panel-port")),
            "--api-listen" => {
                let v: String = args.value("--api-listen");
                api = Some(if v.eq_ignore_ascii_case("off") {
                    None
                } else {
                    match v.parse() {
                        // Loopback only: the API answers this machine's programs.
                        Ok(a) => match crate::link::service::check_listen(a) {
                            Ok(()) => Some(a),
                            Err(e) => args.fail(&format!("--api-listen: {e}")),
                        },
                        Err(_) => args.fail(&format!(
                            "--api-listen: an ADDRESS:PORT ({}) or off, not {v:?}",
                            crate::link::service::listen_default()
                        )),
                    }
                });
            }
            "--help" | "-h" => args.help(),
            s => args.fail(&format!("unexpected argument: {s}")),
        }
    }
    // A user's Node has no local API unless asked: the setup commands and programs send
    // the API token to the default port, which must be the service's alone.
    let api = api.unwrap_or_else(|| (!user).then(crate::link::service::listen_default));
    let place = if user {
        Place::user(state, endpoint)?
    } else {
        let mut p = Place::system();
        if let Some(s) = state {
            p.state = s;
        }
        if let Some(e) = endpoint {
            p.endpoint = e;
        }
        p
    };
    // The library's lines (the link, the local MQTT endpoint, the modules) into the
    // Node's log.
    idn_open_protocol::log::set_logger(crate::host::library_line);
    let rt = idn_common::runtime::Builder::workers(2).build()?;
    rt.block_on(serve(place, panel_port, lan_port, None, api))
}

/// Connects to the running Node as the command line.
fn connect() -> std::io::Result<Arc<Node>> {
    Node::connect("idn-node (command line)").map(Arc::new).map_err(|e| {
        let hint = if e.kind() == std::io::ErrorKind::PermissionDenied {
            if cfg!(windows) {
                "(only administrators and users logged on at this machine may use the IDN Node)"
            } else {
                "(this account may not use the IDN Node: add it to group idn, `sudo usermod -aG idn $USER`, and log in again)"
            }
        } else {
            "(is the IDN Node running? `idn-node run --user` starts one for this user)"
        };
        std::io::Error::new(e.kind(), format!("{e}\n{hint}"))
    })
}

/// How long a command waits for the answer to a change the Node saves first: its file is on
/// the disk before the answer, which takes many seconds while the disk is very busy. (Given
/// up after the usual 5 s, a change was said to have failed and was made all the same.)
const SAVED_WITHIN: std::time::Duration = std::time::Duration::from_secs(60);

fn sites() -> std::io::Result<()> {
    let e = connect()?.request(Element::new("sites"))?;
    let a = |k: &str| e.attr(k).unwrap_or("").to_owned();
    let mut any = false;
    for x in e.children_named("site") {
        any = true;
        let b = |k: &str| x.attr(k).unwrap_or("").to_owned();
        let mut notes = Vec::new();
        if b("active") == "true" {
            notes.push("active");
        }
        if b("joined") != "true" {
            notes.push("waiting to join");
        }
        if b("revoked") == "true" {
            notes.push("revoked this machine");
        }
        if b("locked") == "true" {
            notes.push("locked");
        }
        if b("found") == "true" {
            notes.push("found on the network");
        }
        match b("via").as_str() {
            "link" => notes.push("over the link"),
            "both" => notes.push("on the LAN and over the link"),
            _ => {}
        }
        match b("link").as_str() {
            "connected" => notes.push("link connected"),
            "connecting" => notes.push("link connecting"),
            _ => {}
        }
        println!(
            "  {:<8} {:<24} {:<22} {}{}",
            b("slot"),
            b("name"),
            b("server"),
            if b("id").is_empty() {
                "-".to_owned()
            } else {
                b("id")
            },
            if notes.is_empty() {
                String::new()
            } else {
                format!("  ({})", notes.join(", "))
            }
        );
    }
    if !any {
        println!("  no sites remembered");
    }
    for h in e.children_named("hold") {
        println!(
            "  held by {}{}: no switching by itself",
            h.attr("app").unwrap_or("a program"),
            h.attr("reason")
                .filter(|r| !r.is_empty())
                .map(|r| format!(" ({r})"))
                .unwrap_or_default()
        );
    }
    println!(
        "  switching by itself: {} (after {} s out of reach); at most {} sites",
        a("auto_switch"),
        a("switch_after"),
        a("max")
    );
    Ok(())
}

fn simple(what: &str) -> std::io::Result<()> {
    connect()?.request(Element::new(what))?;
    println!("ok");
    Ok(())
}

/// The membership's line of `idn-node status`, from the status `s`: `via` how the active
/// site is reached (`lan`, `link`, `both`; empty: none active), `link_up` whether its link
/// is connected now.
fn enrolment_line(s: &Element, via: &str, link_up: bool) -> String {
    let a = |k: &str| s.attr(k).unwrap_or("").to_owned();
    match a("state").as_str() {
        // No LAN membership: joined by token, reached over the link only.
        "none" if via == "link" => {
            "joined by token (enrolment token), no LAN membership".to_owned()
        }
        "enrolled" if a("connected") == "true" => "enrolled, authority connected".to_owned(),
        // Joined by token: no server on the LAN, so no connection there to wait for; the
        // site's authority is reached over the link.
        "enrolled" if via == "link" && link_up => {
            "enrolled, authority reached over the site link (not on the LAN)".to_owned()
        }
        "enrolled" if via == "link" => {
            "enrolled, authority reached over the site link, not connected right now".to_owned()
        }
        "enrolled" if via == "both" && link_up => {
            "enrolled, authority not reachable on the LAN right now, reached over the site link"
                .to_owned()
        }
        "enrolled" => "enrolled, authority not reachable right now".to_owned(),
        "pending" => format!(
            "waiting for approval: code {}",
            idn_open_protocol::trust::show_code(&a("code"))
        ),
        "waiting" => "waiting for the server's pairing window (\"Add device\")".to_owned(),
        "none" => "not in a site".to_owned(),
        "no_authority" => "the Discovery Server is not a site authority".to_owned(),
        "error" => format!("error: {}", a("error")),
        other => other.to_owned(),
    }
}

/// The line of a displays' sync group (`<sync_group>` in the status): what this machine's
/// sending programs need for it, and the delay the site holds it at.
fn sync_group_line(g: &Element) -> String {
    let name = g.attr("name").unwrap_or("?");
    match (g.attr("need_ms"), g.attr("floor_ms")) {
        (Some(n), Some(f)) => format!("{name}: needs {n} ms here, held at {f} ms by the site"),
        (Some(n), None) => format!("{name}: needs {n} ms here"),
        (None, Some(f)) => format!("{name}: held at {f} ms by the site"),
        (None, None) => name.to_owned(),
    }
}

/// The line of a join by a token of the kind that waits (`<join_wait>` in the status
/// `s`): while it waits to be admitted, or why it ended without joining. `None`: no such
/// join.
fn join_line(s: &Element) -> Option<String> {
    let j = s.child("join_wait")?;
    match j.attr("state")? {
        "waiting" => {
            let site = j
                .attr("site")
                .filter(|n| !n.is_empty())
                .unwrap_or("the site");
            Some(format!(
                "asked to join {site}: waiting for an administrator to admit this machine"
            ))
        }
        "ended" => Some(format!(
            "the join asked for ended without joining: {}",
            j.attr("error").unwrap_or("")
        )),
        _ => None,
    }
}

fn status() -> std::io::Result<()> {
    let h = connect()?;
    let s = h.status()?;
    let a = |k: &str| s.attr(k).unwrap_or("").to_owned();
    println!("IDN Node {} on {}", a("node"), h.endpoint());
    println!(
        "  machine:     {}  (key {}…)",
        a("name"),
        &a("fp")[..16.min(a("fp").len())]
    );
    // The active remembered site and the link to it (§N.43.1): a site joined by token is
    // reached over the link, with no Discovery Server set.
    let active = s.child("sites").and_then(|x| {
        x.children_named("site")
            .find(|c| c.attr("active") == Some("true"))
    });
    let site_name = active
        .and_then(|x| x.attr("name"))
        .filter(|n| !n.is_empty())
        .unwrap_or("the active site")
        .to_owned();
    let via = active.and_then(|x| x.attr("via")).unwrap_or("");
    let link = s.child("site_link");
    let link_line = link.map(|l| {
        let la = |k: &str| l.attr(k).unwrap_or("").to_owned();
        match la("state").as_str() {
            "connected" if !la("transport").is_empty() => {
                format!("connected ({})", la("transport"))
            }
            "connected" => "connected".to_owned(),
            _ if !la("error").is_empty() => format!("connecting (last try: {})", la("error")),
            _ => "connecting".to_owned(),
        }
    });
    println!(
        "  site:        {}",
        match (a("server").is_empty(), via) {
            (true, "link") => format!("{site_name}, over the link"),
            (true, _) => "no Discovery Server set".to_owned(),
            (false, "both") => format!("{site_name} at {}, and over the link", a("server")),
            (false, _) => a("server"),
        }
    );
    let link_up = link.and_then(|l| l.attr("state")) == Some("connected");
    println!("  enrolment:   {}", enrolment_line(&s, via, link_up));
    if let Some(j) = join_line(&s) {
        println!("  join:        {j}");
    }
    if let Some(l) = link_line {
        println!("  link:        {l}");
    } else if via == "link" || via == "both" {
        println!("  link:        not running (no link addresses, or the link didn't start)");
    }
    println!(
        "  passphrase:  {}",
        if a("passphrase_set") == "true" {
            format!("set (key {})", a("key_id"))
        } else {
            "not set".to_owned()
        }
    );
    println!(
        "  encryption:  {}",
        if a("require") == "true" {
            "required"
        } else {
            "when possible"
        }
    );
    if !a("interface").is_empty() {
        println!("  interface:   {}", a("interface"));
    }
    // Locked by the site (N4, idn-site-manager.md §SM.3).
    if s.child("panel").and_then(|p| p.attr("locked")) == Some("true") {
        println!("  locked:      by the site; change settings and routes from the Site Manager");
    }
    println!(
        "  API:         http://127.0.0.1:{}/api/v1/",
        a("panel_port")
    );
    let v = s
        .child("video")
        .map(idn_open_protocol::node::video::VideoSettings::from_element)
        .unwrap_or_default();
    println!(
        "  video:       threads {}, two pictures at once {}, encoding {}, decoding {}, to NDI {}, SpeedHQ decoding {}",
        v.threads.map_or("automatic".to_owned(), |n| n.to_string()),
        match v.parallel_decode {
            Some(true) => "on",
            Some(false) => "off",
            None => "default (on)",
        },
        v.encoding.map_or("default", |e| e.name()),
        v.decoding.map_or("default", |d| d.name()),
        v.ndi.map_or("default (speedhq)", |d| d.name()),
        v.precision.map_or("default (exact)", |p| p.setting_name()),
    );
    // The machine's sample rate and where it came from (§N.40; it was not
    // shown).
    if let Some(r) = s.child("audio_rate")
        && let Some(hz) = r.attr("hz").and_then(|v| v.parse::<u32>().ok())
    {
        let from = match r.attr("from").unwrap_or("") {
            "machine" => "this machine's own setting",
            "site" => "the site's",
            _ => "the default",
        };
        println!(
            "  sound rate:  {} ({from})",
            idn_open_protocol::node::rate::label(hz)
        );
    }
    if let Some(c) = s.child("clock") {
        let ca = |k: &str| c.attr(k).unwrap_or("").to_owned();
        // The rate of this machine's map from its monotonic clock to site time, off 1.0.
        let rate = idn_open_protocol::node::clock::ClockInfo::from_element(c)
            .rate_ppm()
            .map(|r| format!(", rate {r:+.1} ppm"))
            .unwrap_or_default();
        let line = match ca("state").as_str() {
            "off" => "off".to_owned(),
            "error" => format!("not running: {}", ca("error")),
            "master" => format!(
                "master (grandmaster {}){rate}, domain {}, ports {}",
                ca("gm"),
                ca("domain"),
                ca("ports")
            ),
            "slave" => format!(
                "{} to {}, offset {} ns, path delay {} ns{rate}, domain {}, ports {}",
                if ca("locked") == "true" {
                    "locked"
                } else {
                    "following (not locked yet)"
                },
                ca("gm"),
                ca("offset_ns"),
                ca("delay_ns"),
                ca("domain"),
                ca("ports")
            ),
            other => format!(
                "{other}{rate}, domain {}, ports {}",
                ca("domain"),
                ca("ports")
            ),
        };
        let line = match (ca("protocol").as_str(), ca("speaks").as_str()) {
            ("" | "v2", _) | ("auto", "" | "v2") => line,
            ("auto", _) => format!(
                "{line}, PTP v1 and v2 (automatic: a bridge to the v1 equipment heard here)"
            ),
            (p, _) => format!("{line}, PTP {p}"),
        };
        let line = match ca("leader").as_str() {
            "" => line,
            l => format!("{line}, follows only {l}"),
        };
        // The jitter and a bridge's two time domains.
        let line = match ca("jitter_ns").as_str() {
            "" => line,
            j => format!("{line}, jitter {j} ns"),
        };
        println!("  site clock:  {line}");
        if ca("two_domains") == "true" {
            println!(
                "  WARNING:     a PTP v1 leader here won't follow the v2 grandmaster: the v1 \
                 equipment keeps its own time (two time domains; idn-clock.md §C.7)"
            );
        }
    }
    for g in s.children_named("sync_group") {
        println!("  in step:     {}", sync_group_line(g));
    }
    if s.attr("approve_programs") == Some("true") {
        println!("  approval:    new programs wait for approval");
        for r in s.children_named("program_rule") {
            println!(
                "    {} {}",
                if r.attr("allow") == Some("true") {
                    "allowed:"
                } else {
                    "blocked:"
                },
                r.attr("path").unwrap_or("?")
            );
        }
    }
    let services: Vec<&Element> = s.children_named("service").collect();
    if !services.is_empty() {
        println!("  services:");
    }
    for x in services {
        let xa = |k: &str| x.attr(k).unwrap_or("").to_owned();
        let state = match xa("state").as_str() {
            "running" => format!("running for {} s", xa("for_s")),
            "restarting" => format!("stopped {} s ago, starting again", xa("for_s")),
            "no_session" => "waits for a log-in (idn-session, idn session)".to_owned(),
            "unset" => "not set up fully".to_owned(),
            "unsupported" => "can't run on this system".to_owned(),
            "failed" => "can't run here (not started again)".to_owned(),
            other => other.to_owned(),
        };
        println!("    {:<28} {state}", xa("id"));
        if !xa("line").is_empty() && xa("state") != "off" {
            println!("      {}", xa("line"));
        }
    }
    let clients: Vec<&Element> = s.children_named("client").collect();
    println!("  programs:    {}", clients.len());
    for c in clients {
        println!(
            "    {} (pid {}, {}){}",
            c.attr("app").unwrap_or("?"),
            c.attr("pid").unwrap_or("?"),
            c.attr("user").unwrap_or("?"),
            if c.attr("approval") == Some("pending") {
                "  WAITING FOR APPROVAL"
            } else {
                ""
            }
        );
        if let Some(exe) = c.attr("exe").filter(|e| !e.is_empty()) {
            println!("      {exe}");
        }
        for r in c.children_named("reg") {
            println!(
                "      {} {}",
                r.attr("kind").unwrap_or("?"),
                r.attr("name").unwrap_or("?")
            );
        }
    }
    Ok(())
}

/// This machine's transmitters and receivers (idn-routing.md §A.3).
/// `link`: linked computers (§N.32).
fn link(mut args: idn_open_protocol::cli::Args) -> std::io::Result<()> {
    let h = connect()?;
    let fail = |e: &Element| std::io::Error::other(e.attr("text").unwrap_or("refused").to_owned());
    let check = |r: std::io::Result<Element>| {
        r.and_then(|e| {
            if e.name == "error" {
                Err(fail(&e))
            } else {
                Ok(e)
            }
        })
    };
    let spaced = idn_open_protocol::trust::show_code;
    let list = |p: &Element| {
        if p.attr("in_site") == Some("true") {
            println!("this computer is in a site: its links are off (the site is trusted instead)");
        }
        let mut any = false;
        for l in p.children_named("pair") {
            any = true;
            println!(
                "{}  key {}{}",
                l.attr("name").unwrap_or("?"),
                &l.attr("fp").unwrap_or("")[..16],
                if l.attr("once") == Some("true") {
                    "  (for this time)"
                } else {
                    ""
                }
            );
        }
        if !any {
            println!("no linked computers");
        }
        if let Some(r) = p.child("incoming") {
            println!(
                "{} asks to link: code {} ({} s left): `idn-node link accept CODE [--remember]` if it shows the same code, else `idn-node link reject`",
                r.attr("by").unwrap_or("?"),
                spaced(r.attr("code").unwrap_or("")),
                r.attr("left_s").unwrap_or("?")
            );
        }
    };
    match args.next().as_deref() {
        None | Some("list") => list(&check(h.request(Element::new("pairs")))?),
        Some("find") => {
            let r = check(h.request_for(
                Element::new("pair_find"),
                std::time::Duration::from_secs(10),
            ))?;
            let mut any = false;
            for m in r.children_named("machine") {
                any = true;
                println!(
                    "{}  ({}:{})",
                    m.attr("name").unwrap_or("?"),
                    m.attr("addr").unwrap_or(""),
                    m.attr("port").unwrap_or("")
                );
            }
            if !any {
                println!("no computer takes links here (computers in a site don't)");
            }
        }
        Some("ask") => {
            let Some(who) = args.next() else {
                return Err(std::io::Error::other("link ask COMPUTER"));
            };
            let (addr, port) = match idn_common::net::split_host(&who) {
                (a, Some(p)) if a.parse::<std::net::Ipv4Addr>().is_ok() => {
                    (a.to_owned(), p.to_string())
                }
                _ => {
                    let r = check(h.request_for(
                        Element::new("pair_find"),
                        std::time::Duration::from_secs(10),
                    ))?;
                    let m = r
                        .children_named("machine")
                        .find(|m| m.attr("name").is_some_and(|n| n.eq_ignore_ascii_case(&who)))
                        .ok_or_else(|| {
                            std::io::Error::other(format!("{who} takes no links here (`idn-node link find` lists those that do)"))
                        })?;
                    (
                        m.attr("addr").unwrap_or("").to_owned(),
                        m.attr("port").unwrap_or("").to_owned(),
                    )
                }
            };
            let r = check(
                h.request_for(
                    Element::new("pair_request")
                        .with_attr("addr", &addr)
                        .with_attr("port", &port),
                    std::time::Duration::from_secs(40),
                ),
            )?;
            let name = r.attr("name").unwrap_or("?").to_owned();
            println!(
                "{name} asked: code {}. Its person accepts if it shows the same code (two minutes)",
                spaced(r.attr("code").unwrap_or(""))
            );
            // This side's word on the code: the link is kept only with it (a bug
            // round). No answer (not a terminal): cancelled.
            print!("Does {name} show the same code? Type yes to link: ");
            let _ = std::io::Write::flush(&mut std::io::stdout());
            let mut line = String::new();
            let yes = std::io::stdin().read_line(&mut line).is_ok()
                && matches!(line.trim().to_ascii_lowercase().as_str(), "yes" | "y");
            check(
                h.request(
                    Element::new("pair_confirm")
                        .with_attr("ok", if yes { "true" } else { "false" })
                        .with_attr("code", r.attr("code").unwrap_or("")),
                ),
            )?;
            if !yes {
                return Err(std::io::Error::other("not linked: cancelled"));
            }
            // Until its person answers.
            loop {
                std::thread::sleep(std::time::Duration::from_secs(1));
                let p = check(h.request(Element::new("pairs")))?;
                let Some(o) = p.child("outgoing") else { break };
                match o.attr("state") {
                    Some("asking" | "waiting" | "accepted") => continue,
                    Some("linked") => {
                        println!("linked with {}", o.attr("to").unwrap_or("?"));
                        break;
                    }
                    other => {
                        return Err(std::io::Error::other(format!(
                            "{}: {}",
                            other.unwrap_or("failed"),
                            o.attr("reason").unwrap_or("")
                        )));
                    }
                }
            }
        }
        Some(verb @ ("accept" | "reject")) => {
            // `accept CODE [--remember]`: the code compared (the request it answers), typed
            // as `123456` or `123 456` (two words).
            let (mut remember, mut code) = (false, None::<String>);
            for a in args.by_ref() {
                if a == "--remember" {
                    remember = true;
                } else {
                    code.get_or_insert_default().push_str(&a);
                }
            }
            if verb == "accept" && code.is_none() {
                return Err(std::io::Error::other(
                    "accept: the code both computers show, as `idn-node link accept 123456 [--remember]`",
                ));
            }
            let mut e = Element::new("pair_answer")
                .with_attr("accept", if verb == "accept" { "true" } else { "false" })
                .with_attr("remember", if remember { "true" } else { "false" });
            if let Some(c) = &code {
                e = e.with_attr("code", c);
            }
            check(h.request(e))?;
            println!(
                "{}",
                match (verb, remember) {
                    ("accept", true) => "accepted: the link is kept",
                    ("accept", false) => "accepted for this time",
                    _ => "rejected",
                }
            );
        }
        Some("remove") => {
            let Some(fp) = args.next() else {
                return Err(std::io::Error::other("link remove KEY"));
            };
            check(h.request(Element::new("pair_remove").with_attr("fp", &fp)))?;
            println!("unlinked (unlink this computer on the other one too)");
        }
        Some(x) => {
            return Err(std::io::Error::other(format!(
                "link {x}: list, find, ask, accept, reject or remove"
            )));
        }
    }
    Ok(())
}

fn routes() -> std::io::Result<()> {
    let s = connect()?.status()?;
    let mut any = false;
    for tx in s.children_named("audio_tx") {
        any = true;
        println!(
            "transmitter {}: {} channel(s){}",
            tx.attr("name").unwrap_or("?"),
            tx.attr("channels").unwrap_or("?"),
            tx.attr("labels")
                .map(|l| format!(" ({l})"))
                .unwrap_or_default()
        );
    }
    for rx in s.children_named("audio_rx") {
        any = true;
        let app = rx.attr("app").unwrap_or("");
        println!(
            "receiver {}: {}",
            rx.attr("name").unwrap_or("?"),
            if app.is_empty() {
                "not offered by any program right now".to_owned()
            } else {
                format!(
                    "{} channel(s), offered by {app}",
                    rx.attr("channels").unwrap_or("?")
                )
            }
        );
        for r in rx.children_named("route") {
            let n = |k: &str| {
                r.attr(k)
                    .and_then(|v| v.parse::<u32>().ok())
                    .map_or("?".into(), |v| (v + 1).to_string())
            };
            println!(
                "  channel {} <- {} channel {}  [{}]",
                n("ch"),
                r.attr("tx").unwrap_or("?"),
                n("tx_ch"),
                r.attr("state").unwrap_or("?")
            );
        }
    }
    if !any {
        println!("no transmitters or receivers on this machine");
    }
    Ok(())
}

/// `route RECEIVER CH TRANSMITTER TX_CH` or `route RECEIVER CH -` (channels from 1).
fn route(mut args: idn_open_protocol::cli::Args) -> std::io::Result<()> {
    let receiver = args
        .next()
        .unwrap_or_else(|| args.fail("route: give RECEIVER CH TRANSMITTER TX_CH"));
    let ch = |v: Option<String>, what: &str| -> std::io::Result<u16> {
        v.and_then(|v| v.parse::<u16>().ok())
            .filter(|c| (1..=256).contains(c))
            .map(|c| c - 1)
            .ok_or_else(|| std::io::Error::other(format!("{what}: a channel number, 1 to 256")))
    };
    let c = ch(args.next(), "CH")?;
    let tx = args
        .next()
        .unwrap_or_else(|| args.fail("route: give TRANSMITTER TX_CH, or - to clear"));
    let mut e = Element::new("route")
        .with_attr("receiver", &receiver)
        .with_attr("ch", &c.to_string());
    if tx == "-" {
        e = e.with_attr("tx", "");
    } else {
        let t = ch(args.next(), "TX_CH")?;
        e = e.with_attr("tx", &tx).with_attr("tx_ch", &t.to_string());
    }
    connect()?.request_for(e, SAVED_WITHIN)?;
    println!("ok");
    Ok(())
}

/// `idn-node join CODE` (idn-node.md §N.11.8): the code to the Node, then its answer.
fn join(code: &str) -> std::io::Result<()> {
    let h = connect()?;
    h.request(Element::new("site_join").with_attr("code", code))?;
    let end = std::time::Instant::now() + std::time::Duration::from_secs(20);
    std::thread::sleep(std::time::Duration::from_millis(300));
    loop {
        let s = h.status()?;
        let a = |k: &str| s.attr(k).unwrap_or("").to_owned();
        let said = match a("state").as_str() {
            "enrolled" => Some("code accepted: this machine is in the site".to_owned()),
            "code_accepted" => Some(
                "code accepted: waiting for the site's operator to approve this machine".to_owned(),
            ),
            "wrong_code" => Some(match a("code_left").as_str() {
                "0" | "" => "wrong code: the site's code is used up; ask for a new one".to_owned(),
                n => format!("wrong code ({n} tries left)"),
            }),
            "code_expired" => {
                Some("no code waits at the site (expired or used): ask for a new one".to_owned())
            }
            "pending" => Some(format!(
                "the site doesn't take codes: waiting for approval, code {}",
                idn_open_protocol::trust::show_code(&a("code"))
            )),
            "error" => Some(format!("error: {}", a("error"))),
            _ => None,
        };
        match said {
            Some(t) => {
                println!("{t}");
                return Ok(());
            }
            None if std::time::Instant::now() >= end => {
                println!(
                    "no answer from the site yet ({}); see idn-node status",
                    a("state")
                );
                return Ok(());
            }
            None => std::thread::sleep(std::time::Duration::from_millis(500)),
        }
    }
}

fn pairing_code() -> std::io::Result<()> {
    let s = connect()?.status()?;
    match (s.attr("state"), s.attr("code")) {
        (Some("pending" | "confirm"), Some(c)) => {
            println!("{}", idn_open_protocol::trust::show_code(c))
        }
        (st, _) => println!("no code: {}", st.unwrap_or("?")),
    }
    Ok(())
}

/// "Require encryption" blocks every NDI device: confirmed on a terminal, or with
/// `confirm=yes` among the settings when there is none (a script).
fn confirm_require() -> std::io::Result<bool> {
    use std::io::IsTerminal;
    const WARNING: &str = "Require encryption blocks ALL NDI devices: NDI cameras, NDI monitors, NDI Tools and any\nother NDI software can no longer send to or receive from this machine. Only IDN devices\nthat can encrypt stay connected.";
    if idn_open_protocol::cli::args().any(|a| a == "confirm=yes") {
        return Ok(true);
    }
    if !std::io::stdin().is_terminal() {
        eprintln!("{WARNING}\nAdd confirm=yes to turn it on from a script.");
        return Ok(false);
    }
    eprint!("{WARNING}\nType yes to turn it on: ");
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    Ok(line.trim().eq_ignore_ascii_case("yes"))
}

fn set(args: idn_open_protocol::cli::Args) -> std::io::Result<()> {
    let mut e = Element::new("set");
    let mut any = false;
    for a in args {
        let Some((k, v)) = a.split_once('=') else {
            return Err(std::io::Error::other(format!("{a}: write KEY=VALUE")));
        };
        if k == "confirm" {
            continue;
        }
        // The attribute it sends, as the settings' table names it.
        let k: &str = match crate::server::cli_setting(k) {
            Some(attr) => attr,
            None => return Err(std::io::Error::other(format!("unknown setting {k:?}"))),
        };
        let v = if (k == "passphrase" || k == "lan_password" || k == "sitemanager.password")
            && v == "-"
        {
            // The installer passes the value in the environment (it can't write to standard
            // input); either way it stays out of process listings.
            if let Some(v) = idn_common::switches::value("IDN_NODE_INPUT") {
                v
            } else {
                // Said, so a wait for the line isn't a silent hang (run under sudo,
                // IDN_NODE_INPUT is dropped and the command sits on its standard input).
                use std::io::IsTerminal;
                let under_sudo = std::env::var_os("SUDO_USER").is_some();
                if std::io::stdin().is_terminal() {
                    eprint!("{k}: ");
                } else {
                    eprintln!(
                        "idn-node: {k}=-: reading one line from standard input{}",
                        if under_sudo {
                            " (IDN_NODE_INPUT isn't set here: sudo drops it unless run as `sudo --preserve-env=IDN_NODE_INPUT …`)"
                        } else {
                            " (or set IDN_NODE_INPUT)"
                        }
                    );
                }
                let mut line = String::new();
                std::io::stdin().read_line(&mut line)?;
                line.trim_end_matches(['\r', '\n']).to_owned()
            }
        } else {
            v.to_owned()
        };
        if (k == "require" || k == "auto_site") && !matches!(v.as_str(), "true" | "false") {
            return Err(std::io::Error::other(format!("{k}=true or {k}=false")));
        }
        if k == "require" && v == "true" && !confirm_require()? {
            return Err(std::io::Error::other("not changed"));
        }
        // The machine's rate: "site" (or nothing) gives it back to the site's.
        let v = if k == "audio_rate" && matches!(v.as_str(), "site" | "none" | "-") {
            String::new()
        } else {
            v
        };
        e = e.with_attr(k, &v);
        any = true;
    }
    if !any {
        return Err(std::io::Error::other("nothing to set"));
    }
    connect()?.request_for(e, SAVED_WITHIN)?;
    println!("ok");
    Ok(())
}

#[cfg(test)]
mod tests {
    /// The usage of `update carrier` names `--state`.
    #[test]
    fn the_usage_of_update_carrier_names_state() {
        assert!(
            super::USAGE
                .lines()
                .filter(|l| l.contains("idn-node update carrier"))
                .all(|l| l.contains("--state DIR")),
            "usage: {}",
            super::USAGE
        );
    }

    /// The usage gives the Site Manager link's default ports as the port list does
    /// (idn-ports.md P.5).
    #[test]
    fn the_usage_gives_the_site_manager_ports() {
        let ports = format!(
            "(its link: {}, {})",
            idn_common::ports::SITE_MANAGER_HTTP,
            idn_common::ports::SITE_MANAGER_QUIC
        );
        assert!(super::USAGE.contains(&ports), "usage lacks {ports}");
    }

    /// A sync group's line names what the machine needs and what the site holds it at.
    #[test]
    fn a_sync_groups_line_tells_its_need_and_its_floor() {
        use super::{Element, sync_group_line};
        let g = Element::new("sync_group").with_attr("name", "stage");
        assert_eq!(sync_group_line(&g), "stage");
        let g = g.with_attr("need_ms", "42.5");
        assert_eq!(sync_group_line(&g), "stage: needs 42.5 ms here");
        assert_eq!(
            sync_group_line(&g.with_attr("floor_ms", "50")),
            "stage: needs 42.5 ms here, held at 50 ms by the site"
        );
        let g = Element::new("sync_group")
            .with_attr("name", "lobby")
            .with_attr("floor_ms", "20");
        assert_eq!(sync_group_line(&g), "lobby: held at 20 ms by the site");
    }

    /// A join that waits to be admitted is told, and why it ended when refused; none
    /// asked: no line.
    #[test]
    fn a_waiting_join_is_told() {
        use super::{Element, join_line};
        let with = |j: Element| Element::new("status").with_child(j);
        assert_eq!(join_line(&Element::new("status")), None);
        assert_eq!(
            join_line(&with(
                Element::new("join_wait")
                    .with_attr("state", "waiting")
                    .with_attr("site", "Annex")
            ))
            .as_deref(),
            Some("asked to join Annex: waiting for an administrator to admit this machine")
        );
        assert_eq!(
            join_line(&with(
                Element::new("join_wait")
                    .with_attr("state", "waiting")
                    .with_attr("site", "")
            ))
            .as_deref(),
            Some("asked to join the site: waiting for an administrator to admit this machine")
        );
        assert_eq!(
            join_line(&with(
                Element::new("join_wait")
                    .with_attr("state", "ended")
                    .with_attr("error", "joining refused: not admitted")
            ))
            .as_deref(),
            Some("the join asked for ended without joining: joining refused: not admitted")
        );
    }

    /// A site joined by token is reached over the link: its membership has no LAN
    /// connection to wait for, and isn't told unreachable while the link is up.
    #[test]
    fn a_site_reached_over_the_link_is_not_told_unreachable() {
        use super::{Element, enrolment_line};
        let enrolled = |connected: &str| {
            Element::new("status")
                .with_attr("state", "enrolled")
                .with_attr("connected", connected)
        };
        assert_eq!(
            enrolment_line(&enrolled("true"), "lan", false),
            "enrolled, authority connected"
        );
        assert_eq!(
            enrolment_line(&enrolled("false"), "lan", false),
            "enrolled, authority not reachable right now"
        );
        assert_eq!(
            enrolment_line(&enrolled("false"), "link", true),
            "enrolled, authority reached over the site link (not on the LAN)"
        );
        assert_eq!(
            enrolment_line(&enrolled("false"), "link", false),
            "enrolled, authority reached over the site link, not connected right now"
        );
        assert_eq!(
            enrolment_line(&enrolled("false"), "both", true),
            "enrolled, authority not reachable on the LAN right now, reached over the site link"
        );
        assert_eq!(
            enrolment_line(
                &Element::new("status").with_attr("state", "none"),
                "link",
                true
            ),
            "joined by token (enrolment token), no LAN membership"
        );
    }

    /// The Node's program is the host's with `idn-node` when a host carries it; else this
    /// process as it was started when it runs the program; else the program found.
    #[test]
    fn the_node_program_is_the_hosts_else_this_one_else_the_one_found() {
        use super::{Helper, node_program_from};
        use std::path::PathBuf;
        let hosted = Helper {
            program: PathBuf::from("/opt/app/app"),
            before: vec!["--idn-helper".into(), "idn-node".into()],
            env: vec![("IDN_HELPER_PROGRAM".into(), "/opt/app/app".into())],
        };
        let own = Some((PathBuf::from("/usr/lib/idn/bin/idn-node"), Vec::new()));
        assert_eq!(node_program_from(hosted.clone(), own.clone()), hosted);
        let found = Helper {
            program: PathBuf::from("/usr/lib/idn/bin/other/idn-node"),
            before: Vec::new(),
            env: Vec::new(),
        };
        let mine = node_program_from(found.clone(), own);
        assert_eq!(mine.program, PathBuf::from("/usr/lib/idn/bin/idn-node"));
        assert!(mine.before.is_empty() && mine.env.is_empty());
        // Started as a host's helper with nothing set in this process: started again so.
        let started = Some((
            PathBuf::from("/opt/app/app"),
            vec!["--idn-helper".to_owned(), "idn-node".to_owned()],
        ));
        let again = node_program_from(found.clone(), started);
        assert_eq!(again.program, PathBuf::from("/opt/app/app"));
        assert_eq!(again.before, ["--idn-helper", "idn-node"]);
        // Not the program here (a host running the Node in its own process): the one found.
        assert_eq!(node_program_from(found.clone(), None), found);
    }
}
