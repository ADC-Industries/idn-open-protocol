//! `idn-switcher`: the video switcher as a program (spec/extensions/idn-switcher.md §S.1):
//! its service ([`crate::service`]) behind the HTTP/JSON API and push channel, on this
//! machine and (with a password) on the network. No UI of its own: the UI is the
//! client's. The program `idn-switcher` is [`main`]; a host program that carries IDN's
//! helpers in its own executable runs [`main_with`] when started with the name
//! `idn-switcher` (`idn_common::paths::set_helper_program`).
//!
//!   idn-switcher [--name NAME] [--format 1080p30|1080p60|2160p30|2160p60|WxH@FPS] [--hdr pq|hlg]
//!                [--port N] [--preview] [--multiview] [--input SOURCE]... [--no-node] [--cpu]
//!                [--lan-password - | --lan-password-env VAR] [--lan-port N] [--no-lan]
//!                [--local-feeds] [--local-cue-web] [--recordings DIR]
//!                [--clips-in-process] [--bad-clip N] [--bad-clip-within S]
//!                [--bad-clip-together S] [--clip-silent S] [--clip-node-away unencrypted|wait]
//!                [--picture-megapixels N] [--picture-mb N] [--picture-wait S] [--open-wait S]
//!                [--mixing auto|linear|coded]
//!   idn-switcher prepare

use crate::SwitcherConfig;
use crate::service::{BadClip, ClipNodeAway, PictureBounds, Service, ServiceConfig, parse_format};
use idn_web::{self as web, Handler, Request, Response, guard::SWITCHER as SW, serve};
use std::net::TcpListener;
use std::process::ExitCode;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

/// How often a Node that wasn't running at the start is looked for.
const NODE_RETRY: Duration = Duration::from_secs(5);

/// How long the switcher waits at its start for a Node that doesn't answer yet (both
/// started with the machine, the switcher first).
const NODE_WAIT: Duration = Duration::from_secs(10);

/// The machine's Node, asked again with growing waits for `wait` at the most, why it
/// didn't answer said once. `None` at once where the Node is turned off for the program
/// (`IDN_NODE=off`).
fn connect_node(wait: Duration) -> Option<idn_open_protocol::node::Node> {
    use idn_open_protocol::cli;
    let until = std::time::Instant::now() + wait;
    cli::node_to_send_with(
        "idn-switcher",
        |why| idn_common::err_line!("{}", cli::waiting_for_node("idn-switcher", why)),
        || std::time::Instant::now() >= until,
    )
}

/// The outputs' encryption of a switcher that `uses` the Node when it hasn't `found` it:
/// every connection is refused, none is left unencrypted. `None`: the Node's, or none
/// asked for. (Its outputs went out unencrypted for as long as it ran.)
fn waiting_config(uses: bool, found: bool) -> Option<idn_open_protocol::secure::SecureConfig> {
    (uses && !found).then(idn_open_protocol::secure::SecureConfig::refusing)
}

/// How often a Node that answered and refused this program is asked again.
const NODE_REFUSED_RETRY: Duration = Duration::from_secs(60);

/// The wait before the Node is looked for again after `e`. One that answered and refused
/// this program (blocked in its panel, another version), or that this account may not
/// use, changes only by hand, and each try is a line in its log: asked again only every
/// [`NODE_REFUSED_RETRY`].
fn node_retry_after(e: &std::io::Error) -> Duration {
    use std::io::ErrorKind::{PermissionDenied, Unsupported};
    if matches!(e.kind(), Unsupported | PermissionDenied) {
        NODE_REFUSED_RETRY
    } else {
        NODE_RETRY
    }
}

/// What to say of the try that failed with `e`: a refusal, once until it changes (the
/// Node not running was said at the start).
fn node_refusal_to_say(e: &std::io::Error, said: &mut Option<String>) -> Option<String> {
    let now = (node_retry_after(e) == NODE_REFUSED_RETRY).then(|| e.to_string());
    let new = now.is_some() && now != *said;
    *said = now;
    new.then(|| said.clone()).flatten()
}

/// Looks for the machine's Node every [`NODE_RETRY`] on a thread of its own until it is
/// reached, then hands it to the service ([`Service::attach_node`]): the site clock, the
/// routable receiver, the desks' feeds, the site's tokens, and its encryption for the
/// outputs and what is opened from then on.
fn look_for_node_later(svc: Arc<Service>) {
    let spawned = std::thread::Builder::new()
        .name("idn-switcher-node".into())
        .spawn(move || {
            let (mut wait, mut said) = (NODE_RETRY, None);
            loop {
                std::thread::sleep(wait);
                match idn_open_protocol::node::Node::connect("idn-switcher") {
                    Ok(n) => {
                        svc.attach_node(Arc::new(n));
                        if !svc.switcher().waits_for_node() {
                            return;
                        }
                        // (Its outputs couldn't take the encryption, said in the log.)
                        wait = NODE_REFUSED_RETRY;
                    }
                    Err(e) => {
                        wait = node_retry_after(&e);
                        if let Some(t) = node_refusal_to_say(&e, &mut said) {
                            idn_common::err_line!(
                                "idn-switcher: the IDN Node refuses this program ({t}); asking again every {} s",
                                wait.as_secs()
                            );
                        }
                    }
                }
            }
        });
    if let Err(e) = spawned {
        idn_common::err_line!("idn-switcher: the IDN Node isn't looked for again ({e})");
    }
}

const USAGE: &str = "\
usage: idn-switcher [--rate 44100|48000|96000] [--name NAME] [--format 1080p30|1080p60|2160p30|2160p60|WxH@FPS] [--hdr pq|hlg]
                    [--port N] [--preview] [--multiview] [--input SOURCE]... [--no-node] [--cpu]
                    [--lan-password - | --lan-password-env VAR] [--lan-port N] [--no-lan]
                    [--local-feeds] [--local-cue-web] [--recordings DIR]
                    [--clips-in-process] [--bad-clip N] [--bad-clip-within S]
                    [--bad-clip-together S] [--clip-silent S] [--clip-node-away unencrypted|wait]
                    [--picture-megapixels N] [--picture-mb N] [--picture-wait S] [--open-wait S]
                    [--mixing auto|linear|coded]
       idn-switcher prepare

  A video switcher for livestreaming: IDN and NDI-Compatible inputs (no fixed limit; each
  received only while in use), scenes of layers (global layers such as a logo in every
  scene), scenes on program and preview, cut, mix, wipe and fade, fade to black, and the
  program out as the IDN or NDI-Compatible source NAME (default \"Switcher\"), to YouTube
  and other RTMP/SRT services, and to recordings. Its API is on http://127.0.0.1:PORT/api/v1/ (default 29210; the push
  channel GET /api/v1/events, a WebSocket); it has no UI of its own.
  --hdr sends the program in HDR (BT.2100 PQ or HLG, 16-bit, its colour described):
  SDR inputs and graphics are mapped in with white at 203 nits (BT.2408); the preview,
  multiview and mixes stay SDR. On the CPU it suits up to 1080p30.
  --input adds a source (\"HOST (name)\" or host:port) at start; --preview also sends the
  preview bus, --multiview the multiview from the start (\"NAME Multiview\", 1080p at about
  15 fps; on and off later with the multiview command; also GET /api/v1/multiview.jpg).
  With a password (8 characters at least, a shorter one refused with a message; read from standard input with
  --lan-password -, or from the environment variable VAR), the API is also
  on the network over HTTPS (https://THIS-MACHINE:29211/, a self-signed certificate);
  API clients log in with POST /api/v1/login {\"password\": …} and keep its cookie.
  On a machine in a site, the network port also opens without a password and takes the
  Site Manager's tokens (Authorization: Bearer idn1…; read-only or full control); the
  same machine needs none. --no-lan keeps it closed. Every change is written in
  audit.jsonl in its folder (GET /api/v1/audit). Uses this machine's IDN Node for encryption,
  which it waits for up to 10 s; without one after that its outputs take no receiver until
  the Node answers, as they would be unencrypted. --no-node: no Node is asked, and they are.
  The program is composited on the GPU where there is one (2160p60), else, or with
  --cpu, on the CPU (1080p60, 2160p30).
  --mixing: how the GPU mixes the program: in linear light, on its coded samples, or auto
  (the default): linear where a trial at the start shows that the GPU keeps up with it. The
  CPU mixes coded samples only. Without it, as last set with the compositor_mixing command.
  --rate: its sound's sample rate (default: the machine's, from its IDN Node, else 48000),
  taken at start (a change of the machine's applies at its next start).
  A title's own data source (not an IDN Data feed) is an http(s) address, or a file in
  the switcher's folder or the machine's media folder; an address (and each of its
  redirects) is never read from this machine itself, nor from a link-local address
  (169.254.x.x), unless --local-feeds.
  A cue's web request and OSC message (the show's http and osc actions) never go to this
  machine itself unless --local-cue-web (a presentation program on the same PC).
  Local files and folders (file inputs, lists, slideshows, title pictures, recordings)
  only in the switcher's folder, the machine's media folder or the recordings folder;
  network addresses (rtsp://, srt://, http(s)://, …) as before.
  --recordings: the switcher's own folder for recordings (default: Videos/IDN Recordings
  in the user's home), on this machine; the machine's cloud backup copies it. Used when
  there is no media library on this machine, or recordings_place is set to folder.
  Each file or list input is played by a program of its own, idn-codec next to this one: a
  file whose decoding crashes ends that program alone, which is started again. One that
  ended it --bad-clip times (3; 0: never given up) within --bad-clip-within seconds (60)
  isn't played until it changes or is started by hand; players of several inputs ended
  within --bad-clip-together seconds (2) count once, and the last try is decoded in
  software. A player silent for --clip-silent seconds (5; 0: never) hangs, and is ended and
  counted. One that starts while this machine's IDN Node is away plays after 2 s and sends to
  this switcher unencrypted, on 127.0.0.1 only, until the Node is back;
  --clip-node-away wait: it waits for the Node, and its input stands still.
  --clips-in-process: files are
  decoded in the switcher itself: one copy less of each picture, and those decoded on the
  GPU stay there; a file whose decoding crashes then ends the switcher.
  Picture files (stills, slides, titles' pictures, masks) are each read by idn-codec too,
  by the same rules. One of more than --picture-megapixels (120) or --picture-mb (512)
  isn't read; one that takes longer than --picture-wait seconds (20) counts as one that
  crashed, unless its disk or server is what is slow.
  A new input whose file, list or slideshow hasn't opened within --open-wait seconds (5: a
  network share whose server is gone, say) is added all the same, and comes in once it has.
  On this machine a request carrying a site token runs as its holder, with its scope;
  the saved-destination and Planning Center settings, and address_whole (an address with
  its stream key or password), need this machine (no token) or the network password, not
  a site token.
  prepare: starts no switcher; compiles the compositor's shaders on this machine's GPU, so
  that the driver has them in its cache and the first start is as quick as any other. Run
  it once after an install or an update (of IDN or of the GPU's driver), as the account
  the switcher runs as. It prints the GPU and the time; status 1 without a usable GPU.";

/// The service behind HTTP, with the network's logins (with a password).
struct App {
    svc: Arc<Service>,
    lan: Option<idn_web::PasswordGate>,
}

impl App {
    /// A request on this machine: `local` (everything), or, carrying a site token, its
    /// holder with its scope (a token was ignored here).
    fn handle(&self, r: Request) -> Response {
        match self.svc.local_caller(&r) {
            Ok(who) => self.svc.handle_as(r, who),
            Err(no) => no,
        }
    }

    /// A request from the network (HTTPS): logged in or with a site token, it is served
    /// as on this machine, as its caller may (idn-site-manager.md §SM.3.5).
    fn lan_request(&self, r: Request) -> Response {
        web::lan::front(
            self.lan.as_ref(),
            r,
            &|m| idn_common::err_line!("idn-switcher: {m}"),
            |r, who| self.svc.handle_as(r, who),
        )
    }
}

/// The command line's arguments (not the program's name), read as
/// `idn_open_protocol::cli::Args` reads a program's own: `--version` first answers, and a
/// bad or missing value prints the usage and ends the process with status 2.
struct Args {
    it: std::vec::IntoIter<String>,
}

impl Args {
    fn new(args: Vec<String>) -> Args {
        if args.first().is_some_and(|a| a == "--version") {
            println!(
                "idn-switcher {} - {}",
                idn_open_protocol::VERSION,
                idn_open_protocol::build_line()
            );
            idn_common::log::exit(0);
        }
        Args {
            it: args.into_iter(),
        }
    }

    /// Prints `msg` and the usage, then ends with status 2.
    fn fail(&self, msg: &str) -> ! {
        idn_common::err_line!("{msg}\n{USAGE}");
        idn_common::log::exit(2)
    }

    /// The value following `flag`, parsed.
    fn value<T: FromStr>(&mut self, flag: &str) -> T {
        match self.it.next() {
            Some(v) => v
                .parse()
                .unwrap_or_else(|_| self.fail(&format!("invalid value for {flag}: {v}"))),
            None => self.fail(&format!("missing value for {flag}")),
        }
    }
}

impl Iterator for Args {
    type Item = String;
    fn next(&mut self) -> Option<String> {
        self.it.next()
    }
}

/// The program `idn-switcher`: [`main_with`] with this process's arguments. One that isn't
/// UTF-8 is refused with the usage (status 2).
pub fn main() -> ExitCode {
    let mut args = Vec::new();
    for a in std::env::args_os().skip(1) {
        match a.into_string() {
            Ok(a) => args.push(a),
            Err(a) => {
                idn_common::err_line!(
                    "argument {:?} is not valid UTF-8 (use a UTF-8 name)\n{USAGE}",
                    a.to_string_lossy()
                );
                return ExitCode::from(2);
            }
        }
    }
    main_with(args)
}

/// The helper `idn-switcher`'s whole program, with its arguments (not the program's
/// name): to be run in a process of its own, by a host program started with the helper's
/// name (`idn_common::paths::set_helper_program`), never inside a process that has other
/// work. It may end the process itself (`std::process::exit`: a bad argument, the API's
/// port taken); it returns only for `--help` and `--version`, and otherwise runs until the
/// process is stopped. With `prepare` first it starts no switcher, makes the GPU ready
/// (`idn_switcher::prepare_gpu`) and returns: status 0, 1 without a usable GPU.
pub fn main_with(args: impl IntoIterator<Item = String>) -> ExitCode {
    let args: Vec<String> = args.into_iter().collect();
    if let Some(("prepare", rest)) = args.split_first().map(|(a, rest)| (a.as_str(), rest)) {
        let (status, text) = prepare_command(rest, prepare);
        if status == 0 {
            println!("{text}");
        } else {
            idn_common::err_line!("{text}");
        }
        return ExitCode::from(status);
    }
    run(args);
    ExitCode::SUCCESS
}

/// The command `prepare` with the arguments after it, `prepare` doing the work: its exit
/// status, and what it prints (to standard error unless 0).
fn prepare_command(
    rest: &[String],
    prepare: impl FnOnce() -> Result<String, String>,
) -> (u8, String) {
    match rest.first().map(String::as_str) {
        Some("-h" | "--help") => (0, USAGE.to_owned()),
        Some(other) => (
            2,
            format!("idn-switcher: prepare: unknown argument {other:?}\n{USAGE}"),
        ),
        None => match prepare() {
            Ok(line) => (0, format!("idn-switcher: {line}")),
            Err(e) => (1, format!("idn-switcher: nothing prepared: {e}")),
        },
    }
}

/// The GPU made ready; the line that says so.
#[cfg(feature = "gpu")]
fn prepare() -> Result<String, String> {
    // Freed memory given back to the system, and the library's diagnostics to standard
    // error, as for a switcher.
    let _ = idn_common::memory::tune();
    idn_open_protocol::log::set_logger(idn_open_protocol::log::eprint_logger);
    let report = crate::prepare_gpu()?;
    for what in &report.left_out {
        idn_common::err_line!("idn-switcher: not on this GPU: {what}");
    }
    Ok(report.to_string())
}

/// Without the GPU compositor there is nothing to make ready.
#[cfg(not(feature = "gpu"))]
fn prepare() -> Result<String, String> {
    Err("this build has no GPU compositor".into())
}

fn run(args: Vec<String>) {
    // Freed memory given back to the system, not held by glibc (idn_common::memory).
    let _ = idn_common::memory::tune();
    // The library's diagnostics to standard error (the service manager's journal).
    idn_open_protocol::log::set_logger(idn_open_protocol::log::eprint_logger);
    // Its log file and crash reports (§N.16).
    idn_open_protocol::diag::init("idn-switcher");
    #[cfg(feature = "ffmpeg")]
    idn_ffmpeg::keep_frame_memory();
    let mut cfg = SwitcherConfig::default();
    let mut format_given = false;
    let (mut port, mut inputs, mut use_node) = (idn_common::ports::SWITCHER, Vec::new(), true);
    let (mut lan_password, mut lan_port) = (None::<String>, idn_common::ports::SWITCHER_LAN);
    let mut no_lan = false;
    let mut recordings = None::<std::path::PathBuf>;
    let mut mixing = None;
    let (mut clips_in_process, mut bad_clip) = (false, BadClip::default());
    let mut clip_node_away = ClipNodeAway::default();
    let mut pictures = PictureBounds::default();
    let mut open_wait = None;
    // Its sound's rate (§N.40): its own (`--rate`), else the machine's (`--machine-rate`
    // from its Node service, else asked of the Node), else 48 kHz.
    let (mut own_rate, mut machine_rate) = (None::<u32>, None::<u32>);
    // (Bad or missing values print the usage and stop; `--version` answers.)
    let mut it = Args::new(args);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--name" => cfg.name = it.value::<String>(&a),
            "--format" => {
                let v = it.value::<String>(&a);
                let (w, h, fps) = parse_format(&v).unwrap_or_else(|| {
                    idn_common::err_line!(
                        "idn-switcher: format {v:?}: 1080p30, 1080p60, 2160p30, 2160p60 or WxH@FPS"
                    );
                    idn_common::log::exit(2)
                });
                (cfg.width, cfg.height, cfg.fps) = (w, h, fps);
                format_given = true;
            }
            "--hdr" => {
                cfg.hdr = match it.value::<String>(&a).to_ascii_lowercase().as_str() {
                    "pq" => idn_open_protocol::color::Transfer::Pq,
                    "hlg" => idn_open_protocol::color::Transfer::Hlg,
                    "sdr" | "off" => idn_open_protocol::color::Transfer::Sdr,
                    v => {
                        idn_common::err_line!("idn-switcher: --hdr {v:?}: pq or hlg");
                        idn_common::log::exit(2)
                    }
                }
            }
            "--mixing" => {
                let v = it.value::<String>(&a).to_ascii_lowercase();
                match crate::mixing::MixingSetting::parse(&v) {
                    Ok(s) => mixing = Some(s),
                    Err(e) => {
                        idn_common::err_line!("idn-switcher: --mixing: {e}");
                        idn_common::log::exit(2)
                    }
                }
            }
            "--port" => port = it.value(&a),
            "--preview" => cfg.preview_output = true,
            "--multiview" => cfg.multiview_output = true,
            "--input" => inputs.push(it.value::<String>(&a)),
            "--no-node" => use_node = false,
            "--rate" => match idn_open_protocol::node::rate::parse(&it.value::<String>(&a)) {
                Some(r) => own_rate = Some(r),
                None => {
                    idn_common::err_line!("idn-switcher: --rate: 44100, 48000 or 96000");
                    idn_common::log::exit(2);
                }
            },
            "--machine-rate" => {
                machine_rate = idn_open_protocol::node::rate::parse(&it.value::<String>(&a))
            }
            "--cpu" => cfg.gpu = false,
            "--local-feeds" => cfg.data_access.local = true,
            "--local-cue-web" => cfg.local_cue_web = true,
            "--recordings" => recordings = Some(it.value::<String>(&a).into()),
            "--clips-in-process" => clips_in_process = true,
            "--bad-clip" => bad_clip.deaths = it.value(&a),
            "--bad-clip-within" => {
                bad_clip.within = Duration::from_secs(it.value::<u64>(&a).max(1));
            }
            "--bad-clip-together" => bad_clip.together = Duration::from_secs(it.value(&a)),
            "--clip-silent" => bad_clip.silent = Duration::from_secs(it.value(&a)),
            "--clip-node-away" => clip_node_away = it.value(&a),
            "--picture-megapixels" => {
                pictures.pixels = it.value::<u64>(&a).max(1).saturating_mul(1_000_000);
            }
            "--picture-mb" => pictures.bytes = it.value::<u64>(&a).max(1).saturating_mul(1 << 20),
            "--picture-wait" => {
                pictures.within = Duration::from_secs(it.value::<u64>(&a).max(1));
            }
            "--open-wait" => {
                open_wait = Some(Duration::from_secs(it.value::<u64>(&a).clamp(1, 3600)));
            }
            "--lan-port" => lan_port = it.value(&a),
            "--no-lan" => no_lan = true,
            // Never on the command line itself: process listings show it.
            "--lan-password" => {
                lan_password = Some(
                    web::lan::password_arg(&it.value::<String>(&a)).unwrap_or_else(|e| {
                        idn_common::err_line!("idn-switcher: {e}");
                        idn_common::log::exit(2)
                    }),
                )
            }
            "--lan-password-env" => {
                let var = it.value::<String>(&a);
                lan_password = std::env::var(&var).ok().filter(|p| !p.is_empty());
                // Said, as a short one is: else nothing tells why logins fail.
                if lan_password.is_none() {
                    idn_common::err_line!(
                        "idn-switcher: {var} is not set (or empty): no LAN password"
                    );
                }
            }
            "-h" | "--help" => {
                println!("{USAGE}");
                return;
            }
            "--version" => {
                println!(
                    "idn-switcher {} - {}",
                    env!("CARGO_PKG_VERSION"),
                    idn_open_protocol::build_line()
                );
                return;
            }
            other => {
                idn_common::err_line!("idn-switcher: unknown argument {other:?}\n{USAGE}");
                idn_common::log::exit(2)
            }
        }
    }
    // The API's port first: taken (a switcher already running), the program ends here,
    // before any thread starts (exiting with the engine and the GPU's driver running
    // aborted the process).
    let listener = TcpListener::bind(("127.0.0.1", port)).unwrap_or_else(|e| {
        idn_common::err_line!("idn-switcher: port {port}: {e}");
        idn_common::log::exit(1)
    });
    // The machine's site encryption, the site clock and the desks' feeds, through its
    // Node: waited for a moment, then looked for again until it is there (below; not with
    // `IDN_NODE=off`).
    let node_off = idn_open_protocol::node::endpoints().is_empty();
    let node = use_node
        .then(|| connect_node(NODE_WAIT))
        .flatten()
        .map(Arc::new);
    if use_node && node_off {
        idn_common::err_line!(
            "idn-switcher: the IDN Node is turned off: no site encryption, no site clock, no desks' sound feeds"
        );
    }
    // (A token check for one still to come too: the network port opens once it is there.)
    let with_node = node.is_some();
    let waiting = waiting_config(use_node && !node_off, with_node);
    let look_for_node = waiting.is_some();
    if look_for_node {
        idn_common::err_line!(
            "idn-switcher: its outputs take no receiver until the IDN Node answers (--no-node: without one, and unencrypted); looking for it every {} s",
            NODE_RETRY.as_secs()
        );
        cfg.secure = waiting;
    }
    // The format set from the API (`format`), unless given here.
    if !format_given
        && let Some((w, h, fps, _)) =
            crate::service::saved_format(&idn_common::paths::program_dir("switcher"))
    {
        (cfg.width, cfg.height, cfg.fps) = (w, h, fps);
    }
    let svc = Service::start(ServiceConfig {
        switcher: cfg.clone(),
        dir: None,
        inputs,
        node,
        no_node: !use_node,
        rate: own_rate,
        machine_rate,
        recordings,
        clips_in_process,
        bad_clip,
        clip_node_away,
        pictures,
        open_wait,
        mixing,
    })
    .unwrap_or_else(|e| {
        idn_common::err_line!("idn-switcher: {e}");
        idn_common::log::exit(1)
    });
    svc.ends_for_a_format();
    // Its settings copied once a day, 14 days kept (idn-node.md §N.42).
    idn_common::fsutil::keep_daily_settings_copies(svc.dir());
    // The network's front: the password's logins, and the site's tokens (with a Node).
    let tokens = ((with_node || look_for_node) && !no_lan).then(|| svc.token_check_to_come());
    // A password under the minimum is refused, but the program runs on (a service that
    // stopped would be restarted again and again): the network then
    // takes only site tokens.
    let password = lan_password
        .filter(|p| !p.is_empty() && !no_lan)
        .filter(|p| {
            web::check_password_rules(p)
                .map_err(|e| idn_common::err_line!("idn-switcher: LAN password not taken: {e}"))
                .is_ok()
        });
    let has_password = password.is_some();
    let lan = match (password, tokens.clone()) {
        (Some(p), t) => {
            let g = web::PasswordGate::new(&p, web::login_life(), SW.session(), SW.header)
                .unwrap_or_else(|e| {
                    idn_common::err_line!("idn-switcher: {e}");
                    idn_common::log::exit(1)
                });
            Some(match t {
                Some(t) => g.with_tokens(t),
                None => g,
            })
        }
        (None, Some(t)) => Some(web::PasswordGate::tokens_only(t, SW.session(), SW.header)),
        (None, None) => None,
    };
    // A Node not running at the start, looked for until it is (a switcher started before
    // its Node stayed on its own clock, without the desks' sound, for good; a lab check).
    if look_for_node {
        look_for_node_later(svc.clone());
    }
    let api = Arc::new(App { svc, lan });
    let handler: Handler = {
        let api = api.clone();
        Arc::new(move |r: Request| api.handle(r))
    };
    let stop = Arc::new(AtomicBool::new(false));
    serve(listener, None, handler, stop.clone()).unwrap_or_else(|e| {
        idn_common::err_line!("idn-switcher: {e}");
        idn_common::log::exit(1)
    });
    // On the network: at once with a password; else once the machine is in a site (its
    // tokens can be checked).
    if api.lan.is_some() {
        let handler: Handler = {
            let api = api.clone();
            Arc::new(move |r: Request| api.lan_request(r))
        };
        web::lan::start_when(
            &api.svc.dir(),
            "IDN Switcher",
            lan_port,
            stop.clone(),
            handler,
            move || has_password || tokens.as_ref().is_some_and(|t| t.available()),
            |m| idn_common::out_line!("idn-switcher: {m}"),
        );
    }
    idn_common::out_line!(
        "idn-switcher: program {:?} at {}x{} {}/{} fps; API http://127.0.0.1:{port}/api/v1/",
        cfg.name,
        cfg.width,
        cfg.height,
        cfg.fps.0,
        cfg.fps.1
    );
    // Ctrl+C or a service stop: recordings finish their last fragment, streams close.
    let _closing = {
        let svc = api.svc.clone();
        idn_open_protocol::shutdown::register(move || svc.close(Duration::from_secs(5)))
    };
    // Finishing every recording may take as long as the close itself.
    idn_open_protocol::shutdown::allow(Duration::from_secs(6));
    idn_open_protocol::shutdown::install();
    loop {
        std::thread::park();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Error, ErrorKind};

    /// The arguments read are the ones given, not this process's.
    #[test]
    fn the_arguments_are_the_ones_given() {
        let mut it = Args::new(vec!["--port".into(), "29300".into(), "--cpu".into()]);
        assert_eq!(it.next().as_deref(), Some("--port"));
        assert_eq!(it.value::<u16>("--port"), 29300);
        assert_eq!(it.next().as_deref(), Some("--cpu"));
        assert_eq!(it.next(), None);
    }

    /// What a clip's player does without the Node: one of two words, the default the first.
    #[test]
    fn what_clips_do_without_the_node() {
        let mut it = Args::new(vec!["wait".into(), "unencrypted".into()]);
        let mut next = || it.value::<ClipNodeAway>("--clip-node-away");
        assert_eq!(next(), ClipNodeAway::Wait);
        assert_eq!(next(), ClipNodeAway::Unencrypted);
        assert_eq!(ClipNodeAway::default(), ClipNodeAway::Unencrypted);
        for no in ["", "Wait", "encrypted"] {
            assert!(no.parse::<ClipNodeAway>().is_err(), "{no}");
        }
    }

    /// `prepare`: its line with status 0, why not with status 1, and the usage for an
    /// argument it doesn't have (status 2) or `--help`, with nothing prepared.
    #[test]
    fn prepare_answers_with_a_line_and_a_status() {
        let done = || Ok("GPU X prepared in 0.2 s".to_owned());
        let no_gpu = || Err("no GPU: none found".to_owned());
        let never = || -> Result<String, String> { panic!("nothing is prepared") };
        assert_eq!(
            prepare_command(&[], done),
            (0, "idn-switcher: GPU X prepared in 0.2 s".to_owned())
        );
        assert_eq!(
            prepare_command(&[], no_gpu),
            (
                1,
                "idn-switcher: nothing prepared: no GPU: none found".to_owned()
            )
        );
        let (status, text) = prepare_command(&["--port".to_owned()], never);
        assert_eq!(status, 2);
        assert!(
            text.contains("\"--port\"") && text.contains(USAGE),
            "{text}"
        );
        let help = prepare_command(&["--help".to_owned()], never);
        assert_eq!(help, (0, USAGE.to_owned()));
        assert!(USAGE.contains("idn-switcher prepare"));
    }

    /// Only a switcher that uses the Node and didn't find it refuses its receivers.
    #[test]
    fn outputs_wait_only_for_a_node_that_is_used() {
        assert!(waiting_config(true, false).is_some_and(|s| s.is_refusing()));
        assert!(waiting_config(true, true).is_none());
        assert!(waiting_config(false, false).is_none());
    }

    /// A Node not running is looked for often; one that refused this program is asked
    /// again rarely, and its refusal said once until it changes.
    #[test]
    fn a_refusing_node_is_asked_rarely_and_said_once() {
        let gone = Error::new(ErrorKind::NotFound, "no IDN Node");
        let blocked = Error::new(ErrorKind::Unsupported, "IDN Node refused: blocked");
        let version = Error::new(ErrorKind::Unsupported, "IDN Node refused: version");
        assert_eq!(node_retry_after(&gone), NODE_RETRY);
        assert_eq!(node_retry_after(&blocked), NODE_REFUSED_RETRY);
        let mut said = None;
        assert_eq!(node_refusal_to_say(&gone, &mut said), None);
        let first = node_refusal_to_say(&blocked, &mut said);
        assert_eq!(first.as_deref(), Some("IDN Node refused: blocked"));
        assert_eq!(node_refusal_to_say(&blocked, &mut said), None);
        assert!(node_refusal_to_say(&version, &mut said).is_some());
        // Gone and refusing again: said again.
        assert_eq!(node_refusal_to_say(&gone, &mut said), None);
        assert!(node_refusal_to_say(&version, &mut said).is_some());
    }
}
