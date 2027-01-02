//! IDN receiver tool (NDI-Compatible) on top of the library's `Input` API: connects to a source
//! and writes what it receives to files (Y4M, WAV, Annex B, ADTS) with a summary.
//!
//! Options: `idn recv --help`.
//!
//! By default media is requested over QUIC (chapters 2 and 4). `--transport` lists the
//! transports to advertise (chapter 6); `inline` asks for media on the control
//! connection instead.

use idn_common::pcm::Pcm;
use idn_common::sync::LockOk as _;
use idn_common::wav::WavWriter;
use idn_open_protocol::control;
use idn_open_protocol::hx;
use idn_open_protocol::input::{
    ConnectionState, Input, InputConfig, InputEvent, Transport, VideoHeader, VideoIn,
};
use idn_open_protocol::shq::{Fourcc, Picture, Plane};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

struct Args {
    addr: String,
    out: PathBuf,
    seconds: u64,
    name: String,
    low: bool,
    frame_streams: bool,
    max_size: Option<(u32, u32)>,
    regions: bool,
    legacy: bool,
    /// Frames written to the Y4M files; later frames are decoded and counted only.
    max_frames: usize,
    /// Files are written at all (`--out`, `--max-frames` or `--rgba` given): pictures,
    /// the first and last frame, the sound.
    write_files: bool,
    /// Write the first N frames as RGBA (PAM files), converted by the input.
    rgba: usize,
    sdr_white: f32,
    sync: Option<idn_open_protocol::sync::SyncConfig>,
    /// Apply the site's options (`options/1`) to this input.
    site: bool,
    /// Sizes to cycle `set_max_size` through, and the period.
    size_cycle: Option<SizeCycle>,
    /// Switches between the small and the full stream this often (`--low-cycle`).
    low_cycle: Option<Duration>,
    /// Interface for mDNS name resolution.
    iface: Option<std::net::Ipv4Addr>,
    /// Media transports to advertise (chapters 2 and 6); none = media on the control
    /// connection (§1.6).
    transports: Vec<String>,
    quic_port: u16,
    /// Discovery Server for name resolution (chapter 8) instead of mDNS.
    server: Option<String>,
    /// Advertise this receiver on the Discovery Server and wait for a connect command.
    advertise: bool,
    /// Exit when the source goes away instead of waiting for it to come back.
    no_reconnect: bool,
    /// Ask IDN senders for bit-exact float audio (audio-f32/1).
    lossless_audio: bool,
    precise: bool,
    /// Tell IDN senders this receiver wants 4:2:2 pictures only (InputConfig::accept_420 off, §E.16.4).
    no_420: bool,
    /// One picture decoding at a time (InputConfig::parallel_decode off).
    serial_decode: bool,
    /// Skip pictures that are late instead of decoding every one.
    skip_late: bool,
    /// Tally to show the source: (on program, on preview). Kept across reconnects.
    tally: (bool, bool),
    secure: idn_open_protocol::cli::SecureArgs,
    secure_cfg: Option<idn_open_protocol::secure::SecureConfig>,
}

/// Sizes to cycle `set_max_size` through (`None` = full), and the period.
type SizeCycle = (Vec<Option<(u32, u32)>>, Duration);

/// The command line as it is read.
type Cli = idn_open_protocol::cli::Args;

/// `idn recv --help`.
const USAGE: &str = "usage: idn recv <ip[:port] | \"HOST (source)\"> [--out DIR] [--seconds N] [--max-frames N]\n\
         \x20               [--name NAME] [--iface IPV4] [--low] [--legacy]\n\
         \x20               [--transport link,quic,tcp,udp,multicast | inline] [--frame-streams] [--regions] [--max-size WxH] [--quic-port P]\n\
         \x20               [--server HOST[:PORT] [--advertise]] [--no-reconnect] [--baseline-audio]\n\
         \x20               [--passphrase TEXT|-|@FILE | env IDN_PASSPHRASE] [--require-encryption] [--sticky-file PATH] [--no-node] [--precise] [--no-420]\n\
         \x20               [--tally program|preview|both|off] [--rgba N] [--sdr-white NITS]\n\
         \x20               [--threads N (decoding threads, default: the IDN Node's setting, else cores up to 6)] [--serial-decode] [--skip-late]\n\
         \x20               (pictures are written to DIR, default idn-recv-out, only with --out or --max-frames)\n\
         \x20               [--sync GROUP [--sync-delay auto|frames:N|ms:N] [--sync-lead MS]] [--max-size-cycle WxH,full,...:SECS] [--low-cycle SECS]\n\
         \x20               [--site (apply the site's options for this input, with --trust-dir or the IDN Node; they win over flags here)]";

impl Args {
    /// Every option at its default.
    fn defaults() -> Args {
        Args {
            addr: String::new(),
            out: PathBuf::from("idn-recv-out"),
            seconds: 10,
            name: "clean-room".into(),
            low: false,
            frame_streams: false,
            max_size: None,
            regions: false,
            legacy: false,
            max_frames: usize::MAX,
            write_files: false,
            rgba: 0,
            sdr_white: 203.0,
            sync: None,
            site: false,
            size_cycle: None,
            low_cycle: None,
            iface: None,
            transports: vec!["link".into(), "quic".into()],
            quic_port: 0,
            server: None,
            advertise: false,
            no_reconnect: false,
            lossless_audio: true,
            precise: false,
            no_420: false,
            serial_decode: false,
            skip_late: false,
            tally: (false, false),
            secure: Default::default(),
            secure_cfg: None,
        }
    }

    /// The options read, checked together; what follows from them (the files written,
    /// the secure configuration). `files_asked`: `--out` or `--max-frames` given.
    fn finish(&mut self, it: &Cli, files_asked: bool) {
        // Pictures are written only when asked for: a 4K run wrote 7.5 GB to ./idn-recv-out
        // and the disk held the receiver back.
        if !files_asked {
            self.max_frames = 0;
        }
        self.write_files = files_asked || self.rgba > 0;
        let host = idn_open_protocol::discovery::responder::HostInfo::local(self.iface)
            .map(|h| h.host)
            .unwrap_or_else(|_| "HOST".into());
        self.secure_cfg = self.secure.config_with(
            it,
            self.server.as_deref(),
            &idn_open_protocol::discovery::full_name(&host, &self.name),
            idn_open_protocol::trust::DeviceRole::Input,
        );
        if self.advertise && self.server.is_none() {
            it.fail("--advertise needs --server");
        }
        if self.addr.is_empty() && !self.advertise {
            it.fail("missing source");
        }
    }
}

fn parse_args() -> Args {
    let mut it = Cli::new(USAGE);
    let mut a = Args::defaults();
    let (mut out_given, mut max_given) = (false, false);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--out" => {
                a.out = it.value::<String>("--out").into();
                out_given = true;
            }
            "--seconds" => a.seconds = it.value("--seconds"),
            "--name" => a.name = it.value("--name"),
            "--max-frames" => {
                a.max_frames = it.value("--max-frames");
                max_given = true;
            }
            "--rgba" => a.rgba = it.value("--rgba"),
            "--sdr-white" => a.sdr_white = it.value("--sdr-white"),
            "--site" => a.site = true,
            "--sync" | "--sync-delay" | "--sync-lead" => sync_option(&mut a.sync, &arg, &mut it),
            "--low-cycle" => a.low_cycle = Some(low_cycle_option(&mut it)),
            "--max-size-cycle" => a.size_cycle = Some(size_cycle_option(&mut it)),
            "--iface" => a.iface = Some(it.value("--iface")),
            "--transport" => a.transports = transport_option(&mut it),
            "--quic-port" => a.quic_port = it.value("--quic-port"),
            "--server" => a.server = Some(it.value("--server")),
            "--advertise" => a.advertise = true,
            "--no-reconnect" => a.no_reconnect = true,
            // Lossless is the default; the flag stays for scripts.
            "--lossless-audio" => a.lossless_audio = true,
            "--baseline-audio" => a.lossless_audio = false,
            "--precise" => a.precise = true,
            "--no-420" => a.no_420 = true,
            "--serial-decode" => a.serial_decode = true,
            "--skip-late" => a.skip_late = true,
            "--threads" => idn_open_protocol::set_worker_threads(it.value("--threads")),
            "--tally" => a.tally = tally_option(&mut it),
            "--low" => a.low = true,
            "--frame-streams" => a.frame_streams = true,
            "--regions" => a.regions = true,
            "--max-size" => a.max_size = Some(max_size_option(&mut it)),
            "--legacy" => a.legacy = true,
            f if a.secure.take(f, &mut it) => {}
            "-h" | "--help" => it.help(),
            s if a.addr.is_empty() && !s.starts_with('-') => a.addr = s.into(),
            s => it.fail(&format!("unexpected argument: {s}")),
        }
    }
    a.finish(&it, out_given || max_given);
    a
}

/// `--sync GROUP`, `--sync-delay auto|frames:N|ms:N` and `--sync-lead MS` (`flag`), the
/// last two after `--sync`. `--sync-lead`: frames handed over this much before their
/// presentation instant (§E.14.5), as a renderer driving its own refresh asks; the
/// summary says how early they came.
fn sync_option(sync: &mut Option<idn_open_protocol::sync::SyncConfig>, flag: &str, it: &mut Cli) {
    use idn_open_protocol::sync::{SyncConfig, SyncDelay};
    match flag {
        "--sync" => {
            let g: String = it.value("--sync");
            *sync = Some(SyncConfig::new(&g, SyncDelay::Auto));
        }
        "--sync-delay" => {
            let v: String = it.value("--sync-delay");
            let d = match v.split_once(':') {
                None if v == "auto" => SyncDelay::Auto,
                Some(("frames", n)) => SyncDelay::Frames(n.parse().unwrap_or(0)),
                Some(("ms", n)) => SyncDelay::Millis(n.parse().unwrap_or(0)),
                _ => it.fail("--sync-delay: use auto, frames:N or ms:N"),
            };
            match sync.as_mut() {
                Some(s) => s.delay = d,
                None => it.fail("--sync-delay needs --sync GROUP before it"),
            }
        }
        _ => {
            let ms: u64 = it.value("--sync-lead");
            match sync.take() {
                Some(s) => *sync = Some(s.with_lead(Duration::from_millis(ms))),
                None => it.fail("--sync-lead needs --sync GROUP before it"),
            }
        }
    }
}

/// `--low-cycle SECS`: the small stream and the full one in turn, every SECS (the other
/// way from where --low starts it): a multicast receiver then leaves one group and joins
/// the other mid-session (a lab check had no way to ask for that).
fn low_cycle_option(it: &mut Cli) -> Duration {
    let secs: u64 = it.value("--low-cycle");
    if secs == 0 {
        it.fail("--low-cycle: seconds, 1 or more");
    }
    Duration::from_secs(secs)
}

/// `--max-size-cycle WxH,full,...:SECS`.
fn size_cycle_option(it: &mut Cli) -> SizeCycle {
    const BAD: &str = "--max-size-cycle: use e.g. 640x360,full:5 (sizes, then the seconds)";
    let v: String = it.value("--max-size-cycle");
    let Some((list, secs)) = v.rsplit_once(':') else {
        it.fail(BAD)
    };
    let sizes = list
        .split(',')
        .map(|x| match x {
            "full" => Some(None),
            _ => idn_common::text::parse_size(x).map(|(w, h)| Some((w as _, h as _))),
        })
        .collect::<Option<Vec<Option<(u32, u32)>>>>();
    match (sizes, secs.parse::<u64>()) {
        (Some(s), Ok(p)) if !s.is_empty() && p > 0 => (s, Duration::from_secs(p)),
        _ => it.fail(BAD),
    }
}

/// `--transport link,quic,tcp,udp,multicast | inline` (inline: none, media on the control
/// connection).
fn transport_option(it: &mut Cli) -> Vec<String> {
    let v: String = it.value("--transport");
    let transports: Vec<String> = if v == "inline" {
        Vec::new()
    } else {
        v.split(',').map(str::to_owned).collect()
    };
    if let Some(t) = transports
        .iter()
        .find(|t| !["link", "quic", "tcp", "udp", "multicast"].contains(&t.as_str()))
    {
        it.fail(&format!("unknown transport: {t}"));
    }
    transports
}

/// `--tally program|preview|both|off`: (on program, on preview).
fn tally_option(it: &mut Cli) -> (bool, bool) {
    match it.value::<String>("--tally").as_str() {
        "program" => (true, false),
        "preview" => (false, true),
        "both" => (true, true),
        "off" => (false, false),
        t => it.fail(&format!("--tally {t}: use program, preview, both or off")),
    }
}

/// `--max-size WxH`.
fn max_size_option(it: &mut Cli) -> (u32, u32) {
    let v: String = it.value("--max-size");
    match idn_common::text::parse_size(&v) {
        Some((w, h)) => (w as _, h as _),
        None => it.fail(&format!("--max-size {v}: use WIDTHxHEIGHT, e.g. 480x270")),
    }
}

/// Writes a Y4M stream, starting a new file whenever the picture format changes.
struct Y4mOut {
    dir: PathBuf,
    stem: &'static str,
    file: Option<BufWriter<File>>,
    key: Option<(usize, usize, &'static str, bool)>,
    count: usize,
    /// The next frames are woven from fields (top first): written as interlaced.
    interlaced: bool,
}

impl Y4mOut {
    fn new(dir: PathBuf, stem: &'static str) -> Self {
        Y4mOut {
            dir,
            stem,
            file: None,
            key: None,
            count: 0,
            interlaced: false,
        }
    }

    fn write(
        &mut self,
        w: usize,
        h: usize,
        cs: &'static str,
        rate: (u32, u32),
        planes: &[&Plane],
    ) -> std::io::Result<()> {
        let raw: Vec<&[u8]> = planes.iter().map(|p| p.data.as_slice()).collect();
        self.write_raw(w, h, cs, rate, &raw)
    }

    fn write_raw(
        &mut self,
        w: usize,
        h: usize,
        cs: &'static str,
        rate: (u32, u32),
        planes: &[&[u8]],
    ) -> std::io::Result<()> {
        let il = self.interlaced;
        if self.key != Some((w, h, cs, il)) {
            let path = self.dir.join(format!("{}-{}.y4m", self.stem, self.count));
            self.count += 1;
            idn_common::tool_line!("   writing {} ({w}x{h} {cs})", path.display());
            let mut f = BufWriter::new(File::create(path)?);
            let (n, d) = if rate.0 == 0 || rate.1 == 0 {
                (30, 1)
            } else {
                rate
            };
            // `It`: top field first, as woven from field 1 (even lines) and 2.
            let order = if il { "It" } else { "Ip" };
            writeln!(f, "YUV4MPEG2 W{w} H{h} F{n}:{d} {order} A1:1 {cs}")?;
            self.file = Some(f);
            self.key = Some((w, h, cs, il));
        }
        let f = self.file.as_mut().unwrap();
        f.write_all(b"FRAME\n")?;
        for p in planes {
            f.write_all(p)?;
        }
        Ok(())
    }
}

/// Float32 WAV writer (idn_common::wav); the header is rewritten as data arrives so the
/// file is always valid.
struct WavOut {
    w: WavWriter<File>,
    channels: u32,
    rate: u32,
    /// The timecode the next block should carry (100 ns units): where the last one ended.
    next_tc: Option<i64>,
}

/// Silence written for lost sound in one go, at most (frames): a few channels' worth of
/// memory, not 5 s of 64.
const SILENCE_CHUNK: u64 = 4800;

/// The longest gap in a sender's timecodes filled with silence (100 ns units): longer is
/// its timeline restarting, not sound lost.
const SILENCE_MAX: i64 = 50_000_000;

/// The frames of silence a block of `frames` at `rate`, stamped `timecode`, comes after,
/// its blocks before having ended at `expected` (100 ns units). A gap of half a block or
/// more (up to 5 s) is sound lost on the way, on the network or before the writer: filled,
/// so the file keeps its timing (lab: two receivers' files of one stream slipped up to
/// 96 ms apart). A smaller one is the sender's jitter; a step back, or a longer gap, its
/// timeline restarting: nothing filled.
fn silence_before(expected: Option<i64>, timecode: i64, frames: u32, rate: u32) -> u64 {
    let Some(expected) = expected else {
        return 0;
    };
    let rate = i64::from(rate.max(1));
    let gap = timecode.saturating_sub(expected);
    let half_block = (i64::from(frames) * 10_000_000 / rate / 2).max(1);
    if gap < half_block || gap > SILENCE_MAX {
        return 0;
    }
    ((gap * rate + 5_000_000) / 10_000_000) as u64
}

impl WavOut {
    fn create(path: PathBuf, channels: u32, rate: u32) -> std::io::Result<Self> {
        idn_common::tool_line!(
            "   writing {} ({channels} ch, {rate} Hz, float32)",
            path.display()
        );
        // (The channel count comes from the sender: a WAV says 65535 at most.)
        let ch = channels.min(u32::from(u16::MAX)) as u16;
        Ok(WavOut {
            w: WavWriter::new(File::create(path)?, Pcm::F32, ch, rate)?,
            channels,
            rate,
            next_tc: None,
        })
    }

    /// A block stamped `timecode` written, after silence for any sound lost before it
    /// ([`silence_before`]); the frames of silence written.
    fn write(&mut self, timecode: i64, planar: &[Vec<f32>]) -> std::io::Result<u64> {
        let frames = planar.first().map_or(0, Vec::len) as u32;
        let silence = silence_before(self.next_tc, timecode, frames, self.rate);
        let mut left = silence;
        while left > 0 {
            let n = left.min(SILENCE_CHUNK);
            self.w
                .write_planar(&vec![vec![0.0f32; n as usize]; planar.len()])?;
            left -= n;
        }
        self.next_tc = Some(
            timecode.saturating_add(i64::from(frames) * 10_000_000 / i64::from(self.rate.max(1))),
        );
        self.w.write_planar(planar)?;
        self.w.update_header()?;
        Ok(silence)
    }
}

/// Preview only: the picture as RGB by the library's terms (BT.709, limited range: what
/// the decoder hands over; the input's RGBA, with the source's own colorimetry, is
/// written as PAM).
fn write_ppm(path: PathBuf, pic: &Picture) -> std::io::Result<()> {
    let bt709 = idn_open_protocol::color::ColorConfig::default();
    let (w, h) = (pic.width, pic.height);
    let (y, cb, cr) = (&pic.planes[0], &pic.planes[1], &pic.planes[2]);
    let (sx, sy) = (w.div_ceil(cb.width), h.div_ceil(cb.height));
    let mut out = format!("P6\n{w} {h}\n255\n").into_bytes();
    for j in 0..h {
        for i in 0..w {
            let ci = (j / sy) * cb.width + i / sx;
            let rgb = bt709.ycbcr_to_rgb(
                y.data[j * w + i] as f32,
                cb.data[ci] as f32,
                cr.data[ci] as f32,
            );
            out.extend(rgb.map(|c| (c * 255.0).round().clamp(0.0, 255.0) as u8));
        }
    }
    std::fs::write(path, out)
}

/// The input's RGBA as a PAM file (RGB_ALPHA), which image tools and viewers open as is.
fn write_pam(path: &Path, w: usize, h: usize, rgba: &[u8]) -> std::io::Result<()> {
    let mut out =
        format!("P7\nWIDTH {w}\nHEIGHT {h}\nDEPTH 4\nMAXVAL 255\nTUPLTYPE RGB_ALPHA\nENDHDR\n")
            .into_bytes();
    out.extend_from_slice(&rgba[..(w * h * 4).min(rgba.len())]);
    std::fs::write(path, out)
}

pub fn main() -> std::io::Result<()> {
    idn_open_protocol::log::set_logger(idn_open_protocol::log::print_logger);
    let mut args = parse_args();
    if args.write_files {
        std::fs::create_dir_all(&args.out)?;
    }
    let advertiser = advertise(&mut args)?;
    let report = |k: &str, v: String| {
        if let Some(a) = &advertiser {
            a.set(k, v);
        }
    };
    let mut cfg = input_config(&args);
    let site = apply_site(&args, &mut cfg);
    let mut input = Input::open(cfg)?;
    if args.tally != (false, false) {
        input.set_tally(args.tally.0, args.tally.1);
    }
    let mut run = Run::new(&args);
    let mut timers = Timers::new(&args, site);
    let deadline = idn_open_protocol::cli::deadline(args.seconds).max(run.start);
    let mut quiet_since = Instant::now();
    let mut late_node = Late::new(args.secure.node_later(args.secure_cfg.as_ref()));
    let mut last_media = Instant::now();
    while Instant::now() < deadline {
        timers.run(&args, &input);
        if let Some(node) = late_node.take(last_media.elapsed()) {
            idn_common::tool_line!(
                "IDN Node: it answers now; the source opened again with {}'s site identity",
                node.device_name()
            );
            args.secure_cfg = Some(args.secure.of_node(&node));
            // (The old one closed first: they would share a name, and a port given.)
            drop(input);
            input = Input::open(input_config(&args))?;
            if args.tally != (false, false) {
                input.set_tally(args.tally.0, args.tally.1);
            }
            timers = Timers::new(&args, None);
        }
        let Some(ev) = input.recv(
            deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(500)),
        ) else {
            if quiet_since.elapsed() > Duration::from_secs(5) && Instant::now() < deadline {
                idn_common::tool_line!("(no data for 5 s)");
                quiet_since = Instant::now();
            }
            continue;
        };
        quiet_since = Instant::now();
        if matches!(
            ev,
            InputEvent::Video(_)
                | InputEvent::Audio(_)
                | InputEvent::Compressed(_)
                | InputEvent::CompressedAudio(_)
        ) {
            last_media = quiet_since;
        }
        if !run.event(&args, &report, ev)? {
            break;
        }
    }
    run.summary(&args, input)
}

/// No sound or picture for this long: a source that doesn't let this receiver in (a site's,
/// without its identity), or one that went away.
const NO_MEDIA: Duration = Duration::from_secs(2);

/// Something that comes after the start (the machine's IDN Node, which didn't answer then),
/// taken once, when nothing that plays is interrupted for it.
struct Late<T> {
    from: Option<std::sync::mpsc::Receiver<T>>,
    here: Option<T>,
}

impl<T> Late<T> {
    /// `from`: where it comes from; `None`: nothing is awaited.
    fn new(from: Option<std::sync::mpsc::Receiver<T>>) -> Late<T> {
        Late { from, here: None }
    }

    /// It, once it is here and no media came for [`NO_MEDIA`] (`quiet`: how long none has).
    /// A source that plays without it goes on as it is, until it is lost.
    fn take(&mut self, quiet: Duration) -> Option<T> {
        if let Some(got) = self.from.as_ref().and_then(|f| f.try_recv().ok()) {
            (self.from, self.here) = (None, Some(got));
        }
        if quiet < NO_MEDIA {
            return None;
        }
        self.here.take()
    }
}

/// Discovery Server receiver advertising (§8.3.3), with `--advertise`: the advertisement;
/// with no source given, the source its connect command names (none within `--seconds`:
/// the run ends).
fn advertise(
    args: &mut Args,
) -> std::io::Result<Option<idn_open_protocol::discovery::ds::Advertiser>> {
    if !args.advertise {
        return Ok(None);
    }
    let full_name_adv = idn_open_protocol::discovery::full_name(
        &idn_open_protocol::discovery::hostname(),
        &args.name,
    );
    let sv = idn_open_protocol::discovery::ds::server_addr(args.server.as_deref().unwrap())?;
    let a = idn_open_protocol::discovery::ds::Advertiser::start(sv, &full_name_adv, "video")?;
    a.set("sdk-version", control::SDK_VERSION);
    a.set("connection-state", "disconnected");
    idn_common::tool_line!(
        "advertised as \"{full_name_adv}\" (receiver id {}) on {sv}",
        a.receiver_id
    );
    if args.addr.is_empty() {
        idn_common::tool_line!("waiting for a connect command...");
        match a
            .connect
            .lock_ok()
            .recv_timeout(Duration::from_secs(args.seconds))
        {
            Ok(src) => {
                idn_common::tool_line!("connect command: \"{src}\"");
                args.addr = src;
            }
            Err(_) => {
                idn_common::err_line!("idn-recv: no connect command within {} s", args.seconds);
                idn_common::log::exit(1);
            }
        }
    }
    Ok(Some(a))
}

/// The input as the options ask for it.
fn input_config(args: &Args) -> InputConfig {
    let transports = args
        .transports
        .iter()
        .map(|t| match t.as_str() {
            "link" => Transport::Link,
            "quic" => Transport::Quic,
            "tcp" => Transport::Tcp,
            "udp" => Transport::Udp,
            _ => Transport::Multicast,
        })
        .collect();
    InputConfig {
        source: args.addr.clone(),
        receiver_name: args.name.clone(),
        transports,
        quic_port: args.quic_port,
        low_bandwidth: args.low,
        frame_streams: args.frame_streams,
        // --max-size-cycle starts on its first entry (it used to start at
        // full size and reach the first entry only after a whole cycle).
        max_size: args
            .size_cycle
            .as_ref()
            .map_or(args.max_size, |(sizes, _)| sizes[0]),
        regions: args.regions,
        legacy: args.legacy,
        discovery_server: args.server.clone(),
        interface: args.iface,
        reconnect: !args.no_reconnect,
        queue: 64,
        // Writing files: no sound dropped when the writer falls behind (only pictures,
        // past 64 waiting); a live run stays current.
        keep_media: args.write_files,
        // A diagnostic tool: decode and count every frame, unless asked.
        skip_late: args.skip_late,
        // Unset: the machine's setting in the IDN Node, else on.
        parallel_decode: args.serial_decode.then_some(false),
        lossless_audio: args.lossless_audio,
        secure: args.secure_cfg.clone(),
        precise: args.precise,
        // --no-420: ask IDN senders for 4:2:2 pictures (§E.16.4).
        accept_420: !args.no_420,
        // --rgba: the library's conversion, with the matrix the source announced.
        rgba: (args.rgba > 0).then_some(idn_open_protocol::color::AlphaMode::Straight),
        // --sdr-white: PQ/HLG sources are tone-mapped so these nits are white (§3.10.4).
        color: idn_open_protocol::color::ColorConfig {
            sdr_white_nits: args.sdr_white,
            ..Default::default()
        },
        sync: args.sync.clone(),
        // --advertise has its own (remote-controllable) advertisement; don't add a second.
        monitoring: !args.advertise,
        ..InputConfig::new(&args.addr)
    }
}

/// An enrolment and the version of the site's options document shown.
type SiteSeen = (std::sync::Arc<idn_open_protocol::trust::Enrollment>, u64);

/// `--site`: the site's options for this input (§E.20) applied to `cfg`, over the flags
/// (a lab tool). The enrolment and the document's version, to show a newer one during the
/// run.
fn apply_site(args: &Args, cfg: &mut InputConfig) -> Option<SiteSeen> {
    if !args.site {
        return None;
    }
    let Some(e) = args.secure_cfg.as_ref().and_then(|c| c.site.clone()) else {
        idn_common::err_line!(
            "idn-recv: --site needs --trust-dir or the IDN Node (site options reach enrolled devices)"
        );
        idn_common::log::exit(2);
    };
    let o = idn_open_protocol::cli::site_options(&e);
    let view = o.for_input(&e.fingerprint(), &args.name);
    idn_common::tool_line!(
        "site options version {} for input {:?}: {}",
        o.version,
        args.name,
        idn_open_protocol::cli::site_summary(&view)
    );
    cfg.apply_site(&view);
    Some((e, o.version))
}

/// The `--max-size-cycle` state: the sizes, the period, the next step and its number.
type CycleState = (Vec<Option<(u32, u32)>>, Duration, Instant, usize);

/// What a run does on its own clock between events: the `--max-size-cycle` and
/// `--low-cycle` steps, a newer site document shown, the sync figures printed.
struct Timers {
    /// `--max-size-cycle`: the sizes, the period, the next step and its number.
    cycle: Option<CycleState>,
    /// `--low-cycle`: the period, the next step and whether it asks for the small stream.
    low_cycle: Option<(Duration, Instant, bool)>,
    /// `--site`: the enrolment and the document's version shown.
    site: Option<SiteSeen>,
    next_sync_print: Instant,
    last_sync: Option<idn_open_protocol::sync::SyncStats>,
}

impl Timers {
    fn new(args: &Args, site: Option<SiteSeen>) -> Timers {
        Timers {
            cycle: args
                .size_cycle
                .as_ref()
                .map(|(s, p)| (s.clone(), *p, Instant::now() + *p, 1usize)),
            low_cycle: args.low_cycle.map(|p| (p, Instant::now() + p, !args.low)),
            site,
            next_sync_print: Instant::now(),
            last_sync: None,
        }
    }

    /// Whatever is due now.
    fn run(&mut self, args: &Args, input: &Input) {
        if let Some((sizes, period, at, idx)) = self.cycle.as_mut()
            && Instant::now() >= *at
        {
            let size = sizes[*idx % sizes.len()];
            input.set_max_size(size);
            idn_common::tool_line!(
                "max size -> {}",
                size.map_or("full".into(), |(w, h)| format!("{w}x{h}"))
            );
            *at += *period;
            *idx += 1;
        }
        if let Some((period, at, low)) = self.low_cycle.as_mut()
            && Instant::now() >= *at
        {
            input.set_low_bandwidth(*low);
            idn_common::tool_line!("stream -> {}", if *low { "small" } else { "full" });
            *at += *period;
            *low = !*low;
        }
        // A newer site document during the run: shown; it applies at the next start.
        if let Some((e, shown)) = self.site.as_mut()
            && Instant::now() >= self.next_sync_print
        {
            let o = e.options();
            if o.version > *shown {
                *shown = o.version;
                idn_common::tool_line!(
                    "site options version {} now (applies at the next start): {}",
                    o.version,
                    idn_open_protocol::cli::site_summary(
                        &o.for_input(&e.fingerprint(), &args.name)
                    )
                );
            }
        }
        if Instant::now() >= self.next_sync_print {
            self.next_sync_print = Instant::now() + Duration::from_secs(5);
        }
        if args.sync.is_some() && Instant::now() >= self.next_sync_print - Duration::from_secs(5) {
            let st = input.stats().sync;
            if let Some(s) = st.as_ref().filter(|_| st != self.last_sync) {
                idn_common::tool_line!(
                    "sync: {} group {} delay {:.1} ms offset {} us (spread {}) need {} late {}",
                    s.mode,
                    s.group,
                    s.delay_ms,
                    s.offset_us.map_or("-".into(), |o| o.to_string()),
                    s.offset_spread_us.map_or("-".into(), |o| o.to_string()),
                    s.need_ms.map_or("-".into(), |n| format!("{n:.1} ms")),
                    s.late
                );
                self.last_sync = st;
            }
        }
    }
}

/// What a run keeps between its events: the files written, the counts and timings the
/// summary gives.
struct Run {
    video_out: Y4mOut,
    alpha_out: Y4mOut,
    wav: Option<WavOut>,
    wav_files: usize,
    /// Gaps in the sound written filled with silence, and their length in seconds.
    sound_gaps: usize,
    silence_s: f64,
    hx_video: Option<BufWriter<File>>,
    hx_started: bool,
    hx_audio: Option<BufWriter<File>>,
    first_ppm: bool,
    rgba_written: usize,
    last_pic: Option<Picture>,
    frames: usize,
    audio_n: usize,
    written: usize,
    formats: std::collections::BTreeMap<String, usize>,
    /// Connected at least once (a source lost after that is waited for).
    connected_once: bool,
    /// The pictures' colour description, as last printed.
    colour: Option<idn_open_protocol::ext::ColorInfo>,
    /// --precise: what the high-precision path delivered (§3.9.5, §E.7): its frames, and
    /// the luma eighths of the first.
    hp_frames: usize,
    frac_seen: [usize; 8],
    start: Instant,
    /// Arrival span of video, for a rate that ignores connect and fallback waits.
    video_span: Option<(Instant, Instant)>,
    /// Longest time between two video messages (a stall shows here).
    longest_gap: Duration,
    /// Latency of each video message: arrival against the sender's timestamp (its clock;
    /// meaningful when both clocks agree, e.g. the same host or NTP/PTP), and the samples
    /// left out (beyond 5 s: a clock step).
    latency_us: Vec<i64>,
    latency_steps: usize,
    /// How long before its presentation instant each synced picture came (µs; negative:
    /// after it), and the instants on the frames' clock, for comparing displays.
    early_us: Vec<i64>,
    present_site_us: Vec<i64>,
}

impl Run {
    /// A run starting now: nothing received yet.
    fn new(args: &Args) -> Run {
        Run {
            video_out: Y4mOut::new(args.out.clone(), "video"),
            alpha_out: Y4mOut::new(args.out.clone(), "alpha"),
            wav: None,
            wav_files: 0,
            sound_gaps: 0,
            silence_s: 0.0,
            hx_video: None,
            hx_started: false,
            hx_audio: None,
            first_ppm: false,
            rgba_written: 0,
            last_pic: None,
            frames: 0,
            audio_n: 0,
            written: 0,
            formats: Default::default(),
            connected_once: false,
            colour: None,
            hp_frames: 0,
            frac_seen: [0; 8],
            start: Instant::now(),
            video_span: None,
            longest_gap: Duration::ZERO,
            latency_us: Vec::new(),
            latency_steps: 0,
            early_us: Vec::new(),
            present_site_us: Vec::new(),
        }
    }

    /// One event from the input. False: the run ends (the source lost, with
    /// `--no-reconnect`).
    fn event(
        &mut self,
        args: &Args,
        report: &dyn Fn(&str, String),
        ev: InputEvent,
    ) -> std::io::Result<bool> {
        match ev {
            InputEvent::State(ConnectionState::Connecting) => {}
            InputEvent::State(ConnectionState::Connected(a)) => {
                idn_common::tool_line!(
                    "{} to {a}",
                    if self.connected_once {
                        "reconnected"
                    } else {
                        "connected"
                    }
                );
                self.connected_once = true;
                report("source-name", args.addr.clone());
                report("source-url", a.to_string());
                report("connection-state", "connected".into());
            }
            InputEvent::State(ConnectionState::Lost(r)) => {
                if !self.connected_once {
                    // Not reachable at all: report and stop, as before.
                    idn_common::err_line!("idn-recv: {r}");
                    idn_common::log::exit(1);
                }
                idn_common::tool_line!("{r}");
                report("connection-state", "disconnected".into());
                if args.no_reconnect {
                    return Ok(false);
                }
                idn_common::tool_line!("   waiting for the source to come back");
            }
            InputEvent::State(ConnectionState::Routed { name, addr }) => {
                idn_common::tool_line!("   routed to \"{name}\" at {addr}");
                report("source-url", addr.to_string());
            }
            InputEvent::Log(m) => idn_common::tool_line!("   {m}"),
            InputEvent::Error(m) => idn_common::tool_line!("<- {m}"),
            InputEvent::Networks { text, .. } => idn_common::tool_line!("   {text}"),
            InputEvent::Metadata { kind, xml } => idn_common::tool_line!("<- kind {kind}: {xml}"),
            InputEvent::Compressed(c) => self.compressed(args, c)?,
            InputEvent::CompressedAudio(a) => self.compressed_audio(args, a)?,
            InputEvent::Video(v) => self.video(args, report, v)?,
            InputEvent::Audio(a) => self.audio(args, report, a)?,
        }
        Ok(true)
    }

    /// A video message came `now`: the span of arrivals and the longest gap between two.
    fn video_arrived(&mut self, now: Instant) {
        if let Some((_, prev)) = self.video_span {
            self.longest_gap = self.longest_gap.max(now - prev);
        }
        self.video_span = Some((self.video_span.map_or(now, |(f, _)| f), now));
    }

    /// Compressed video (§E.18): counted, written as it came (an elementary stream).
    fn compressed(
        &mut self,
        args: &Args,
        c: idn_open_protocol::input::CompressedVideo,
    ) -> std::io::Result<()> {
        self.video_arrived(Instant::now());
        let vh = &c.header;
        let desc = format!(
            "{} {}x{} HX stream {} {}/{}",
            String::from_utf8_lossy(&vh.fourcc),
            vh.width,
            vh.height,
            vh.stream,
            vh.frame_rate_n,
            vh.frame_rate_d
        );
        if !self.formats.contains_key(&desc) {
            idn_common::tool_line!(
                "<- video: {desc}; first packet keyframe={} extra {} bytes",
                c.keyframe,
                c.extra.len()
            );
        }
        *self.formats.entry(desc).or_default() += 1;
        // Counted from the first keyframe; written only when files are asked for
        // (without --out an HX source ended the run with NotFound).
        if !self.hx_started && c.keyframe {
            self.hx_started = true;
            if args.write_files {
                let ext = if vh.fourcc == hx::FOURCC_H264 {
                    "h264"
                } else {
                    "hevc"
                };
                let path = args.out.join(format!("video.{ext}"));
                idn_common::tool_line!("   writing {}", path.display());
                self.hx_video = Some(BufWriter::new(File::create(path)?));
            }
        }
        if self.hx_started {
            self.frames += 1;
            // --max-frames applies here too.
            if let Some(w) = self
                .hx_video
                .as_mut()
                .filter(|_| self.frames <= args.max_frames)
            {
                // `data` already carries the parameter sets on keyframes.
                w.write_all(&c.data)?;
                self.written += 1;
            }
        }
        Ok(())
    }

    /// AAC (§E.19): counted, written with ADTS headers.
    fn compressed_audio(
        &mut self,
        args: &Args,
        a: idn_open_protocol::input::CompressedAudio,
    ) -> std::io::Result<()> {
        let Some(h) = hx::adts_header(&a.config, a.data.len()) else {
            idn_common::tool_line!("<- audio: AAC config not expressible as ADTS");
            return Ok(());
        };
        self.audio_n += 1;
        if self.audio_n == 1 {
            idn_common::tool_line!(
                "<- audio: AAC {} ch {} Hz {} samples",
                a.header.channels,
                a.header.sample_rate,
                a.header.samples
            );
        }
        if !args.write_files {
            return Ok(());
        }
        if self.hx_audio.is_none() {
            let path = args.out.join("audio.aac");
            idn_common::tool_line!("   writing {}", path.display());
            self.hx_audio = Some(BufWriter::new(File::create(path)?));
        }
        let w = self.hx_audio.as_mut().unwrap();
        w.write_all(&h)?;
        w.write_all(&a.data)?;
        Ok(())
    }

    /// A picture: counted and checked, written as Y4M (or PPM).
    fn video(
        &mut self,
        args: &Args,
        report: &dyn Fn(&str, String),
        v: VideoIn,
    ) -> std::io::Result<()> {
        let now = Instant::now();
        self.video_arrived(now);
        self.video_timing(&v, now);
        self.video_rgba(args, &v)?;
        self.video_colour(&v);
        let (vh, pic) = (&v.header, v.picture);
        Self::report_video(report, vh, &pic);
        self.video_format(vh, &pic);
        self.write_frame(args, vh, pic)
    }

    /// A picture's timing, arrived `now`: its latency against the sender's clock, and how
    /// early a synced one came before its presentation instant.
    fn video_timing(&mut self, v: &VideoIn, now: Instant) {
        let wall = idn_common::epoch::now().as_nanos() as i64 / 100;
        // Samples across a clock step (either side) would swamp the figures.
        let lat = wall.saturating_sub(v.header.timestamp) / 10;
        if let Some(at) = v.present_at {
            let early = match at.checked_duration_since(now) {
                Some(d) => d.as_micros() as i64,
                None => -(now.duration_since(at).as_micros() as i64),
            };
            self.early_us.push(early);
        }
        if let Some(t) = v.present_site_us {
            self.present_site_us.push(t);
        }
        if lat.abs() < 5_000_000 {
            self.latency_us.push(lat);
        } else {
            self.latency_steps += 1;
        }
    }

    /// `--rgba N`: the first N pictures' RGBA (the input's conversion) written as PAM.
    fn video_rgba(&mut self, args: &Args, v: &VideoIn) -> std::io::Result<()> {
        if self.rgba_written < args.rgba
            && let Some(rgba) = v.rgba.as_deref()
        {
            self.rgba_written += 1;
            let path = args.out.join(format!("rgba-{:04}.pam", self.rgba_written));
            write_pam(&path, v.picture.width, v.picture.height, rgba)?;
            if self.rgba_written == 1 {
                idn_common::tool_line!("   writing {} (matrix {})", path.display(), v.color.matrix);
            }
        }
        Ok(())
    }

    /// The colour description printed when it changes; the high-precision pictures
    /// counted, and the luma eighths of the first (`--precise`).
    fn video_colour(&mut self, v: &VideoIn) {
        if self.colour.as_ref() != Some(&v.color) {
            let c = &v.color;
            idn_common::tool_line!(
                "colour: primaries {} transfer {} matrix {} range {} bits {} alpha {} siting {}",
                c.primaries,
                c.transfer,
                c.matrix,
                c.range,
                c.bits,
                c.alpha,
                c.siting
            );
            self.colour = Some(v.color.clone());
        }
        if v.picture.high_precision {
            self.hp_frames += 1;
        }
        if let Some(p) = v.picture.precise.as_ref().filter(|_| self.hp_frames == 1) {
            for &s in &p[0].data {
                self.frac_seen[((s >> 5) & 7) as usize] += 1;
            }
        }
    }

    /// The picture's format counted (and printed the first time it is seen).
    fn video_format(&mut self, vh: &VideoHeader, pic: &Picture) {
        let field = match vh.field_id {
            VideoHeader::BOTH_FIELDS => "fields 1+2".to_owned(),
            id => format!("field {id}"),
        };
        let desc = format!(
            "{} {}x{} {:?} Q{}{} {} stream {} {}/{}",
            String::from_utf8_lossy(&vh.fourcc),
            vh.width,
            vh.height,
            pic.format,
            pic.quality,
            if pic.short_dc { " shortDC" } else { "" },
            field,
            vh.stream,
            vh.frame_rate_n,
            vh.frame_rate_d
        );
        if !self.formats.contains_key(&desc) {
            idn_common::tool_line!("<- video: {desc}; metadata {:?}", vh.metadata);
        }
        *self.formats.entry(desc).or_default() += 1;
    }

    /// A whole frame counted and, up to `--max-frames`, written as Y4M (16-bit with
    /// `--precise`; its alpha in a file of its own); the first also as PPM. Kept as the
    /// last (written at the end), the one before given back to the decoder.
    fn write_frame(
        &mut self,
        args: &Args,
        vh: &VideoHeader,
        frame: Picture,
    ) -> std::io::Result<()> {
        let cs = match frame.fourcc {
            Fourcc::Shq0 => "C420mpeg2",
            Fourcc::Shq2 | Fourcc::Shq7 => "C422",
            Fourcc::Shq4 | Fourcc::Shq9 => "C444",
        };
        let rate = (vh.frame_rate_n, vh.frame_rate_d);
        let p = &frame.planes;
        self.video_out.interlaced = vh.interlaced();
        self.alpha_out.interlaced = vh.interlaced();
        self.frames += 1;
        if self.frames <= args.max_frames {
            self.written += 1;
            match &frame.precise {
                // --precise: 16-bit little-endian Y4M (P216 convention: 8-bit v = v << 8).
                Some(hp) => {
                    let cs16 = match cs {
                        "C420mpeg2" => "C420p16",
                        "C422" => "C422p16",
                        _ => "C444p16",
                    };
                    let raw: Vec<Vec<u8>> = hp[..3]
                        .iter()
                        .map(|pl| pl.data.iter().flat_map(|v| v.to_le_bytes()).collect())
                        .collect();
                    self.video_out.write_raw(
                        frame.width,
                        frame.height,
                        cs16,
                        rate,
                        &[&raw[0], &raw[1], &raw[2]],
                    )?;
                }
                None => self.video_out.write(
                    frame.width,
                    frame.height,
                    cs,
                    rate,
                    &[&p[0], &p[1], &p[2]],
                )?,
            }
            if let Some(a) = p.get(3) {
                self.alpha_out
                    .write(frame.width, frame.height, "Cmono", rate, &[a])?;
            }
        }
        if !self.first_ppm && args.write_files {
            write_ppm(args.out.join("frame-first.ppm"), &frame)?;
            self.first_ppm = true;
        }
        // The one before: its memory back to the decoder for the next picture.
        if let Some(old) = self.last_pic.replace(frame) {
            old.recycle();
        }
        Ok(())
    }

    /// The picture's format as the advertisement reports it (`--advertise`).
    fn report_video(report: &dyn Fn(&str, String), vh: &VideoHeader, pic: &Picture) {
        report("video-present", "true".into());
        report(
            "video-codec",
            String::from_utf8_lossy(&vh.fourcc).to_lowercase(),
        );
        report("video-resolution", format!("{}x{}", vh.width, vh.height));
        report(
            "video-frame-rate",
            format!("{}/{}", vh.frame_rate_n, vh.frame_rate_d),
        );
        report(
            "video-frame-type",
            if vh.interlaced() {
                "interlaced"
            } else {
                "progressive"
            }
            .into(),
        );
        report(
            "video-has-alpha",
            matches!(pic.fourcc, Fourcc::Shq7 | Fourcc::Shq9).to_string(),
        );
    }

    /// Sound: counted, written as WAV.
    fn audio(
        &mut self,
        args: &Args,
        report: &dyn Fn(&str, String),
        a: idn_open_protocol::input::AudioIn,
    ) -> std::io::Result<()> {
        self.audio_n += 1;
        let ah = &a.header;
        report("audio-present", "true".into());
        report(
            "audio-codec",
            String::from_utf8_lossy(&ah.fourcc).into_owned(),
        );
        report("audio-channels", ah.channels.to_string());
        report("audio-sample-rate", ah.sample_rate.to_string());
        if self.audio_n == 1 {
            idn_common::tool_line!(
                "<- audio: {} {} ch {} Hz {} samples",
                String::from_utf8_lossy(&ah.fourcc),
                ah.channels,
                ah.sample_rate,
                ah.samples
            );
        }
        if !args.write_files {
            return Ok(());
        }
        let w = match &mut self.wav {
            Some(w) if w.channels == ah.channels && w.rate == ah.sample_rate => w,
            // A new format starts a new file; the earlier recording stays.
            _ => {
                let name = match self.wav_files {
                    0 => "audio.wav".to_owned(),
                    n => format!("audio-{n}.wav"),
                };
                self.wav_files += 1;
                if self.wav_files > 1 {
                    idn_common::tool_line!(
                        "   audio changed to {} ch {} Hz: writing {name}",
                        ah.channels,
                        ah.sample_rate
                    );
                }
                self.wav.insert(WavOut::create(
                    args.out.join(name),
                    ah.channels,
                    ah.sample_rate,
                )?)
            }
        };
        let silence = w.write(ah.timecode, &a.channels)?;
        if silence > 0 {
            self.sound_gaps += 1;
            self.silence_s += silence as f64 / f64::from(ah.sample_rate.max(1));
        }
        Ok(())
    }

    /// The files closed and the run's summary printed; the input stopped partway (its
    /// endpoints print their transport statistics there).
    fn summary(self, args: &Args, input: Input) -> std::io::Result<()> {
        let Run {
            mut video_out,
            mut alpha_out,
            mut hx_video,
            mut hx_audio,
            last_pic,
            frames,
            written,
            formats,
            hp_frames,
            frac_seen,
            start,
            video_span,
            longest_gap,
            mut latency_us,
            latency_steps,
            mut early_us,
            present_site_us,
            sound_gaps,
            silence_s,
            ..
        } = self;
        if let Some(p) = last_pic.as_ref().filter(|_| args.write_files) {
            write_ppm(args.out.join("frame-last.ppm"), p)?;
        }
        for f in [&mut video_out, &mut alpha_out] {
            if let Some(w) = f.file.as_mut() {
                w.flush()?;
            }
        }
        for w in [hx_video.as_mut(), hx_audio.as_mut()].into_iter().flatten() {
            w.flush()?;
        }
        let st = input.stats();
        drop(input); // stops the endpoints, which print their transport statistics
        let secs = start.elapsed().as_secs_f64();
        // (An answer, written whole: after the lines said so far.)
        idn_common::log::flush(idn_common::log::LAST_LINES);
        println!("\nsummary after {secs:.1} s:");
        // Rate between the first and last video arrival: connecting, a 2 s secure-QUIC attempt
        // or a quiet tail don't count.
        let rate = match video_span {
            Some((f, l)) if l > f && st.video > 1 => {
                (st.video - 1) as f64 / l.duration_since(f).as_secs_f64()
            }
            _ => st.video as f64 / secs,
        };
        println!(
            "  video messages decoded: {} ({rate:.2}/s), errors: {}, longest gap {:.0} ms, late (skipped) {}",
            st.video,
            st.video_errors,
            longest_gap.as_secs_f64() * 1e3,
            st.late
        );
        println!("  frames (fields combined): {frames}, written: {written}");
        if st.fields_unpaired > 0 {
            println!(
                "  fields left out, the other of their frame missing: {}",
                st.fields_unpaired
            );
        }
        if latency_us.len() > 1 {
            latency_us.sort_unstable();
            let at = |q: f64| latency_us[((latency_us.len() - 1) as f64 * q) as usize] as f64 / 1e3;
            println!(
                "  latency (sender's clock): median {:.1} / p99 {:.1} / max {:.1} ms{}",
                at(0.5),
                at(0.99),
                at(1.0),
                if latency_steps > 0 {
                    format!(" ({latency_steps} samples beyond 5 s left out: a clock step?)")
                } else {
                    String::new()
                }
            );
        }
        if let Some(s) = &st.sync {
            println!(
                "  sync: {} group {} delay {:.1} ms offset {} us need {} late {}",
                s.mode,
                s.group,
                s.delay_ms,
                s.offset_us.map_or("-".into(), |o| o.to_string()),
                s.need_ms.map_or("-".into(), |n| format!("{n:.1} ms")),
                s.late
            );
        }
        if early_us.len() > 1 {
            early_us.sort_unstable();
            let at = |q: f64| early_us[((early_us.len() - 1) as f64 * q) as usize] as f64 / 1e3;
            println!(
                "  sync hand-over: median {:.1} ms before the presentation instant (p1 {:.1}, p99 {:.1}); first/last instant {} / {} us",
                at(0.5),
                at(0.01),
                at(0.99),
                present_site_us.first().copied().unwrap_or(0),
                present_site_us.last().copied().unwrap_or(0)
            );
        }
        println!(
            "  video bytes: {} ({:.0} per message)",
            st.video_bytes,
            st.video_bytes as f64 / st.video.max(1) as f64
        );
        if st.extensions.iter().any(|e| e == "regions/1") {
            println!(
                "  changed regions: on, whole pictures asked for: {}",
                st.region_refreshes
            );
        }
        if st.hx_keyframes > 0 {
            println!(
                "  HX keyframes: {}, asked for: {}, frames discarded waiting for a keyframe: {}",
                st.hx_keyframes, st.hx_key_requests, st.hx_discarded
            );
        }
        println!(
            "  audio messages decoded: {}, errors: {}",
            st.audio, st.audio_errors
        );
        println!("  control/metadata messages: {}", st.metadata);
        if st.mc_rejected > 0 {
            println!(
                "  encrypted multicast packets rejected (wrong key, tampered or replayed): {}",
                st.mc_rejected
            );
        }
        if st.reconnects > 0 {
            println!("  reconnects: {}", st.reconnects);
        }
        println!(
            "  encrypted: {}",
            match (st.link_mode, st.encrypted, st.site_trust) {
                (Some("open"), _, _) => "yes (IDN link, not authenticated)",
                (Some("s1"), _, _) => "yes (IDN link, secure/1 passphrase)",
                (Some("pair"), _, _) => "yes (IDN link, linked computers)",
                (Some(_), _, _) => "yes (IDN link, secure/2 site trust)",
                (None, true, _) if st.linked => "yes (pair/1, linked computers)",
                (None, true, true) => "yes (secure/2, site trust)",
                (None, true, false) => "yes (secure/1, passphrase)",
                _ => "no",
            }
        );
        if st.key_changed {
            println!("  warning: the source's link key changed since the last connection");
        }
        if hp_frames > 0 || args.precise {
            println!("  high-precision frames: {hp_frames}");
            if args.precise && hp_frames > 0 {
                let total: usize = frac_seen.iter().sum();
                let pct: Vec<String> = frac_seen
                    .iter()
                    .map(|&n| format!("{:.1}", 100.0 * n as f64 / total.max(1) as f64))
                    .collect();
                println!(
                    "  luma eighths in first such frame (% for 0/8..7/8): {}",
                    pct.join(" ")
                );
            }
        }
        if !st.extensions.is_empty() {
            println!("  IDN extensions: {}", st.extensions.join(" "));
        }
        if let Some(r) = st.rtt_ms {
            println!("  round-trip time: {r:.2} ms");
        }
        if let Some(s) = &st.sender_report {
            // (On the multicast stream: the stream's quality too, which is what comes.)
            let group = s
                .group_q
                .map_or(String::new(), |g| format!(" (multicast stream Q{g})"));
            // (The source's SpeedHQ encodes since its start, for all receivers, when it says.)
            let encodes = s
                .shq_encodes
                .map_or(String::new(), |n| format!(", encodes {n}"));
            // On the multicast stream nothing is encoded for this receiver: its `enc_ms` is
            // 0 by design (§E.5), not a 0 ms encode.
            let encode = match s.group_q {
                Some(_) => "encode – (multicast)".to_owned(),
                None => format!("encode {:.1} ms", s.enc_ms),
            };
            println!(
                "  sender reports: {} sent, {} skipped, {encode}, Q{}{group}, {:.2} Mbit/s{encodes}",
                s.v_tx, s.v_skipped, s.q, s.mbps
            );
        }
        if st.dropped > 0 {
            // (Writing files, only pictures are dropped: sound waits, however far behind.)
            println!(
                "  media events dropped (consumer behind): {} ({} pictures)",
                st.dropped, st.video_dropped
            );
        }
        let ring = &st.ring;
        if !ring.copy_longest.is_zero() || ring.gone > 0 {
            println!(
                "  from this machine's memory: {} pictures gone before they were copied, {} passed over for a newer one, copying one {:.1} ms (longest {:.1} ms)",
                ring.gone,
                ring.passed,
                ring.copy.as_secs_f64() * 1e3,
                ring.copy_longest.as_secs_f64() * 1e3
            );
        }
        if sound_gaps > 0 {
            println!(
                "  sound lost on the way, filled with silence in the file: {sound_gaps} gaps, {:.0} ms",
                silence_s * 1e3
            );
        }
        for (k, n) in &st.via {
            println!("  {n:6} x {k}");
        }
        for (k, n) in &formats {
            println!("  {n:6} x {k}");
        }
        println!("  output in {}", args.out.display());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{Late, NO_MEDIA, silence_before};
    use std::time::Duration;

    /// A Node that answers after the start is taken once, as soon as nothing plays: at once
    /// by a receiver its source refuses, and not before the loss by one that plays.
    #[test]
    fn a_late_node_is_taken_when_nothing_plays() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut late = Late::new(Some(rx));
        assert_eq!(late.take(NO_MEDIA * 10), None, "not here yet");
        tx.send(7).unwrap();
        assert_eq!(late.take(Duration::from_millis(30)), None, "a source plays");
        // (Whoever looked for it is gone.)
        drop(tx);
        assert_eq!(late.take(Duration::ZERO), None);
        assert_eq!(late.take(NO_MEDIA), Some(7));
        assert_eq!(late.take(NO_MEDIA * 10), None, "once");
        // None awaited: with its Node from the start, or told to do without.
        assert_eq!(Late::<i32>::new(None).take(NO_MEDIA), None);
    }

    /// Lost sound is filled with silence of its length, so the file keeps its timing; the
    /// sender's jitter, a step back or a restarted timeline are not.
    #[test]
    fn lost_sound_is_filled_with_its_length_of_silence() {
        // 48 kHz, blocks of 240 frames: 5 ms, 50_000 in 100 ns units.
        let block = 50_000;
        assert_eq!(silence_before(None, 0, 240, 48_000), 0, "the first block");
        assert_eq!(
            silence_before(Some(block), block, 240, 48_000),
            0,
            "in time"
        );
        assert_eq!(
            silence_before(Some(block), block + 9_000, 240, 48_000),
            0,
            "jitter"
        );
        assert_eq!(
            silence_before(Some(block), block - 9_000, 240, 48_000),
            0,
            "early"
        );
        // One block lost, then three.
        assert_eq!(silence_before(Some(block), 2 * block, 240, 48_000), 240);
        assert_eq!(silence_before(Some(block), 4 * block, 240, 48_000), 720);
        // Half a block or more counts (rounded to frames): 3 ms at 44.1 kHz (a block of
        // 240 is 5.4 ms there), and not 2.5 ms.
        assert_eq!(silence_before(Some(0), 30_000, 240, 44_100), 132);
        assert_eq!(silence_before(Some(0), 25_000, 240, 44_100), 0);
        // A timeline that restarts or jumps far: nothing.
        assert_eq!(silence_before(Some(block), -5, 240, 48_000), 0);
        assert_eq!(silence_before(Some(0), 60_000_000, 240, 48_000), 0);
        assert_eq!(silence_before(Some(0), i64::MAX, 240, 48_000), 0);
        assert_eq!(silence_before(Some(i64::MAX), 0, 240, 48_000), 0);
    }
}
