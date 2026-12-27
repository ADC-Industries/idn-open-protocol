//! Sound cards and IDN: `idn audio devices` lists them; `idn audio send` makes a sound
//! card's input a source; `idn audio recv` plays a source on a sound card. Dante Virtual
//! Soundcard appears as a sound card, so Dante works through it.
//!
//! One file per subcommand: `send` (`send`, `speaker`), `recv` (`recv`, and the
//! routable receiver `mic` shares), `mic`, `aes67`; and `aim`, the environment set first
//! on Linux for the virtual device a run makes.

mod aes67;
#[cfg(target_os = "linux")]
mod aim;
mod mic;
mod recv;
mod send;

#[cfg(target_os = "linux")]
use std::sync::Arc;
use std::time::{Duration, Instant};

const USAGE: &str = "\
usage: idn audio devices
       idn audio send --name NAME [--device DEV | --loopback | --app PROGRAM] [--channels N] [--labels \"A,B,…\"] [--rate HZ]
                      [--block-ms MS | --low-latency | --ultra-low] [--device-buffer FRAMES]
                      [--port PORT] [--server HOST[:PORT]] [--no-mdns] [--no-correction]
                      [--seconds N] [--passphrase TEXT|-|@FILE | env IDN_PASSPHRASE] [--require-encryption]
                      [--trust-dir DIR [--admin-code CODE]] [--no-node] [--identify-led NAME]
                      [--identify-blink-ms MS]
       idn audio recv SOURCE [--device DEV] [--latency MS | --low-latency | --ultra-low] [--device-buffer FRAMES]
                      [--server HOST[:PORT]] [--no-correction]
                      [--baseline-audio] [--seconds N] [--passphrase TEXT|-|@FILE | env IDN_PASSPHRASE]
                      [--require-encryption] [--trust-dir DIR [--admin-code CODE]] [--no-node]
                      [--identify-led NAME] [--identify-blink-ms MS]
       idn audio recv --routable NAME [--device DEV] [--channels N] [--latency MS | --low-latency | --ultra-low]
                      [--device-buffer FRAMES]
                      [--baseline-audio] [--seconds N] [--identify-led NAME] [--identify-blink-ms MS]
       idn audio mic [--name NAME] [--device DEV] [--latency MS] [--seconds N]
       idn audio speaker [--name NAME] [--channels N] [send's options]
       idn audio apps [--tsv]
       idn audio aes67 list [--seconds N (35)] [--interface IP] [--tsv]
       idn audio aes67 recv NAME|SDP-FILE [--name NAME] [--jitter-ms MS (4)] [--low-latency] [--interface IP]
                      [--seconds N] [--no-node]
       idn audio aes67 send SOURCE --name NAME [--rate 44100|48000|96000 (48000)] [--channels N (2)] [--address 239.69.X.Y] [--port P (5004)]
                      [--ttl T (32)] [--latency MS (20)] [--interface IP] [--sdp-file FILE] [--no-sap]
                      [--seconds N] [--no-node]

  apps      lists the programs with sound open now (send --app takes their name), the
            playing ones first; --tsv: executable, name and 1/0 for playing, tab-separated.
  devices   lists the sound cards with their default rate, channels and format, and
            the audio system's identifier in brackets where names repeat (ALSA): --device
            takes a name or an identifier, exact first, else the first containing it.
  send      captures DEV (default: the system's capture device) and sends it as the
            source NAME, 48 kHz unless --rate says otherwise; the device's clock drift
            against this machine's is corrected by resampling (--no-correction: as is).
  recv      receives SOURCE (\"HOST (name)\" or host:port) and plays its sound on DEV
            (default: the system's playback device), holding --latency ms (default 60)
            against network timing; the source's clock drift against the device's is
            corrected the same way.
  recv --routable  offers DEV's outputs (or the first N) as the routable receiver NAME on
            this machine's IDN Node, and plays whatever is routed to it: from the IDN Site
            Manager's routing matrix, or `idn-node route`. Each source plays through its
            own buffer and drift correction; the routes are kept by the Node.
  --loopback  send: capture what DEV (a playback device; default the system's) plays, so
            this computer's own sound (browser, Teams, a media player) becomes an IDN
            source with no virtual sound card (Windows; Linux: the desktop's default
            output, no DEV, recorded by the sound server's parec from the PulseAudio
            utilities).
  --app     send: one program's sound only (its .exe name, e.g. spotify, or its process
            id; with its child processes), Windows 10 2004 and later; on Linux every sound
            stream of the program by its name (firefox, chrome; Flatpak/Snap ids too),
            through PipeWire or PulseAudio, the program still playing on its speakers.
            While the program isn't playing it waits. --name defaults to the program's
            name.
  mic       IDN as a microphone for ordinary programs (Teams, Zoom, a browser): offers
            the routable receiver NAME (default \"IDN Microphone\") on the IDN Node and
            plays what is routed to it into a virtual cable (IDN's virtual sound card on
            Windows 11, the Virtual Audio Driver: idn node driver install audio; also
            VoiceMeeter or Virtual Audio Cable if installed; Windows 10 has no virtual
            microphone of IDN's own); programs record from the cable's other side
            (\"Virtual Mic Driver\"). DEV picks the cable when there are several; default
            30 ms.
            On Linux it needs no cable: it makes the microphone NAME in the desktop's
            sound server (PipeWire or PulseAudio) while it runs; with --device it plays
            into DEV instead.
  speaker   (Linux) a speaker NAME (default \"IDN Speaker\") in the desktop's sound
            server that programs play into, sent as the IDN source NAME while it runs
            (not with --app: that is send's).
  --labels  names the channels in the routing matrix.
  --identify-led  send, recv: asked to identify itself (a desk picks it, IDN's identify/1),
            the device blinks this LED (Linux, /sys/class/leds/NAME; elsewhere nothing),
            --identify-blink-ms on and as long off (default 125, held within 20-5000; the
            LED's trigger is put back after; a LED another program is blinking is left
            to it), and shows the machine's name on its screens while the display
            service runs; recv beeps on its outputs (--routable: its channels only) when
            the request asks for the tone; mic never beeps. Every request is logged.
  --low-latency  send: 2 ms blocks (default: the device's period, 128 frames); recv: a 10 ms buffer (default 60). Use it
            on a wired network for monitoring and live sound; the CPU cost rises (about
            10% of a core per stream at 2 ms blocks). Explicit --block-ms / --latency win.
  --ultra-low  send: 1 ms blocks; recv: a 2 ms buffer and a 128-frame device buffer (2.7 ms
            at 48 kHz), real-time threads where the system allows. A wired network, a quiet
            machine and a sound card that keeps up with small buffers; the site clock (PTP)
            keeps the buffer steady. The Site Manager can set any routable receiver's
            latency (idn-routing.md §A.12); start one with --ultra-low for its device
            buffer to be small too. --device-buffer sets the device's buffer in frames
            (32, 64, 128, 256, 512, 1024 …; send's default: the power of two nearest
            its block, 1024 for 20 ms blocks at 48 kHz; the blocks sent are unchanged).
  aes67     AES67 equipment (stage boxes, consoles, Dante in its AES67 mode): `list` the
            streams announced on the network (SAP); `recv` one, by its name or a file
            with its SDP, as the IDN source NAME (default the stream's name); `send` an IDN
            source as an AES67 stream (L24 at the machine's rate, 48-frame packets, announced with SAP),
            timed by the site clock (PTP) when this machine follows one. --ttl 0 keeps a
            stream on this machine (tests). list --tsv: one stream a line, its name,
            group:port, channels, encoding, rate and sender separated by tabs (for
            programs: the IDN Node's panel).
  Every 10 s a line reports the counters and the correction in parts per million.
  IDN_AUDIO_HOST=jack|asio picks another audio host when built with that feature.";

pub fn main() {
    // Linux: this process's sound device aimed at the virtual device this run makes (IDN
    // Microphone, IDN Speaker, one program's capture sink; idn-node.md §N.14.3), first of
    // all, from the arguments alone. The environment is never changed after this.
    #[cfg(target_os = "linux")]
    for (k, v) in aim::early(&idn_open_protocol::cli::args().collect::<Vec<_>>()) {
        // SAFETY: the process has one thread: nothing has been started yet (this is
        // `idn audio`'s first step, and `idn` starts no thread before it; the log thread
        // starts in `diag::init` below).
        unsafe { std::env::set_var(k, v) };
    }
    // The library's messages (a sound card's errors among them) on standard error, which
    // the log file copies (dropped, an error count climbed with no reason given).
    idn_open_protocol::log::set_logger(|m| eprintln!("{m}"));
    // Its log file and crash reports (§N.16).
    idn_open_protocol::diag::init("idn-audio");
    let mut args = idn_open_protocol::cli::Args::new(USAGE);
    match args.next().as_deref() {
        Some("devices") => devices(),
        Some("send") => send::send(args),
        Some("recv") => recv::recv(args),
        Some("mic") => mic::mic(args),
        Some("speaker") => send::speaker(args),
        Some("aes67") => aes67::aes67(args),
        Some("apps") => apps(args),
        Some("--help" | "-h") => args.help(),
        _ => args.fail("missing or unknown command"),
    }
}

/// `idn audio apps [--tsv]`: the programs with sound open now, the playing ones first
/// (the IDN Node's panel offers them for "Programs' sound").
fn apps(mut args: idn_open_protocol::cli::Args) {
    let tsv = args.next().as_deref() == Some("--tsv");
    let list = crate::programs_with_sound().unwrap_or_else(|e| {
        eprintln!("{e}");
        std::process::exit(1)
    });
    for (exe, name, playing) in list {
        if tsv {
            println!("{exe}\t{name}\t{}", u8::from(playing));
        } else {
            println!(
                "{name:<30} {exe}{}",
                if playing { "  (playing)" } else { "" }
            );
        }
    }
}

fn devices() {
    let list = crate::devices().unwrap_or_else(|e| {
        eprintln!("{e}");
        std::process::exit(1)
    });
    if list.is_empty() {
        println!("no sound cards found");
    }
    for d in list {
        let mark = |b: bool| if b { " (default)" } else { "" };
        if d.id.is_empty() || d.id == d.name {
            println!("{}", d.name);
        } else {
            println!("{}  [{}]", d.name, d.id);
        }
        if let Some(i) = &d.input {
            println!(
                "  capture:  {} ch, {} Hz, {}{}",
                i.channels,
                i.sample_rate,
                i.sample_format,
                mark(d.default_input)
            );
        }
        if let Some(o) = &d.output {
            println!(
                "  playback: {} ch, {} Hz, {}{}",
                o.channels,
                o.sample_rate,
                o.sample_format,
                mark(d.default_output)
            );
        }
    }
}

/// Removes a virtual device on Ctrl+C or a stop, before the process exits.
#[cfg(target_os = "linux")]
fn remove_on_stop(
    d: &Arc<crate::virtual_dev::VirtualDevice>,
) -> idn_open_protocol::shutdown::Registration {
    let d = d.clone();
    idn_open_protocol::shutdown::register(move || d.remove())
}

/// Ends the process once the stop notices are out: the audio system's thread may sit in
/// a blocking read on a device that has gone away, and the tool must not hang on it.
fn finish<A, B>(a: A, b: B)
where
    A: Send + 'static,
    B: Send + 'static,
{
    idn_open_protocol::shutdown::run_hooks();
    let t = std::thread::spawn(move || drop((a, b)));
    let deadline = Instant::now() + Duration::from_secs(3);
    while !t.is_finished() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    std::process::exit(0);
}

/// What a receiver says and shows (its lines, an identify request's), done in turn on a
/// thread of its own: the threads that push sound hand it over and never wait. (Lines were
/// written by the pushing thread, or with the routes' callback held: an output that blocks,
/// a pipe nobody reads or a console with text selected, stopped the sound with it.)
#[derive(Clone)]
struct Aside(std::sync::mpsc::SyncSender<Box<dyn FnOnce() + Send>>);

impl Aside {
    /// What may wait: while the output blocks, what comes past this is dropped.
    const WAITING: usize = 64;
    /// How long the end waits for what was handed over.
    const END: Duration = Duration::from_secs(1);

    fn start() -> Aside {
        let (tx, rx) = std::sync::mpsc::sync_channel::<Box<dyn FnOnce() + Send>>(Self::WAITING);
        let started = std::thread::Builder::new()
            .name("idn-audio-say".into())
            .spawn(move || {
                for job in rx {
                    job();
                }
            });
        if let Err(e) = started {
            eprintln!("idn-audio: no thread for the status lines ({e}): none are written");
        }
        Aside(tx)
    }

    /// `job` done after those handed over before it; never waits.
    fn run(&self, job: impl FnOnce() + Send + 'static) {
        let _ = self.0.try_send(Box::new(job));
    }

    /// `line` written out, as `println!` does.
    fn say(&self, line: String) {
        self.run(move || println!("{line}"));
    }

    /// Waits until what was handed over so far is done, `within` at most.
    fn wait(&self, within: Duration) {
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        self.run(move || drop(tx));
        // (Ends too when it was dropped: nothing to wait for that would come in time.)
        let _ = rx.recv_timeout(within);
    }
}

/// A lane's level as the status lines say it. By site time the sound plays at its own
/// time plus the target, so what it holds is the target less how late it arrived, not
/// the level it holds otherwise ("35/63" read as a buffer far off target).
fn level(st: &idn_open_protocol::audio::LaneStats) -> String {
    if st.by_time {
        format!(
            "playing by site time at its time + {:.0} ms (late {:+.2} ms), {:.0} ms held",
            st.target_ms as f64 + st.margin_ms,
            st.late_ms,
            st.fill_ms
        )
    } else {
        format!(
            "buffer {:.0}/{:.0} ms ({} + {:.0} after underruns + half a {:.0} ms block)",
            st.fill_ms, st.hold_ms, st.target_ms, st.margin_ms, st.source_block_ms
        )
    }
}

/// Passing through (`IDN_LANE_THROUGH`), for the end of a status line: `, through, fixed
/// 0 ms` or `, filtering (drift 12.0 ppm, not passed through yet)`; nothing when there is
/// nothing to say.
fn through(st: &idn_open_protocol::audio::LaneStats) -> String {
    let t = st.through_line();
    if t.is_empty() { t } else { format!(", {t}") }
}

/// Blocks a lane was silent for with sound in its buffer (the pushing side held it and the
/// copy was used up), for the end of a status line: `, held silent 3`; nothing while
/// there were none.
fn held_silent(st: &idn_open_protocol::audio::LaneStats) -> String {
    match st.held_silent {
        0 => String::new(),
        n => format!(", held silent {n}"),
    }
}

/// A lane's steps in time put right at once and its source's changes of rate or channel
/// count, as the status lines say them: `jumps 0, streams 1`, or `jumps 2 (last +12.0
/// ms), streams 1` (+: late, cut; −: early, silence put in).
fn jumps(st: &idn_open_protocol::audio::LaneStats) -> String {
    let last = if st.jumps > 0 {
        format!(" (last {:+.1} ms)", st.last_jump_ms)
    } else {
        String::new()
    };
    format!("jumps {}{last}, streams {}", st.jumps, st.streams)
}

#[cfg(test)]
mod tests {
    use super::{Aside, held_silent, jumps};
    use idn_open_protocol::audio::LaneStats;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    /// What is handed over is done in order, and the end waits for it.
    #[test]
    fn what_is_said_aside_is_said_in_order() {
        let aside = Aside::start();
        let (tx, rx) = mpsc::channel();
        for i in 0..10 {
            let tx = tx.clone();
            aside.run(move || {
                let _ = tx.send(i);
            });
        }
        aside.wait(Duration::from_secs(10));
        assert_eq!(
            rx.try_iter().collect::<Vec<_>>(),
            (0..10).collect::<Vec<_>>()
        );
    }

    /// An output that blocks holds up nobody who hands something over, however much, and
    /// the end no longer than its limit.
    #[test]
    fn a_blocked_output_holds_nobody_up() {
        let aside = Aside::start();
        let (go, blocked) = mpsc::channel::<()>();
        aside.run(move || {
            let _ = blocked.recv();
        });
        let (tx, rx) = mpsc::channel();
        let handed = aside.clone();
        std::thread::spawn(move || {
            for _ in 0..Aside::WAITING * 3 {
                handed.run(|| {});
            }
            let _ = tx.send(());
        });
        rx.recv_timeout(Duration::from_secs(10))
            .expect("handed over while the output blocks");
        let start = Instant::now();
        aside.wait(Duration::from_millis(50));
        assert!(start.elapsed() < Duration::from_secs(5));
        drop(go);
    }

    /// The status line counts a lane's jumps, with the last one's ms once there was one,
    /// and its source's changes.
    #[test]
    fn the_status_line_gives_jumps_and_streams() {
        let mut st = LaneStats {
            streams: 1,
            ..Default::default()
        };
        assert_eq!(jumps(&st), "jumps 0, streams 1");
        st.jumps = 2;
        st.last_jump_ms = -7.5;
        st.streams = 3;
        assert_eq!(jumps(&st), "jumps 2 (last -7.5 ms), streams 3");
        assert_eq!(held_silent(&st), "");
        st.held_silent = 3;
        assert_eq!(held_silent(&st), ", held silent 3");
    }
}
