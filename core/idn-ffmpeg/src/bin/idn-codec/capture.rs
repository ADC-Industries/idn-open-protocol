//! `idn-codec capture`: a screen or webcam sent as a source; the displays, devices and encoders here.

use super::*;
use idn_ffmpeg::capture::{Capture, CaptureConfig, Source};

/// `capture`: a screen or webcam as a source (R.19). Ends with status 4 when the device
/// goes away, for whoever runs it (the session agent: `idn-session`, `idn session`) to
/// start it again.
pub(super) fn capture(mut args: idn_open_protocol::cli::Args) {
    let Some(CaptureArgs {
        src,
        name,
        port,
        secs,
        mdns,
        no_node,
        mut cfg,
        control,
        sound,
        fps_given,
    }) = capture_args(&mut args)
    else {
        return;
    };
    // The sound first, before any thread of this program starts (on Linux it aims the
    // sound server's device through the environment while it opens, then takes that
    // back): its blocks go to the source once it is there.
    let to: Arc<std::sync::OnceLock<Arc<idn_open_protocol::api::Output>>> = Arc::default();
    let _sound = sound.then(|| desktop_sound(to.clone())).flatten();
    let node = (!no_node)
        .then(|| idn_open_protocol::node::Node::connect("idn capture").ok())
        .flatten();
    let ff = Arc::new(Ffmpeg::probe());
    let p = Publisher::new(PublisherConfig {
        mdns,
        secure: node.as_ref().map(|n| n.secure_config()),
        ..Default::default()
    })
    .unwrap_or_else(|e| args.fail(&format!("publisher: {e}")));
    if control && !matches!(src, Source::Screen(_)) {
        args.fail("--control is for a screen");
    }
    if cfg.game && !fps_given {
        cfg.fps = 120;
    }
    let mut cap = Capture::start(
        &p,
        OutputConfig {
            port,
            remote_control: control,
            ..OutputConfig::new(&name)
        },
        &src,
        cfg.clone(),
        ff,
    )
    .unwrap_or_else(|e| {
        eprintln!("idn capture: {e}");
        std::process::exit(4)
    });
    let _ = to.set(cap.output().clone());
    eprintln!(
        "capturing {} as \"{}\" on port {}",
        cap.what,
        cap.output().name(),
        cap.output().port()
    );
    // Control (R.25): the site's receivers' keyboard and mouse, onto this screen, each
    // receiver's once the person here allows it (or the site's unattended setting is on).
    let mut consent = Consent::new(!no_node);
    let mut portal_pointer = false;
    let mut control =
        control.then(|| take_control(&mut cap, &src, &mut consent, &mut portal_pointer));
    // (The pointer's area from the screen share's own report: followed below.)
    let follows_share = control.is_some() && cap.shared_area().is_some() && !portal_pointer;
    let start = Instant::now();
    let mut said = Instant::now();
    // For games, the input's way at real-time priority too.
    if cfg.game && control.is_some() {
        idn_common::rt::audio_this_thread();
    }
    let mut remote = Remote {
        probes: Vec::new(),
        pads_said: false,
        held: idn_input::Held::default(),
        viewers: cap.output().receivers(),
    };
    let mut sound_said = (0u64, 0u64);
    while start.elapsed() < Duration::from_secs(secs) {
        if control.is_none() {
            std::thread::sleep(Duration::from_secs(1));
        }
        if let Some(ctl) = control.as_mut() {
            remote.relay(&cap, ctl, &mut consent);
        }
        if let Some(why) = cap.ended() {
            eprintln!("\nidn capture: {why}");
            if let Some((inj, _, _)) = control.as_mut() {
                for e in remote.held.release() {
                    let _ = inj.inject(&e);
                }
            }
            consent.close_questions();
            std::process::exit(4);
        }
        if said.elapsed() >= Duration::from_secs(1) {
            said = Instant::now();
            once_a_second(
                &cap,
                &mut control,
                follows_share,
                _sound.as_ref(),
                &mut sound_said,
                start,
            );
        }
    }
    eprintln!();
}

/// `capture`'s arguments for a source.
struct CaptureArgs {
    src: Source,
    name: String,
    port: u16,
    secs: u64,
    mdns: Option<bool>,
    no_node: bool,
    cfg: CaptureConfig,
    control: bool,
    sound: bool,
    fps_given: bool,
}

/// `capture`'s arguments read; `None` when they asked for a list (printed).
fn capture_args(args: &mut idn_open_protocol::cli::Args) -> Option<CaptureArgs> {
    let (mut src, mut name, mut port, mut secs, mut mdns, mut no_node) =
        (None::<Source>, None::<String>, 0u16, u64::MAX, None, false);
    let mut cfg = CaptureConfig::default();
    let mut control = false;
    let mut sound = false;
    let mut fps_given = false;
    while let Some(a) = args.next() {
        match a.as_str() {
            // The encoders that work here, by processor (the Node's panel offers their
            // formats): `gpu|cpu TAB codec TAB by`.
            "encoders" => {
                list_encoders(args.next());
                return None;
            }
            // This computer's displays with their identity (the Node's panel offers them).
            "screens" => {
                list_screens(args.next().as_deref() == Some("--tsv"));
                return None;
            }
            "devices" => {
                list_devices(args);
                return None;
            }
            "--screen" => src = Some(Source::Screen(args.value("--screen"))),
            "--webcam" => src = Some(Source::Webcam(args.value("--webcam"))),
            "--name" => name = Some(args.value("--name")),
            "--fps" => {
                cfg.fps = args.value("--fps");
                fps_given = true;
            }
            "--game" => cfg.game = true,
            "--size" => {
                let v: String = args.value("--size");
                cfg.size = idn_common::text::parse_size(&v).map(|(w, h)| (w as _, h as _));
                if cfg.size.is_none() {
                    args.fail("--size WxH");
                }
            }
            "--no-pointer" => cfg.pointer = false,
            // The site's receivers may use the screen's keyboard and mouse (R.25).
            "--control" => {
                control = true;
                cfg.control = true;
            }
            // This computer's own sound on the screen's source (a remote session hears
            // the computer it controls).
            "--sound" => sound = true,
            "--encoding" => {
                let e: String = args.value("--encoding");
                cfg.encoding = Some(
                    Encoding::from_name(&e)
                        .unwrap_or_else(|| args.fail("--encoding auto|offer|cpu|force")),
                );
            }
            "--format" => {
                let f: String = args.value("--format");
                cfg.format = Some(
                    idn_open_protocol::node::video::Format::from_name(&f)
                        .unwrap_or_else(|| args.fail("--format auto|speedhq|h264|hevc|av1")),
                );
            }
            "--port" => port = args.value("--port"),
            "--seconds" => secs = args.value("--seconds"),
            "--no-mdns" => mdns = Some(false),
            "--no-node" => no_node = true,
            _ => args.help(),
        }
    }
    let src = src.unwrap_or_else(|| {
        args.fail("--screen N or --webcam NAME (idn capture devices lists them)")
    });
    let name = name.unwrap_or_else(|| match &src {
        Source::Screen(n) => format!("Screen {n}"),
        Source::Webcam(n) => n.trim_start_matches("/dev/").to_owned(),
    });
    if sound && !matches!(src, Source::Screen(_)) {
        args.fail("--sound is for a screen");
    }
    Some(CaptureArgs {
        src,
        name,
        port,
        secs,
        mdns,
        no_node,
        cfg,
        control,
        sound,
        fps_given,
    })
}

/// `capture encoders [--tsv|--bench]`: the encoders that work here, by processor.
fn list_encoders(opt: Option<String>) {
    if opt.as_deref() == Some("--bench") {
        #[cfg(feature = "gpu")]
        bench_gpu_encoders();
        #[cfg(not(feature = "gpu"))]
        eprintln!("idn capture encoders --bench: this idn-codec was built without the GPU");
        return;
    }
    let tsv = opt.as_deref() == Some("--tsv");
    let ff = Ffmpeg::probe();
    let all = ff
        .encoders()
        .iter()
        .map(|e| ("gpu", e))
        .chain(ff.cpu_encoders().iter().map(|e| ("cpu", e)));
    for (p, (c, b)) in all {
        if tsv {
            println!("{p}\t{}\t{}", c.name(), b.label());
        } else {
            println!("{p}: {} ({})", c.name(), b.label());
        }
    }
    if !tsv {
        for (c, b) in ff.gpu_alternatives() {
            println!("gpu, also: {} ({})", c.name(), b.label());
        }
    }
}

/// `capture screens [--tsv]`: this computer's displays with their identity.
fn list_screens(tsv: bool) {
    for d in idn_ffmpeg::screens::displays() {
        if tsv {
            println!(
                "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                d.id,
                d.name,
                d.width,
                d.height,
                d.hz.unwrap_or(0),
                u8::from(d.primary),
                d.position,
                d.connector
            );
        } else {
            println!(
                "  {:<20} {}{}: {} (screen {}, {})",
                d.id,
                d.name,
                if d.primary { " (main)" } else { "" },
                idn_ffmpeg::screens::mode_text(&d),
                d.position,
                d.connector
            );
        }
    }
}

/// `capture devices`: the webcams and screens that can be captured here.
fn list_devices(args: &idn_open_protocol::cli::Args) {
    match idn_ffmpeg::capture::devices() {
        Ok(d) => {
            println!(
                "webcams{}:",
                if d.webcams.is_empty() {
                    " (none found)"
                } else {
                    ""
                }
            );
            for (n, desc) in d.webcams {
                println!(
                    "  {n}{}",
                    if desc.is_empty() {
                        String::new()
                    } else {
                        format!("   ({desc})")
                    }
                );
            }
            println!(
                "screens{}:",
                if d.screens.is_empty() {
                    " (none: no desktop session here)"
                } else {
                    ""
                }
            );
            for (n, desc) in d.screens {
                println!("  {n}   ({desc})");
            }
        }
        Err(e) => args.fail(&e.to_string()),
    }
}

/// The screen's keyboard and mouse taken by the site's receivers (R.25): the injector,
/// the mapping onto the screen's area, and the events used and refused.
type Controlling = (
    Box<dyn idn_input::Injector>,
    idn_input::control::ControlMapper,
    (u64, usize),
);

/// The injector for the site's receivers' keyboard and mouse, and the screen's area it
/// maps onto. `portal_pointer` is set when the desktop's portal places the pointer.
fn take_control(
    cap: &mut Capture,
    src: &Source,
    consent: &mut Consent,
    portal_pointer: &mut bool,
) -> Controlling {
    // A Wayland desktop's own (the portal, with the screen): its pointer is placed in
    // the shared screen's picture. Else this machine's injector, onto the screen's
    // area of the desktop.
    let (inj, area) = match cap.take_injector() {
        Some(i) => {
            *portal_pointer = true;
            (i, (0.0, 0.0, 1.0, 1.0))
        }
        None => {
            // The display the capture shows, found the same way (its id, or its
            // position in the same list): the pointer lands on the screen sent.
            let area = match src {
                // The screen the desktop's screen share gave (Wayland without a
                // remote-control portal): where it says it is.
                _ if cap.shared_area().is_some() => {
                    let (x, y, w, h) = cap.shared_area().unwrap_or_default();
                    idn_input::control::display_area(x, y, w, h)
                }
                Source::Screen(w) => match idn_ffmpeg::screens::resolve(w) {
                    Some(d) => idn_input::control::display_area(d.x, d.y, d.width, d.height),
                    None => idn_input::control::screen_area(
                        w.parse::<usize>().map_or(0, |n| n.saturating_sub(1)),
                    ),
                },
                Source::Webcam(_) => idn_input::control::screen_area(0),
            };
            (idn_input::injector(), area)
        }
    };
    eprintln!(
        "keyboard and mouse: the site's receivers may use this screen{}",
        if consent.unattended_now() {
            " (unattended: without asking)"
        } else {
            ", once the person here allows each"
        }
    );
    (
        inj,
        idn_input::control::ControlMapper::new(area),
        (0u64, 0usize),
    )
}

/// What the capture keeps for the site's receivers' keyboard and mouse.
struct Remote {
    /// Latency probes (R.25 stage 2): answered after the picture sent next.
    probes: Vec<(u32, u64)>,
    pads_said: bool,
    /// What viewers hold down here, let go of when one of them goes (E3-1).
    held: idn_input::Held,
    viewers: usize,
}

impl Remote {
    /// The receivers' control events since the last look, onto this screen (those the
    /// person here allowed), probes answered, and what a viewer that went held let go.
    fn relay(&mut self, cap: &Capture, ctl: &mut Controlling, consent: &mut Consent) {
        let (inj, map, (used, refused)) = ctl;
        // Each event as it comes (it used to wait up to 10 ms for the next look).
        let (got, r) = cap.output().wait_control(Duration::from_millis(5));
        let events: Vec<idn_open_protocol::remote::Control> = got
            .into_iter()
            .filter(|m| consent.allows(&m.receiver))
            .flat_map(|m| m.events)
            .collect();
        for e in &events {
            if let idn_open_protocol::remote::Control::Probe(id) = e
                && self.probes.len() < 64
            {
                self.probes.push((*id, cap.sent()));
            }
        }
        let now_sent = cap.sent();
        self.probes.retain(|&(id, at)| {
            let due = now_sent > at;
            if due {
                let _ = cap
                    .output()
                    .send_metadata(&idn_open_protocol::remote::probe_answer(id));
            }
            !due
        });
        if r > 0 && *refused == 0 {
            eprintln!("\nidn capture: control from outside the site, left out");
        }
        *refused += r;
        for e in events.iter().filter_map(|c| map.map(c)) {
            // Ctrl+Alt+Del on Windows: only a service may raise it, so the Node does
            // (it runs as one); asked here, the injector tries itself if it can't.
            if cfg!(windows) && e == idn_input::Event::Cad {
                let by_node = idn_open_protocol::node::Node::connect("idn capture")
                    .and_then(|n| n.request(idn_open_protocol::xml::Element::new("sas")));
                match by_node {
                    Ok(_) => {
                        *used += 1;
                        continue;
                    }
                    Err(err) => {
                        eprintln!("\nidn capture: Ctrl+Alt+Del through the Node: {err}")
                    }
                }
            }
            if let Err(err) = inj.inject(&e) {
                // (Gamepads where they can't be made: said once.)
                // (No input here at all, e.g. no uinput device: said once too.)
                let pad = matches!(e, idn_input::Event::Pad { .. })
                    || err.kind() == std::io::ErrorKind::Unsupported;
                if !pad || !std::mem::replace(&mut self.pads_said, true) {
                    eprintln!("\nidn capture: input: {err}");
                }
            } else {
                self.held.note(&e);
            }
            *used += 1;
        }
        // A viewer gone (its connection dropped, it crashed): what was held let go,
        // and the answers for those gone forgotten (asked again if they come back).
        let now_viewers = cap.output().receivers();
        if now_viewers < self.viewers {
            if !self.held.is_empty() {
                for e in self.held.release() {
                    let _ = inj.inject(&e);
                }
            }
            // (Every receiver still here, by the name its control messages carry:
            // the ones with no health report yet, NDI's, too.)
            let here: Vec<String> = cap
                .output()
                .listeners()
                .into_iter()
                .map(|l| l.name)
                .collect();
            consent.keep_only(&here);
        }
        self.viewers = now_viewers;
    }
}

/// This computer's own sound with the screen, as `desktop_sound` gives it.
#[cfg(feature = "sound")]
type DesktopSound = idn_audio::Capture;
#[cfg(not(feature = "sound"))]
type DesktopSound = ();

/// Once a second: the pointer's area follows the shared screen, the sound's losses are
/// said, and the progress line is written again.
fn once_a_second(
    cap: &Capture,
    control: &mut Option<Controlling>,
    follows_share: bool,
    sound: Option<&DesktopSound>,
    sound_said: &mut (u64, u64),
    start: Instant,
) {
    // The shared screen where it is now (a mode, scale or layout change, a turned
    // monitor): the pointer follows it.
    if follows_share
        && let Some((_, mapper, _)) = control.as_mut()
        && let Some((x, y, w, h)) = cap.shared_area()
    {
        mapper.area = idn_input::control::display_area(x, y, w, h);
    }
    // The sound's losses, said as they happen (they were only counted).
    if let Some(s) = sound {
        let now = sound_losses(s);
        if now != *sound_said {
            eprintln!(
                "\nsound: {} device errors, {} resyncs (sound lost or held back)",
                now.0, now.1
            );
            *sound_said = now;
        }
    }
    let ctl = control.as_ref().map_or(String::new(), |(_, _, (u, r))| {
        format!(
            ", {u} input events{}",
            if *r > 0 {
                format!(" ({r} refused)")
            } else {
                String::new()
            }
        )
    });
    eprint!(
        "\r{:.0} s: {} pictures sent, {} receiver(s){ctl}   ",
        start.elapsed().as_secs_f64(),
        cap.sent(),
        cap.output().receivers()
    );
}

/// Whether each receiver may use this screen's keyboard and mouse (R.25; the one consent
/// rule with remote support, idn-extensions.md §E.25): the person at the machine is asked
/// once a receiver while it stays connected, its control left out until they allow it;
/// with the site's unattended setting on for this machine, nobody is asked.
struct Consent {
    /// Ask the IDN Node for the site's setting (not with `--no-node`).
    node: bool,
    /// The site's unattended setting and when it was read: read again when older than
    /// [`UNATTENDED_FRESH`] (turned off, it holds no longer than that; a receiver's many
    /// input events cost one Node request at most that often).
    unattended: Option<(Instant, bool)>,
    answers: std::collections::HashMap<String, Asked>,
    tx: std::sync::mpsc::Sender<(String, bool, String)>,
    rx: std::sync::mpsc::Receiver<(String, bool, String)>,
}

/// A receiver's answer.
enum Asked {
    /// The question on the screen.
    Waiting(idn_input::ask::Question),
    Allowed,
    /// Refused then: not asked again for [`REASK_AFTER`].
    Refused(Instant),
}

/// A receiver refused is asked again no sooner than this.
const REASK_AFTER: Duration = Duration::from_secs(60);
/// The site's unattended setting is read again when older than this.
const UNATTENDED_FRESH: Duration = Duration::from_secs(2);
/// The most questions on the screen at once (more receivers wait their turn).
const MAX_WAITING: usize = 2;

impl Consent {
    fn new(node: bool) -> Consent {
        let (tx, rx) = std::sync::mpsc::channel();
        Consent {
            node,
            unattended: None,
            answers: Default::default(),
            tx,
            rx,
        }
    }

    /// Whether `receiver`'s control is used now. The first time, the person here is asked
    /// (the site's setting read again first); until they allow it, it is left out.
    fn allows(&mut self, receiver: &str) -> bool {
        if self.unattended_now() {
            return true;
        }
        while let Ok((r, allow, why)) = self.rx.try_recv() {
            if allow {
                eprintln!("\nidn capture: {r} may use the keyboard and mouse");
                self.answers.insert(r, Asked::Allowed);
            } else {
                eprintln!(
                    "\nidn capture: keyboard and mouse from {r} refused{}",
                    if why.is_empty() {
                        String::new()
                    } else {
                        format!(" ({why})")
                    }
                );
                self.answers.insert(r, Asked::Refused(Instant::now()));
            }
        }
        match self.answers.get(receiver) {
            Some(Asked::Allowed) => return true,
            Some(Asked::Waiting(_)) => return false,
            Some(Asked::Refused(at)) if at.elapsed() < REASK_AFTER => return false,
            _ => {}
        }
        let waiting = self
            .answers
            .values()
            .filter(|a| matches!(a, Asked::Waiting(_)))
            .count();
        if waiting >= MAX_WAITING {
            return false;
        }
        let (tx, r) = (self.tx.clone(), receiver.to_owned());
        let q = idn_input::ask::Question::ask(
            idn_input::ask::control_text(receiver),
            idn_input::ask::ASK_WAIT,
            move |allow, why| {
                let _ = tx.send((r, allow, why));
            },
        );
        self.answers.insert(receiver.to_owned(), Asked::Waiting(q));
        false
    }

    /// Only the answers of receivers still connected (`here`) kept, and questions still
    /// open.
    fn keep_only(&mut self, here: &[String]) {
        self.answers
            .retain(|r, a| matches!(a, Asked::Waiting(_)) || here.contains(r));
    }
}

impl Consent {
    /// The site's unattended setting now (read again when older than
    /// [`UNATTENDED_FRESH`]); off without a Node.
    fn unattended_now(&mut self) -> bool {
        if !self.node {
            return false;
        }
        match self.unattended {
            Some((at, on)) if at.elapsed() < UNATTENDED_FRESH => on,
            _ => {
                let on = unattended_here();
                self.unattended = Some((Instant::now(), on));
                on
            }
        }
    }

    /// Questions still on the screen taken off (capture ends; also before `exit`, which
    /// runs no `Drop`).
    fn close_questions(&mut self) {
        for (_, a) in self.answers.drain() {
            if let Asked::Waiting(q) = a {
                q.close();
            }
        }
    }
}

impl Drop for Consent {
    /// Questions still on the screen taken off when capture ends (nobody left to allow).
    fn drop(&mut self) {
        self.close_questions();
    }
}

/// The site's unattended setting for this machine
/// ([`UNATTENDED_OPTION`](idn_open_protocol::remote::UNATTENDED_OPTION)) as the IDN Node
/// has it (its `remote_unattended` request: pushed over the link, or the site's options on
/// the LAN); off without a Node or a site.
fn unattended_here() -> bool {
    use idn_open_protocol::xml::Element;
    let Ok(node) = idn_open_protocol::node::Node::connect("idn capture") else {
        return false;
    };
    node.request(Element::new("remote_unattended"))
        .ok()
        .is_some_and(|e| e.attr("on") == Some("true"))
}

/// This computer's own sound (Windows: WASAPI loopback; Linux: the default output's
/// monitor), each block to the source in `to` once it is there. `None` (said) when it
/// can't start: the screen goes on without it.
#[cfg(feature = "sound")]
fn desktop_sound(
    to: Arc<std::sync::OnceLock<Arc<idn_open_protocol::api::Output>>>,
) -> Option<idn_audio::Capture> {
    let cfg = idn_audio::CaptureConfig {
        loopback: true,
        channels: Some(2),
        ..Default::default()
    };
    match idn_audio::Capture::start(&cfg, move |block, tc| {
        if let Some(o) = to.get() {
            // Stamped when its first sample was taken, as the screen's pictures are when
            // captured: the block's length ago (it comes when its last one is in).
            let n = block.channels.first().map_or(0, |c| c.len()) as u64;
            let len = std::time::Duration::from_nanos(
                n * 1_000_000_000 / u64::from(block.sample_rate.max(1)),
            );
            let _ = o.send_audio(
                std::mem::take(block),
                idn_open_protocol::api::AudioOptions {
                    timecode: Some(tc),
                    timestamp: Some(idn_open_protocol::api::timestamp_ago(len)),
                    ..Default::default()
                },
            );
        }
    }) {
        Ok(c) => {
            eprintln!("sound: this computer's ({})", c.stats().device);
            Some(c)
        }
        Err(e) => {
            eprintln!("idn capture: no sound with the screen: {e}");
            None
        }
    }
}

/// The sound's device errors and resyncs so far.
#[cfg(feature = "sound")]
fn sound_losses(c: &idn_audio::Capture) -> (u64, u64) {
    let s = c.stats();
    (s.errors, s.resyncs)
}

#[cfg(not(feature = "sound"))]
fn sound_losses(_: &()) -> (u64, u64) {
    (0, 0)
}

#[cfg(not(feature = "sound"))]
fn desktop_sound(_: Arc<std::sync::OnceLock<Arc<idn_open_protocol::api::Output>>>) -> Option<()> {
    eprintln!("idn capture: no sound with the screen: this idn-codec was built without it");
    None
}
