//! `idn audio send` and `idn audio speaker`: a sound card's input (or a speaker programs
//! play into, or one program's sound) as an IDN source.

use super::finish;
#[cfg(target_os = "linux")]
use super::remove_on_stop;
use crate::{Capture, CaptureConfig};
use idn_open_protocol::api::{AudioOptions, Output, OutputConfig, Publisher, PublisherConfig};
use idn_open_protocol::discovery;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub(super) fn speaker(args: idn_open_protocol::cli::Args) {
    if !cfg!(target_os = "linux") {
        args.fail("speaker: Linux only; on Windows, send a virtual cable's playback side with `send --loopback --device`");
    }
    send_with(args, true)
}

pub(super) fn send(args: idn_open_protocol::cli::Args) {
    send_with(args, false)
}

/// The flags `send` and `speaker` read a value after (whatever it is): their own, then
/// the encryption options' (`SecureArgs`). For the early aim (`super::aim`), which reads
/// the arguments as they do.
#[cfg(target_os = "linux")]
pub(super) const VALUE_FLAGS: &[&str] = &[
    "--identify-led",
    "--identify-blink-ms",
    "--name",
    "--device",
    "--app",
    "--channels",
    "--labels",
    "--rate",
    "--block-ms",
    "--device-buffer",
    "--port",
    "--server",
    "--seconds",
    "--passphrase",
    "--sticky-file",
    "--trust-dir",
];

/// The source's name: `--name`, else for `--app` the program's (`spotify.exe` →
/// `Spotify`), else for a speaker "IDN Speaker". `None`: none (`--name` is required).
pub(super) fn source_name(name: Option<&str>, app: Option<&str>, speaker: bool) -> Option<String> {
    let from_app = app.map(|a| {
        let stem = a.trim().trim_end_matches(".exe").trim_end_matches(".EXE");
        let mut c = stem.chars();
        c.next()
            .map(|f| f.to_uppercase().chain(c).collect::<String>())
            .unwrap_or_default()
    });
    name.map(str::to_owned)
        .or(from_app)
        .or_else(|| speaker.then(|| "IDN Speaker".to_owned()))
}

/// The virtual device a send makes on Linux, as programs show it: for `--app` the capture
/// sink the program's sound is tapped into (`IDN capture: NAME`), for a speaker the
/// speaker (NAME); `None`: none (a sound card's send, or a speaker with `--app`, which is
/// refused). `name` is `--name`'s. Both the early aim and [`send_with`] ask this.
#[cfg(target_os = "linux")]
pub(super) fn virtual_device(
    speaker: bool,
    name: Option<&str>,
    app: Option<&str>,
) -> Option<String> {
    let source = source_name(name, app, speaker)?;
    match (speaker, app) {
        (false, Some(_)) => Some(format!("IDN capture: {source}")),
        (true, None) => Some(source),
        _ => None,
    }
}

/// The waits before a capture that couldn't be made is tried again: 2 s, then 3 s (a
/// replugged interface comes back within that).
fn capture_retries() -> idn_common::backoff::Backoff {
    idn_common::backoff::Backoff::new(Duration::from_secs(2), Duration::from_secs(3))
}

fn send_with(mut args: idn_open_protocol::cli::Args, speaker: bool) {
    let Options {
        mut cfg,
        name,
        port,
        server,
        mdns,
        seconds,
        labels,
        block_ms,
        low_latency,
        led,
        blink_ms,
        mut secure,
    } = options(&mut args);
    // A speaker records what programs play into it; one program's sound is `send --app`.
    // (Both at once made two devices, the process aimed at the second.)
    if speaker && cfg.app.is_some() {
        args.fail("speaker: no --app (one program's sound: idn audio send --app PROGRAM)");
    }
    // Where the sound comes from, for the matrix (idn-routing.md §A.16): a program's or a
    // sound card's.
    let origin_kind = if speaker || cfg.app.is_some() {
        "program"
    } else {
        "sound_card"
    };
    // One program's sound: named after the program unless --name says otherwise.
    let name_given = name;
    let name = source_name(name_given.as_deref(), cfg.app.as_deref(), speaker)
        .unwrap_or_else(|| args.fail("--name is required"));
    // The virtual device made below (Linux), as programs show it: the one this process's
    // sound was aimed at when the program started (`super::aim`, asking the same).
    #[cfg(target_os = "linux")]
    let made = virtual_device(speaker, name_given.as_deref(), cfg.app.as_deref());
    // A speaker programs play into (Linux): made now, recorded through ALSA.
    #[cfg(target_os = "linux")]
    let (_speaker, _remove) = make_speaker(&args, &mut cfg, speaker, made.as_deref(), &name);
    // One program's sound on Linux: its streams tapped into a capture sink of ours,
    // recorded like the speaker (spec/extensions/idn-node.md §N.14.6). No sound server:
    // status 5, so the bridges' supervisor doesn't start it again and again.
    #[cfg(target_os = "linux")]
    let (_tap, _tap_sink, _tap_remove) = tap_app(&mut cfg, speaker, made.as_deref());
    // Low latency (R.14 stage 2): 2 ms blocks, unless --block-ms says otherwise.
    cfg.block_ms = block_ms.unwrap_or(if low_latency { 2 } else { cfg.block_ms });
    secure.sends = true;
    let secure_cfg = secure.config_with(
        &args,
        server.as_deref(),
        &discovery::full_name(&discovery::hostname(), &name),
        idn_open_protocol::trust::DeviceRole::Output,
    );
    let (_publisher, out) = publish(&args, mdns, server, secure_cfg, port, labels, &name);
    let said = |capture: &Capture| say_capture(capture, &out, origin_kind);
    // The program's state last, so it is the line a supervisor shows (the capture's line
    // came after "waiting for …" and hid it).
    let say_tap = || {
        #[cfg(target_os = "linux")]
        if let Some(t) = &_tap {
            idn_common::tool_line!("{}", t.status());
        }
    };
    let (capture, _identifier) =
        capture_and_send(&cfg, &out, &said, &say_tap, seconds, led, blink_ms);
    finish(capture, out);
}

/// What `send` and `speaker` were given (defaults where not).
struct Options {
    cfg: CaptureConfig,
    name: Option<String>,
    port: u16,
    server: Option<String>,
    mdns: Option<bool>,
    seconds: u64,
    labels: Vec<String>,
    block_ms: Option<u32>,
    low_latency: bool,
    led: Option<String>,
    blink_ms: u64,
    secure: idn_open_protocol::cli::SecureArgs,
}

/// The options of `send` and `speaker`, read from `args`.
fn options(args: &mut idn_open_protocol::cli::Args) -> Options {
    let mut cfg = CaptureConfig::default();
    let (mut name, mut port, mut server, mut mdns, mut seconds) =
        (None::<String>, 0u16, None::<String>, None::<bool>, 0u64);
    let mut labels: Vec<String> = Vec::new();
    let (mut block_ms, mut low_latency) = (None::<u32>, false);
    let (mut led, mut blink_ms) = (None::<String>, crate::identify::BLINK_MS);
    let mut secure = idn_open_protocol::cli::SecureArgs::default();
    while let Some(a) = args.next() {
        if secure.take(&a, args) {
            continue;
        }
        match a.as_str() {
            "--identify-led" => {
                led = Some(
                    crate::identify::led_name(args.value("--identify-led"))
                        .unwrap_or_else(|e| args.fail(&e)),
                )
            }
            "--identify-blink-ms" => blink_ms = args.value("--identify-blink-ms"),
            "--name" => name = Some(args.value("--name")),
            "--device" => cfg.device = Some(args.value("--device")),
            "--loopback" => cfg.loopback = true,
            "--app" => cfg.app = Some(args.value("--app")),
            "--channels" => cfg.channels = Some(args.value("--channels")),
            "--labels" => {
                labels = idn_open_protocol::node::routing::parse_labels(Some(
                    &args.value::<String>("--labels"),
                ))
            }
            "--rate" => cfg.sample_rate = args.value("--rate"),
            "--block-ms" => block_ms = Some(args.value("--block-ms")),
            "--device-buffer" => cfg.device_buffer = Some(args.value("--device-buffer")),
            "--low-latency" => low_latency = true,
            "--ultra-low" => block_ms = block_ms.or(Some(1)),
            "--no-correction" => cfg.max_correction_ppm = 0.0,
            "--port" => port = args.value("--port"),
            "--server" => server = Some(args.value("--server")),
            "--no-mdns" => mdns = Some(false),
            "--mdns" => mdns = Some(true),
            "--seconds" => seconds = args.value("--seconds"),
            "--help" | "-h" => args.help(),
            s => args.fail(&format!("unexpected argument: {s}")),
        }
    }
    Options {
        cfg,
        name,
        port,
        server,
        mdns,
        seconds,
        labels,
        block_ms,
        low_latency,
        led,
        blink_ms,
        secure,
    }
}

/// A speaker's virtual device made and set as the capture's (with its removal on a
/// stop), when this is a speaker.
#[cfg(target_os = "linux")]
fn make_speaker(
    args: &idn_open_protocol::cli::Args,
    cfg: &mut CaptureConfig,
    speaker: bool,
    made: Option<&str>,
    name: &str,
) -> (
    Option<Arc<crate::virtual_dev::VirtualDevice>>,
    Option<idn_open_protocol::shutdown::Registration>,
) {
    if let (true, Some(own)) = (speaker, made) {
        use crate::virtual_dev::{VirtualDevice, VirtualKind};
        let d = Arc::new(
            VirtualDevice::create(VirtualKind::Speaker, own, cfg.channels.unwrap_or(2))
                .unwrap_or_else(|e| args.fail(&format!("speaker: {e}"))),
        );
        cfg.device = Some(d.alsa_device.to_owned());
        cfg.channels = Some(cfg.channels.unwrap_or(2));
        idn_common::tool_line!(
            "{name:?}: programs play into it; what they play is sent as the IDN source {name:?}"
        );
        let r = remove_on_stop(&d);
        (Some(d), Some(r))
    } else {
        (None, None)
    }
}

/// One program's sound tapped into a capture sink made for it, set as the capture's
/// (with the sink's removal on a stop), when this is `--app`.
#[cfg(target_os = "linux")]
fn tap_app(
    cfg: &mut CaptureConfig,
    speaker: bool,
    made: Option<&str>,
) -> (
    Option<crate::app_linux::AppTap>,
    Option<Arc<crate::virtual_dev::VirtualDevice>>,
    Option<idn_open_protocol::shutdown::Registration>,
) {
    if let (Some(app), false, Some(own)) = (cfg.app.take(), speaker, made) {
        use crate::virtual_dev::{VirtualDevice, VirtualKind};
        let unable = |e: String| -> ! {
            idn_common::err_line!("idn-audio: one program's sound: {e}");
            // (The stop hooks first: the capture sink made is taken out again.)
            idn_open_protocol::shutdown::run_hooks();
            idn_common::log::exit(5)
        };
        let d = Arc::new(
            VirtualDevice::create(VirtualKind::Speaker, own, 2)
                .unwrap_or_else(|e| unable(e.to_string())),
        );
        let r = remove_on_stop(&d);
        cfg.device = Some(d.alsa_device.to_owned());
        cfg.channels = Some(2);
        let tap = crate::app_linux::AppTap::start(&app, &d.node, d.pipewire(), |s| {
            idn_common::tool_line!("{s}")
        })
        .unwrap_or_else(|e| unable(e.to_string()));
        (Some(tap), Some(d), Some(r))
    } else {
        (None, None, None)
    }
}

/// The publisher and the IDN source `name` on it.
fn publish(
    args: &idn_open_protocol::cli::Args,
    mdns: Option<bool>,
    server: Option<String>,
    secure_cfg: Option<idn_open_protocol::secure::SecureConfig>,
    port: u16,
    labels: Vec<String>,
    name: &str,
) -> (Publisher, Arc<Output>) {
    // A failure from here: the stop hooks first, so a speaker or capture sink made above
    // is taken out of the sound server, not left there.
    let fail = |m: String| -> ! {
        idn_open_protocol::shutdown::run_hooks();
        args.fail(&m)
    };
    let p = Publisher::new(PublisherConfig {
        mdns,
        discovery_server: server,
        secure: secure_cfg,
        ..Default::default()
    })
    .unwrap_or_else(|e| fail(format!("publisher: {e}")));
    let out = Arc::new(
        Output::new(
            &p,
            OutputConfig {
                port,
                audio_labels: labels,
                // Its receivers' requests are shown (below): `identify/1` announced.
                identify: true,
                ..OutputConfig::new(name)
            },
        )
        .unwrap_or_else(|e| fail(format!("output: {e}"))),
    );
    (p, out)
}

/// The source's origin set from the capture, and the capture's line said.
fn say_capture(capture: &Capture, out: &Output, origin_kind: &str) {
    let st = capture.stats();
    // The device and its channels behind each of the source's (§A.16; beyond the
    // device's, silent: none).
    out.set_audio_origin(&idn_open_protocol::node::routing::AudioOrigin {
        kind: origin_kind.into(),
        device: st.device.clone(),
        channels: (1..=st.channels)
            .map(|k| {
                if k <= st.device_channels {
                    format!("In {k}")
                } else {
                    String::new()
                }
            })
            .collect(),
    });
    idn_common::tool_line!(
        "capturing {:?} ({} ch {} Hz) -> \"{}\" {} ch {} Hz on port {}{}",
        st.device,
        st.device_channels,
        st.device_rate,
        out.name(),
        st.channels,
        st.sample_rate,
        out.port(),
        match st.channels.cmp(&st.device_channels) {
            std::cmp::Ordering::Greater => format!(
                "; channels {}-{} are silent (the device has {})",
                st.device_channels + 1,
                st.channels,
                st.device_channels
            ),
            std::cmp::Ordering::Less => format!("; the device's first {} channels", st.channels),
            std::cmp::Ordering::Equal => String::new(),
        }
    );
}

/// Whether the capture is to be opened again: its card lost, as its status says. But for
/// `--loopback`: on Linux what records the desktop starts itself again; elsewhere a
/// playback device that plays nothing gives no sound, and is lost only if it also reported
/// an error.
fn to_reopen(loopback: bool, st: &crate::DeviceStatus) -> bool {
    st.state == crate::DeviceState::Lost
        && (!loopback || (!cfg!(target_os = "linux") && st.errors > 0))
}

/// The capture sent as `out` until `seconds` are up (for ever at 0): made again while
/// it can't be, its card opened again once lost (`crate::reopen`, as `recv`'s), a line
/// every 10 s, identify requests acted on. Returns the capture and
/// the identifier, held to the end.
fn capture_and_send(
    cfg: &CaptureConfig,
    out: &Arc<Output>,
    said: &impl Fn(&Capture),
    say_tap: &impl Fn(),
    seconds: u64,
    led: Option<String>,
    blink_ms: u64,
) -> (Option<Capture>, crate::identify::Identifier) {
    let make = || {
        let o = out.clone();
        if cfg.app.is_none() && !cfg.loopback {
            // A sound card's: each block with its place on the sample timeline. A receiver
            // that doesn't ask for it plays by the stamp.
            return Capture::start_timed(cfg, move |block, account, age| {
                let _ = o.send_audio(
                    std::mem::take(block),
                    AudioOptions {
                        timestamp: Some(idn_open_protocol::api::timestamp_ago(age)),
                        account: Some(account),
                        ..Default::default()
                    },
                );
            });
        }
        Capture::start(cfg, move |block, timecode, age| {
            // Stamped when its first sample was taken, by the count of samples: a
            // receiver on the site's clock plays it by this time (idn-clock.md §C.4).
            let _ = o.send_audio(
                std::mem::take(block),
                AudioOptions {
                    timecode: Some(timecode),
                    timestamp: Some(idn_open_protocol::api::timestamp_ago(age)),
                    ..Default::default()
                },
            );
        })
    };
    // One program's sound (Windows): while the program isn't running, this waits for it
    // (it used to exit for the supervisor to start it again every 5 s, the restarts
    // climbing in the panel).
    let waiting = |why: &dyn std::fmt::Display| {
        idn_common::tool_line!(
            "waiting for {} to play sound ({why})",
            cfg.app.as_deref().unwrap_or("?")
        )
    };
    let mut capture = match make() {
        Ok(c) => Some(c),
        Err(e) if cfg.app.is_some() => {
            waiting(&e);
            None
        }
        Err(e) => {
            idn_common::err_line!("{e}");
            idn_open_protocol::shutdown::run_hooks();
            idn_common::log::exit(1)
        }
    };
    if let Some(c) = &capture {
        said(c);
    }
    say_tap();
    // Ctrl+C: the outputs' stop notices go out, then the process exits.
    idn_open_protocol::shutdown::install();
    // (For looking at the sound closely: the status each second.)
    let every = if idn_common::switches::on("IDN_SOUND_STATUS_FAST") {
        Duration::from_secs(1)
    } else {
        Duration::from_secs(10)
    };
    let (start, mut next) = (Instant::now(), Instant::now() + every);
    // The capture made again while it can't be (its device or program not there): after
    // 2 s, then every 3 s while it keeps failing.
    let mut retries = capture_retries();
    let mut retry = Instant::now() + retries.next();
    // The card lost (a USB interface unplugged): `away` until its sound comes again.
    let mut again = crate::reopen::Reopen::default();
    let mut away = false;
    // Receivers asking this source to identify itself (it plays no sound: no tone).
    let identifier = crate::identify::Identifier::new(led, blink_ms);
    loop {
        // (Up at the progress line's moment: woken every 100 ms and a little, the
        // line came up to 100 ms late, later each time, then on time again: one
        // interval in fifteen counted 95 ms fewer frames, which read as sound lost.)
        let nap = next
            .saturating_duration_since(Instant::now())
            .clamp(Duration::from_millis(1), Duration::from_millis(100));
        std::thread::sleep(nap);
        for (who, i) in out.take_identify() {
            identifier.act(&who, i, None);
        }
        let done = seconds > 0 && start.elapsed() >= Duration::from_secs(seconds);
        // The card lost, or away and not open: opened again, less and less often. (Nothing
        // more was sent until the program was started again.)
        let (lost, moved) = match &capture {
            Some(c) => (
                to_reopen(cfg.loopback, &c.status()),
                c.stats().frames_in > 0,
            ),
            None => (away, true),
        };
        if let Some(c) = capture.as_ref().filter(|_| away && moved && !lost) {
            // Its sound is back: the origin and the capture's line, as at the start.
            away = false;
            again.say("");
            said(c);
            say_tap();
        }
        if again.due(lost, moved) {
            if !away {
                idn_common::tool_line!(
                    "the sound card gives no sound any more: opened again when it is back"
                );
            }
            away = true;
            // The old one closed first (a driver may take one at a time).
            capture = None;
            match make() {
                Ok(c) => capture = Some(c),
                Err(e) => {
                    let line = format!("the sound card: {e} (tried again later)");
                    if again.say(&line) {
                        idn_common::tool_line!("{line}");
                    }
                }
            }
            again.opened();
        }
        if capture.is_none() && !away && Instant::now() >= retry {
            if let Ok(c) = make() {
                said(&c);
                capture = Some(c);
                retries.reset();
            }
            retry = Instant::now() + retries.next();
        }
        if Instant::now() >= next || done {
            match &capture {
                Some(capture) => say_status(capture, out, start),
                None if away => idn_common::tool_line!(
                    "{:4.0} s: the sound card away (opened again when it is back)",
                    start.elapsed().as_secs_f64()
                ),
                // (Waiting for the program: said already.)
                None => {}
            }
            // (Also with no capture: this loop then woke every millisecond.)
            next += every;
        }
        if done {
            break;
        }
        // The program whose sound this is has exited: waited for again.
        if let Some(why) = capture.as_ref().and_then(|c| c.stats().ended) {
            waiting(&why);
            capture = None;
            away = false;
            retries.reset();
            retry = Instant::now() + retries.next();
        }
    }
    identifier.stop();
    (capture, identifier)
}

/// The capture's line every 10 s: frames in, blocks out, receivers and its clock's
/// correction.
#[inline]
fn say_status(capture: &Capture, out: &Output, start: Instant) {
    let st = capture.stats();
    // (A standing problem at the end: a device faster than its rate, paced here.)
    idn_common::tool_line!(
        "{:4.0} s: {} frames in, {} blocks out, receivers {}, correction {:+.1} ppm, lead {:+.1} ms, errors {}, resyncs {}{}",
        start.elapsed().as_secs_f64(),
        st.frames_in,
        st.blocks_out,
        out.receivers(),
        st.correction_ppm,
        st.lead_ms,
        st.errors,
        st.resyncs,
        st.problem
            .as_deref()
            .map_or(String::new(), |p| format!("; problem: {p}"))
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A capture whose device stays away is tried again after 2 s, then every 3 s.
    #[test]
    fn capture_retries_back_off() {
        let mut b = capture_retries();
        let secs: Vec<u64> = (0..4).map(|_| b.next().as_secs()).collect();
        assert_eq!(secs, [2, 3, 3, 3]);
        b.reset();
        assert_eq!(b.next(), Duration::from_secs(2));
    }

    /// A lost card is opened again; a playback device captured while nothing plays isn't
    /// taken for one.
    #[test]
    fn a_lost_card_is_opened_again_a_quiet_loopback_isnt() {
        use crate::DeviceState::{Failing, Lost, Running};
        let st = |state, errors| crate::DeviceStatus {
            state,
            text: String::new(),
            errors,
            last_error: None,
        };
        assert!(to_reopen(false, &st(Lost, 0)));
        assert!(!to_reopen(false, &st(Running, 0)));
        assert!(!to_reopen(false, &st(Failing, 3)));
        assert!(!to_reopen(true, &st(Lost, 0)));
        assert_eq!(to_reopen(true, &st(Lost, 1)), !cfg!(target_os = "linux"));
    }
}
