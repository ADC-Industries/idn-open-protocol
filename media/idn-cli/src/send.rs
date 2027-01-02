//! IDN sender (NDI-Compatible) with a generated test signal: colour bars with a moving box and a frame
//! counter, plus a 1 kHz tone. Publishes on mDNS (chapter 5) and/or a Discovery Server
//! (chapter 8).
//!
//! Options: `idn send --help`.

// Frames end in `..Default::default()`: the library's `gpu` feature adds a field (this file
// is also built into the `idn` command, whose own features don't say).
#![allow(clippy::needless_update)]

use idn_common::sync::LockOk as _;

use idn_open_protocol::discovery::responder::{HostInfo, Published, Responder};
use idn_open_protocol::hx::{
    AccessUnit, CompressedPacket, FLAG_KEYFRAME, FOURCC_AAC, FOURCC_H264, FOURCC_HEVC,
    access_units, adts_frames,
};
use idn_open_protocol::picture::Planes8;
use idn_open_protocol::roads::{Networks, NetworksMode};
use idn_open_protocol::sender::{MediaFrame, Sender, SenderConfig};
use idn_open_protocol::shq::{Fourcc, Plane, Plane16};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// 75% bars in BT.709 limited-range Y′CbCr: white, yellow, cyan, green, magenta, red, blue.
const BARS: [(u8, u8, u8); 7] = [
    (180, 128, 128),
    (168, 44, 136),
    (145, 147, 44),
    (133, 63, 52),
    (63, 193, 204),
    (51, 109, 212),
    (28, 212, 120),
];

/// The test pattern's frame `n`. `reuse`: an earlier frame's planes the sender is done
/// with, filled again (a fresh 4K frame each time was 241,000 page faults a second, the
/// tool's own, hiding the library's costs in a profile).
fn picture(
    fourcc: Fourcc,
    w: usize,
    h: usize,
    n: u64,
    interlaced: bool,
    reuse: Option<Vec<Plane>>,
) -> Vec<Plane> {
    let mut old = reuse.unwrap_or_default().into_iter().map(|p| p.data);
    let (cw, ch) = match fourcc {
        Fourcc::Shq0 => (w.div_ceil(2), h.div_ceil(2)),
        _ => (w.div_ceil(2), h),
    };
    let bar = |x: usize| BARS[(x * 7 / w).min(6)];
    let strip_top = h - h / 12;
    let (bx0, bx1) = (
        (n as usize * 8) % w.max(1),
        ((n as usize * 8) % w.max(1) + w / 10).min(w),
    );
    let (by0, by1) = (h / 3, h / 3 + h / 6);
    // Bars are the same on every line: build each row kind once, then copy rows.
    let mut fill = |pw: usize,
                    ph: usize,
                    scale_y: usize,
                    bars: &dyn Fn(usize) -> u8,
                    boxv: u8,
                    strip: &dyn Fn(usize) -> u8|
     -> Plane {
        // Plane column → picture column (chroma of an odd width has (w + 1) / 2).
        let px = |x: usize| x * w / pw.max(1);
        let bars_row: Vec<u8> = (0..pw).map(|x| bars(px(x))).collect();
        let mut box_row = bars_row.clone();
        let b0 = (bx0 * pw / w.max(1)).min(pw);
        box_row[b0..(bx1 * pw).div_ceil(w.max(1)).clamp(b0, pw)].fill(boxv);
        let strip_row: Vec<u8> = (0..pw).map(|x| strip(px(x))).collect();
        let mut data = old.next().unwrap_or_default();
        data.clear();
        data.reserve(pw * ph);
        for y in 0..ph {
            let fy = y * scale_y;
            data.extend_from_slice(if fy >= strip_top {
                &strip_row
            } else if fy >= by0 && fy < by1 {
                &box_row
            } else {
                &bars_row
            });
        }
        Plane {
            width: pw,
            height: ph,
            data,
        }
    };
    let counter = |x: usize| {
        if (n >> (x * 32 / w)) & 1 == 1 {
            200
        } else {
            16
        }
    };
    let mut planes = vec![
        fill(w, h, 1, &|x| bar(x).0, 235, &counter),
        fill(cw, ch, h / ch, &|x| bar(x).1, 128, &|_| 128),
        fill(cw, ch, h / ch, &|x| bar(x).2, 128, &|_| 128),
    ];
    if interlaced {
        // Field-order check band: in the top tenth of the left quarter, even frame lines
        // are black (Y 16) and odd frame lines white (Y 235), so field 1 is black there and
        // field 2 white, and a swapped weave is visible.
        for y in 0..h / 10 {
            let v = if y % 2 == 0 { 16 } else { 235 };
            planes[0].data[y * w..y * w + w / 4].fill(v);
        }
    }
    if fourcc.has_alpha() {
        planes.push(fill(
            w,
            h,
            1,
            &|x| if x < w / 2 { 255 } else { 128 },
            255,
            &|x| if x < w / 2 { 255 } else { 128 },
        ));
    }
    planes
}

/// The command line as it is read.
type Cli = idn_open_protocol::cli::Args;

/// `idn send --help`.
const USAGE: &str = "usage: idn send [--name NAME] [--size WxH] [--fps N/D] [--fourcc SHQ2|SHQ0|SHQ7] [--quality Q]\n\
         \x20               [--seconds N (30)] [--port P] [--server HOST[:PORT]] [--no-mdns | --mdns] [--groups a,b] [--ptz]\n\
         \x20               [--multicast] [--interlaced] [--hx FILE.h264|.hevc [--hevc] [--aac FILE.aac]]\n\
         \x20               [--ds-advertise (with --server)] [--bitrate MBPS] [--static]\n\
         \x20               [--passphrase TEXT|-|@FILE | env IDN_PASSPHRASE] [--require-encryption] [--sticky-file PATH] [--no-node]\n\
         \x20               [--p216 [--hdr pq|hlg]] [--pause START:LEN] [--no-link] [--frame-streams] [--adapt [--floor Q]]\n\
         \x20               [--loss-pct P (messages lost in a second before --adapt and file transfers react, %: 0.5)]\n\
         \x20               [--networks one|both|auto[:INTERFACE,INTERFACE] (over two networks at once; env IDN_NETWORKS)]\n\
         \x20               [--regions] [--mc-encrypted | --mc-per-receiver] [--mc-unsigned] [--mc-key-interval SECS]\n\
         \x20               [--mc-interface ADDRESS (the network the multicast goes out on; env IDN_MULTICAST_INTERFACE)]\n\
         \x20               [--no-listing] [--separate-audio] [--pace FPS (real rate under the --fps label)]\n\
         \x20               [--site (apply the site's options for this output, with --trust-dir or the IDN Node; they win over flags here)]";

/// The command line, as given: every option's value (defaults where not given), and
/// the parser, for usage errors found later.
struct Opts {
    args: Cli,
    name: String,
    size: (usize, usize),
    fps: (u32, u32),
    fourcc: Fourcc,
    quality: u8,
    secs: u64,
    port: u16,
    server: Option<String>,
    /// mDNS: on by default, off with a Discovery Server unless forced (§8.3.7).
    mdns: Option<bool>,
    groups: Vec<String>,
    ptz: bool,
    multicast: bool,
    no_listing: bool,
    separate_audio: bool,
    pace: Option<f64>,
    site: bool,
    link: bool,
    frame_streams: bool,
    adapt: bool,
    floor: u8,
    loss_pct: f64,
    /// Over two networks at once (`roads/1`).
    networks: Networks,
    regions: bool,
    mc: idn_open_protocol::mcast::McConfig,
    interlaced: bool,
    hx_file: Option<String>,
    aac_file: Option<String>,
    hevc: bool,
    ds_advertise: bool,
    target_mbps: Option<f64>,
    still: bool,
    /// --pause START:LEN: no media from START s for LEN s; the session stays open.
    pause: Option<(f64, f64)>,
    p216: bool,
    hdr: Option<String>,
    secure_args: idn_open_protocol::cli::SecureArgs,
}

fn parse_args() -> Opts {
    let mut o = Opts::defaults(Cli::new(USAGE));
    while let Some(a) = o.args.next() {
        o.option(&a);
    }
    o.check();
    o
}

impl Opts {
    /// Every option at its default.
    fn defaults(args: Cli) -> Opts {
        Opts {
            args,
            name: "CLEAN".to_owned(),
            size: (1280, 720),
            fps: (30000, 1001),
            fourcc: Fourcc::Shq2,
            quality: 92,
            secs: 30,
            port: 0,
            server: None,
            mdns: None,
            groups: vec!["public".to_owned()],
            ptz: false,
            multicast: false,
            no_listing: false,
            separate_audio: false,
            pace: None,
            site: false,
            link: true,
            frame_streams: false,
            adapt: false,
            floor: 50,
            loss_pct: idn_open_protocol::sender::LOSS_PCT,
            networks: Networks::of_machine().unwrap_or_default(),
            regions: false,
            mc: idn_open_protocol::mcast::McConfig::default(),
            interlaced: false,
            hx_file: None,
            aac_file: None,
            hevc: false,
            ds_advertise: false,
            target_mbps: None,
            still: false,
            pause: None,
            p216: false,
            hdr: None,
            secure_args: idn_open_protocol::cli::SecureArgs::default(),
        }
    }

    /// One option, `a`, with its value where it takes one.
    fn option(&mut self, a: &str) {
        let args = &mut self.args;
        match a {
            "--name" => self.name = args.value("--name"),
            "--size" => self.size = size_option(args),
            "--fps" => self.fps = fps_option(args),
            "--fourcc" => self.fourcc = fourcc_option(args),
            "--quality" => self.quality = args.value("--quality"),
            "--seconds" => self.secs = args.value("--seconds"),
            "--port" => self.port = args.value("--port"),
            "--server" => self.server = Some(args.value("--server")),
            "--no-mdns" => self.mdns = Some(false),
            "--mdns" => self.mdns = Some(true),
            "--groups" => {
                self.groups = args
                    .value::<String>("--groups")
                    .split(',')
                    .map(str::to_owned)
                    .collect()
            }
            "--ptz" => self.ptz = true,
            "--multicast" => self.multicast = true,
            "--no-listing" => self.no_listing = true,
            "--separate-audio" => self.separate_audio = true,
            "--pace" => self.pace = Some(args.value("--pace")),
            "--site" => self.site = true,
            "--no-link" => self.link = false,
            "--frame-streams" => self.frame_streams = true,
            "--adapt" => self.adapt = true,
            "--floor" => self.floor = args.value("--floor"),
            "--loss-pct" => self.loss_pct = args.value("--loss-pct"),
            "--networks" => {
                let said: String = args.value("--networks");
                self.networks = Networks::parse(&said).unwrap_or_else(|| {
                    args.fail("--networks: one, both or auto, then :interface,interface")
                })
            }
            "--regions" => self.regions = true,
            "--mc-encrypted" => self.mc.mode = idn_open_protocol::mcast::Mode::Encrypted,
            "--mc-per-receiver" => self.mc.mode = idn_open_protocol::mcast::Mode::PerReceiver,
            "--mc-unsigned" => self.mc.signatures = false,
            "--mc-key-interval" => self.mc.key_interval = key_interval_option(args),
            "--mc-interface" => self.mc.interface = Some(args.value("--mc-interface")),
            "--interlaced" => self.interlaced = true,
            "--hx" => self.hx_file = Some(args.value("--hx")),
            "--aac" => self.aac_file = Some(args.value("--aac")),
            "--hevc" => self.hevc = true,
            "--ds-advertise" => self.ds_advertise = true,
            "--bitrate" => self.target_mbps = Some(args.value("--bitrate")),
            "--static" => self.still = true,
            "--pause" => self.pause = Some(pause_option(args)),
            "--p216" => self.p216 = true,
            "--hdr" => self.hdr = Some(args.value("--hdr")),
            f if self.secure_args.take(f, args) => {}
            "-h" | "--help" => args.help(),
            s => args.fail(&format!("unexpected argument: {s}")),
        }
    }

    /// The options checked together, before anything is announced: a usage error must
    /// not leave a ghost source.
    fn check(&self) {
        if self.interlaced && self.fourcc == Fourcc::Shq0 {
            self.args
                .fail("interlaced 4:2:0 is not specified (spec §3.10.1); use SHQ2 or SHQ7");
        }
        if self.ds_advertise && self.server.is_none() {
            self.args.fail("--ds-advertise needs --server");
        }
    }

    /// The pictures' colour description: 10 bits with `--p216` (progressive SHQ2 only),
    /// BT.2020 with PQ or HLG with `--hdr` (with `--p216` only).
    fn color(&self) -> idn_open_protocol::ext::ColorInfo {
        if self.hdr.is_some() && !self.p216 {
            self.args.fail("--hdr needs --p216");
        }
        let mut color = idn_open_protocol::ext::ColorInfo::default();
        if self.p216 {
            color.bits = 10;
            if self.fourcc != Fourcc::Shq2 || self.interlaced {
                self.args.fail("--p216 sends progressive SHQ2");
            }
        }
        match self.hdr.as_deref() {
            None => {}
            Some(t @ ("pq" | "hlg")) => {
                (color.primaries, color.matrix) = ("bt_2020".into(), "bt_2020".into());
                color.transfer = if t == "pq" {
                    "bt_2100_pq"
                } else {
                    "bt_2100_hlg"
                }
                .into();
            }
            Some(t) => self.args.fail(&format!("--hdr {t}: use pq or hlg")),
        }
        color
    }

    /// With the IDN Node: its machine name, interface and (unless --server) Discovery
    /// Server, as library outputs take them (spec/extensions/idn-node.md §N.1). The host
    /// and the full name shown; without the Node, `host` and `full` as they are.
    fn on_node_machine(
        &mut self,
        secure: Option<&idn_open_protocol::secure::SecureConfig>,
        host: HostInfo,
        full: String,
    ) -> std::io::Result<(HostInfo, String)> {
        let node_machine = secure
            .and_then(|c| c.site.as_ref())
            .and_then(|e| e.node_machine());
        Ok(match &node_machine {
            Some(m) => {
                if self.server.is_none() {
                    self.server = m.discovery_server.clone();
                }
                let host = HostInfo::local(m.interface)?;
                let shown = m.name.as_ref().unwrap_or(&host.host);
                let full = idn_open_protocol::discovery::full_name(shown, &self.name);
                (host, full)
            }
            None => (host, full),
        })
    }

    /// `--site`: the site's options for this output (§E.20) over the flags (a lab tool).
    fn apply_site(&mut self, secure: Option<&idn_open_protocol::secure::SecureConfig>) {
        let Some(e) = secure.and_then(|c| c.site.clone()) else {
            self.args.fail(
                "--site needs --trust-dir or the IDN Node (site options reach enrolled devices)",
            )
        };
        let o = idn_open_protocol::cli::site_options(&e);
        let view = o.for_output(&e.fingerprint(), &self.name);
        idn_common::tool_line!(
            "site options version {} for output {:?}: {}",
            o.version,
            self.name,
            idn_open_protocol::cli::site_summary(&view)
        );
        if let Some(q) = view.u32("quality") {
            self.quality = q.clamp(1, 100) as u8;
        }
        if let Some(v) = view.bool("frames.enabled") {
            self.frame_streams = v;
        }
        if let Some(v) = view.bool("regions.enabled") {
            self.regions = v;
        }
        if let Some(v) = view.bool("adapt.enabled") {
            self.adapt = v;
        }
        if let Some(q) = view.u32("adapt.floor") {
            self.floor = q.clamp(1, 100) as u8;
        }
        if let Some(p) = view.f64("adapt.loss_pct") {
            self.loss_pct = p.clamp(0.0, 100.0);
        }
        if let Some(m) = view.get("networks.mode").and_then(NetworksMode::from_name)
            && Networks::of_machine().is_none()
        {
            self.networks = m.into();
        }
        if let Some(v) = view.bool("link.enabled") {
            self.link = v;
        }
        match view.get("mcast.mode") {
            Some("off") => self.multicast = false,
            Some(m @ ("plain" | "encrypted" | "per-receiver")) => {
                self.multicast = true;
                self.mc.mode = match m {
                    "encrypted" => idn_open_protocol::mcast::Mode::Encrypted,
                    "per-receiver" => idn_open_protocol::mcast::Mode::PerReceiver,
                    _ => idn_open_protocol::mcast::Mode::Plain,
                };
            }
            _ => {}
        }
        if let Some(v) = view.bool("mcast.signed") {
            self.mc.signatures = v;
        }
        if let Some(secs) = view.u32("mcast.key_interval_s") {
            self.mc.key_interval = Duration::from_secs(secs.clamp(60, 86_400) as u64);
        }
        // secure.require is followed live by the library (SecureConfig::requires).
    }

    /// The sender as the options ask for it, shown as `full` (the multicast settings
    /// handed over).
    fn sender_config(
        &mut self,
        full: &str,
        color: idn_open_protocol::ext::ColorInfo,
        secure: Option<idn_open_protocol::secure::SecureConfig>,
    ) -> SenderConfig {
        SenderConfig {
            name: full.to_owned(),
            quality: self.quality,
            capabilities: ptz_capabilities(self.ptz),
            multicast: self.multicast,
            hx: self.hx_file.is_some(),
            target_mbps: self.target_mbps,
            color,
            secure,
            link: self.link.then(idn_open_protocol::link::LinkConfig::default),
            frame_streams: self.frame_streams,
            adapt_floor: self.adapt.then_some(self.floor),
            loss_pct: self.loss_pct,
            regions: self.regions,
            mc: std::mem::take(&mut self.mc),
            codec: None,
            route: None,
            identify: false,
            networks: self.networks.clone(),
        }
    }
}

/// `--size WxH` (8192 at most each way).
fn size_option(args: &mut Cli) -> (usize, usize) {
    let v: String = args.value("--size");
    idn_common::text::parse_size(&v)
        .filter(|&(w, h)| w <= 8192 && h <= 8192)
        .unwrap_or_else(|| args.fail("bad --size"))
}

/// `--fps N/D` or `--fps N`.
fn fps_option(args: &mut Cli) -> (u32, u32) {
    let v: String = args.value("--fps");
    let fps = match v.split_once('/') {
        Some((n, d)) => (n.parse().unwrap_or(0), d.parse().unwrap_or(0)),
        None => (v.parse().unwrap_or(0), 1),
    };
    if fps.0 == 0 || fps.1 == 0 {
        args.fail("bad --fps");
    }
    fps
}

/// `--fourcc SHQ2|SHQ0|SHQ7`.
fn fourcc_option(args: &mut Cli) -> Fourcc {
    match args.value::<String>("--fourcc").as_str() {
        "SHQ2" => Fourcc::Shq2,
        "SHQ0" => Fourcc::Shq0,
        "SHQ7" => Fourcc::Shq7,
        f => args.fail(&format!("unsupported fourcc {f}")),
    }
}

/// `--mc-key-interval SECS`: a number of seconds over 0 (-1 or NaN panicked
/// E).
fn key_interval_option(args: &mut Cli) -> Duration {
    let v: f64 = args.value("--mc-key-interval");
    Duration::try_from_secs_f64(v)
        .ok()
        .filter(|d| !d.is_zero())
        .unwrap_or_else(|| args.fail("--mc-key-interval: seconds, over 0"))
}

/// `--pause START:LEN`, in seconds.
fn pause_option(args: &mut Cli) -> (f64, f64) {
    let v: String = args.value("--pause");
    match v
        .split_once(':')
        .map(|(a, b)| (a.parse::<f64>(), b.parse::<f64>()))
    {
        Some((Ok(a), Ok(b))) if a >= 0.0 && b > 0.0 => (a, b),
        _ => args.fail(&format!("--pause {v}: use START:LEN in seconds, e.g. 5:12")),
    }
}

/// The capabilities announced: PTZ with `--ptz`.
fn ptz_capabilities(ptz: bool) -> Vec<(String, String)> {
    if ptz {
        vec![
            ("ntk_ptz".into(), "true".into()),
            ("ntk_pan_tilt".into(), "true".into()),
            ("ntk_zoom".into(), "true".into()),
        ]
    } else {
        Vec::new()
    }
}

/// `--p216`: a static 16-bit test card (§3.9.5): top half flat stripes Y' = 100 + k/8
/// (16 px each, k = 0..7 repeating), bottom half a luma ramp 16..235.
fn test_card_16((w, h): (usize, usize)) -> Arc<Vec<Plane16>> {
    let mut y = vec![0u16; w * h];
    for (i, v) in y.iter_mut().enumerate() {
        let (x, r) = (i % w, i / w);
        *v = if r < h / 2 {
            ((800 + (x / 16) % 8) as u16) << 5
        } else {
            ((16.0 + 219.0 * x as f64 / (w - 1).max(1) as f64) * 256.0).round() as u16
        };
    }
    let c = Plane16 {
        width: w.div_ceil(2),
        height: h,
        data: vec![128 << 8; w.div_ceil(2) * h],
    };
    Arc::new(vec![
        Plane16 {
            width: w,
            height: h,
            data: y,
        },
        c.clone(),
        c,
    ])
}

/// Whether the secure configuration takes a passphrase, and the site it is enrolled in.
type SecureView = Option<(bool, Option<Arc<idn_open_protocol::trust::Enrollment>>)>;

/// What this sender offers (as library outputs announce it, §E.2.2, §E.10.7).
fn extensions(secure: &SecureView, sender: &Sender) -> String {
    let ext = match secure {
        Some((pass, site)) => idn_open_protocol::ext::announced_with(*pass, site.is_some()),
        None => idn_open_protocol::ext::announced(false),
    };
    if sender.link_on() {
        format!("{ext} {}", idn_open_protocol::link::TOKEN)
    } else {
        ext
    }
}

pub fn main() -> std::io::Result<()> {
    idn_open_protocol::log::set_logger(idn_open_protocol::log::print_logger);
    // Ctrl+C / service stop: send mDNS goodbyes and departure notices first (§5.1.2).
    idn_open_protocol::shutdown::install();
    let mut o = parse_args();
    let host = HostInfo::local(None)?;
    let full = idn_open_protocol::discovery::full_name(&host.host, &o.name);
    let color = o.color();
    let precise = o.p216.then(|| test_card_16(o.size));
    o.secure_args.sends = true;
    let secure_cfg = o.secure_args.config_with(
        &o.args,
        o.server.as_deref(),
        &full,
        idn_open_protocol::trust::DeviceRole::Output,
    );
    let (host, full) = o.on_node_machine(secure_cfg.as_ref(), host, full)?;
    let host_addr = host.addr;
    if o.site {
        o.apply_site(secure_cfg.as_ref());
    }
    let secure_view: SecureView = secure_cfg
        .as_ref()
        .map(|c| (c.passphrase_key().is_some(), c.site.clone()));
    if o.multicast {
        let media = (!host.all_interfaces).then_some(host.addr);
        o.mc.interface = o.mc.outgoing(media);
    }
    let sender = Sender::start(o.port, o.sender_config(&full, color, secure_cfg))?;
    let ext = format!(
        "{} {}",
        extensions(&secure_view, &sender),
        idn_open_protocol::ext::run_token()
    );
    // Listed in the IDN Node's panel while it runs.
    let _node_reg = secure_view
        .as_ref()
        .and_then(|(_, site)| site.as_ref())
        .and_then(|e| e.node_register("output", &full, Some(sender.port())));
    let published = Published {
        name: full.clone(),
        port: sender.port(),
        groups: o.groups.clone(),
        routing: false,
        idn_ext: Some(ext),
    };
    idn_common::tool_line!(
        "sending \"{full}\" on TCP port {} ({}x{} {:?} Q{} {}/{})",
        sender.port(),
        o.size.0,
        o.size.1,
        o.fourcc,
        o.quality,
        o.fps.0,
        o.fps.1
    );
    let _announced = announce(&o, host, &published)?;
    let source_url = format!("{}:{}", host_addr, sender.port());
    let status = Status::new(advertise_source(
        &o,
        &full,
        &source_url,
        &sender,
        &published,
    )?);
    let report_status = |frames: u64| status.report(&sender, frames);
    report_status(0);
    if let Some(path) = &o.hx_file {
        return send_hx(
            &sender,
            Hx {
                path,
                hevc: o.hevc || path.ends_with(".hevc") || path.ends_with(".h265"),
                aac: o.aac_file.as_deref(),
                size: o.size,
                fps: o.fps,
                secs: o.secs,
                pause: o.pause,
            },
            &report_status,
        );
    }
    send_frames(
        &sender,
        Pattern {
            fourcc: o.fourcc,
            size: o.size,
            fps: o.fps,
            pace: o.pace,
            secs: o.secs,
            pause: o.pause,
            still: o.still,
            p216: o.p216,
            interlaced: o.interlaced,
            separate_audio: o.separate_audio,
            precise,
        },
        &report_status,
    )
}

/// The source announced, for the run (what it returns keeps the announcements up): the
/// listing port (§5.2), mDNS and the Discovery Server.
fn announce(
    o: &Opts,
    host: HostInfo,
    published: &Published,
) -> std::io::Result<impl Sized + use<>> {
    // A source using a Discovery Server is not also announced on mDNS, or DS-configured
    // finders (which still browse mDNS) list it twice.
    let mdns = o.mdns.unwrap_or(o.server.is_none());
    // The listing port (§5.2) is served either way: NDI tools configured with this
    // host's address use it instead of mDNS.
    let listing = (!mdns && !o.no_listing).then(|| {
        idn_open_protocol::discovery::responder::Listing::start(
            host.listing_port,
            std::sync::Arc::new(std::sync::Mutex::new(vec![published.clone()])),
        )
    });
    let responder = if mdns {
        Some(Responder::start(
            host,
            vec![published.clone()],
            !o.no_listing,
        )?)
    } else {
        None
    };
    let registration = match &o.server {
        // Re-registered on its own after a Discovery Server restart.
        Some(sv) => Some(idn_open_protocol::discovery::ds::SourceRegistration::start(
            idn_open_protocol::discovery::ds::server_addr(sv)?,
            published,
        )),
        None => None,
    };
    // (Ended in the order they were made the other way round.)
    Ok((registration, responder, listing))
}

/// With `--ds-advertise`: the source also advertised through the receiver protocol, with
/// the monitor properties (§8.3.7) and IDN's monitoring properties (§E.5.1), as library
/// outputs report them.
fn advertise_source(
    o: &Opts,
    full: &str,
    source_url: &str,
    sender: &Sender,
    published: &Published,
) -> std::io::Result<Option<idn_open_protocol::discovery::ds::Advertiser>> {
    let (Some(sv), true) = (&o.server, o.ds_advertise) else {
        return Ok(None);
    };
    let a = idn_open_protocol::discovery::ds::Advertiser::source(
        idn_open_protocol::discovery::ds::server_addr(sv)?,
        full,
        sender.port(),
        &published.groups,
        idn_open_protocol::discovery::ds::IDN_SOURCE_PROPERTIES,
    );
    a.set(
        "x-idn-extensions",
        published.idn_ext.as_deref().unwrap_or_default(),
    );
    a.set("sdk-version", idn_open_protocol::control::SDK_VERSION);
    a.set("source-name", full);
    a.set("source-url", source_url);
    a.set("video-present", "true");
    a.set(
        "video-codec",
        if o.hx_file.is_some() {
            if o.hevc { "hevc" } else { "h264" }
        } else {
            match o.fourcc {
                Fourcc::Shq0 => "shq0",
                Fourcc::Shq7 => "shq7",
                _ => "shq2",
            }
        },
    );
    a.set("video-resolution", format!("{}x{}", o.size.0, o.size.1));
    a.set("video-frame-rate", format!("{}/{}", o.fps.0, o.fps.1));
    a.set(
        "video-frame-type",
        if o.interlaced {
            "interlaced"
        } else {
            "progressive"
        },
    );
    a.set("video-has-alpha", o.fourcc == Fourcc::Shq7);
    a.set("audio-present", "true");
    idn_common::tool_line!(
        "advertised on the discovery server (source id {})",
        a.receiver_id
    );
    Ok(Some(a))
}

/// Live status for monitors (`--ds-advertise`), about once a second.
struct Status {
    adv: Option<idn_open_protocol::discovery::ds::Advertiser>,
    /// When it was last reported, and the frames sent by then.
    at: std::cell::Cell<(Instant, u64)>,
}

impl Status {
    fn new(adv: Option<idn_open_protocol::discovery::ds::Advertiser>) -> Status {
        Status {
            adv,
            at: std::cell::Cell::new((Instant::now(), 0u64)),
        }
    }

    /// The status with `frames` sent so far.
    fn report(&self, sender: &Sender, frames: u64) {
        let Some(a) = &self.adv else { return };
        let st = sender.status();
        let (t, f0) = self.at.get();
        let fps = (frames - f0) as f64 / t.elapsed().as_secs_f64().max(0.001);
        self.at.set((Instant::now(), frames));
        a.set("connected-receivers", st.receivers);
        a.set(
            "connection-state",
            if st.receivers > 0 {
                "connected"
            } else {
                "disconnected"
            },
        );
        a.set("tally-on-program", st.on_program);
        a.set("tally-on-preview", st.on_preview);
        for (k, v) in [
            ("video-frames-sent", st.sent.0),
            ("video-bytes-sent", st.sent.1),
            ("audio-frames-sent", st.sent.2),
            ("audio-bytes-sent", st.sent.3),
        ] {
            a.set(k, v);
        }
        a.set("metadata-frames-sent", 0);
        a.set("metadata-bytes-sent", 0);
        a.set("x-idn-fps", format!("{fps:.2}"));
        a.set("x-idn-receivers-encrypted", st.encrypted);
        a.set("x-idn-frames-skipped", st.skipped);
    }
}

/// What `--hx` sends: a looped H.264/HEVC elementary stream (and an ADTS AAC file) as
/// NDI|HX (chapter 7). `size` and `fps` must describe the stream: they are not parsed
/// from it.
struct Hx<'a> {
    path: &'a str,
    hevc: bool,
    aac: Option<&'a str>,
    size: (usize, usize),
    fps: (u32, u32),
    secs: u64,
    pause: Option<(f64, f64)>,
}

/// Frame `n`'s timecode at `fps`, exact (a rounded per-frame step drifted from the audio
/// sample clock).
fn timecode_of(fps: (u32, u32), n: u64) -> i64 {
    (n as u128 * 10_000_000 * fps.1 as u128 / fps.0 as u128) as i64
}

/// Sends `--hx`'s stream for its `secs`, looped; then the planned departure.
fn send_hx(sender: &Sender, hx: Hx, report_status: &dyn Fn(u64)) -> std::io::Result<()> {
    let bytes = std::fs::read(hx.path)?;
    let aus = access_units(&bytes, hx.hevc);
    if aus.is_empty() || !aus[0].keyframe {
        return Err(std::io::Error::other("stream must start with a keyframe"));
    }
    let aac_bytes = match hx.aac {
        Some(p) => std::fs::read(p)?,
        None => Vec::new(),
    };
    let aac = AacTrack::parse(hx.aac.is_some(), &aac_bytes)?;
    idn_common::tool_line!(
        "HX {} {} access units ({} keyframes), {} AAC frames",
        if hx.hevc { "HEVC" } else { "H.264" },
        aus.len(),
        aus.iter().filter(|a| a.keyframe).count(),
        aac.frames.len()
    );
    let mut out = HxOut {
        sender,
        size: hx.size,
        fps: hx.fps,
        hevc: hx.hevc,
        params: Vec::new(),
        audio_sent: 0,
    };
    let fps = hx.fps;
    let frame_dur = Duration::from_secs_f64(fps.1 as f64 / fps.0 as f64);
    let start = Instant::now();
    let mut n = 0u64;
    // Access units skipped to resume on a keyframe after a pause.
    let mut skip = 0usize;
    let mut paused = false;
    while start.elapsed() < Duration::from_secs(hx.secs) {
        let due = start + Duration::from_nanos(frame_dur.as_nanos() as u64 * n);
        if let Some(d) = due.checked_duration_since(Instant::now()) {
            std::thread::sleep(d);
        }
        let t = start.elapsed().as_secs_f64();
        if hx.pause.is_some_and(|(at, len)| t >= at && t < at + len) {
            n += 1;
            paused = true;
            continue;
        }
        if std::mem::take(&mut paused) {
            // A P frame after the gap can't be decoded, and this loop answers no keyframe
            // requests: resume on the next keyframe.
            let i = (n as usize + skip) % aus.len();
            let ahead = (0..aus.len())
                .find(|d| aus[(i + d) % aus.len()].keyframe)
                .unwrap_or(0);
            skip = (skip + ahead) % aus.len();
        }
        // On the clock every output stamps with: site time while usable (§C.3).
        let ts = idn_open_protocol::api::timestamp_now();
        out.video(&aus[(n as usize + skip) % aus.len()], n, ts, aac.rate);
        out.audio(&aac, n, ts);
        for (who, m, _) in std::mem::take(&mut *sender.metadata.lock_ok()) {
            idn_common::tool_line!("<- metadata from {who}: {m}");
        }
        n += 1;
        if n.is_multiple_of((fps.0 as u64 / fps.1 as u64).max(1)) {
            report_status(n);
        }
    }
    // Planned departure, as the SpeedHQ path (§E.4).
    sender.depart(idn_open_protocol::ext::Departure::Shutdown);
    std::thread::sleep(Duration::from_millis(100));
    Ok(())
}

/// An ADTS AAC file's frames (none without `--aac`), with its AudioSpecificConfig, its
/// channels and its rate.
struct AacTrack<'a> {
    asc: [u8; 2],
    frames: Vec<&'a [u8]>,
    chans: u32,
    rate: u32,
}

impl<'a> AacTrack<'a> {
    /// The frames of `bytes`, the file's contents (`given`: an AAC file was named).
    fn parse(given: bool, bytes: &'a [u8]) -> std::io::Result<AacTrack<'a>> {
        let (asc, frames) = if given {
            adts_frames(bytes).ok_or_else(|| std::io::Error::other("bad ADTS file"))?
        } else {
            ([0, 0], Vec::new())
        };
        let chans = ((asc[1] >> 3) & 0xf) as u32;
        let rate_idx = ((asc[0] & 7) << 1) | (asc[1] >> 7);
        let rate = [
            96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
        ]
        .get(rate_idx as usize)
        .copied()
        .unwrap_or(48000);
        Ok(AacTrack {
            asc,
            frames,
            chans,
            rate,
        })
    }
}

/// The HX messages going out: the stream's format, the parameter sets seen most recently
/// (attached to every keyframe as extra data) and the AAC frames sent so far.
struct HxOut<'s> {
    sender: &'s Sender,
    size: (usize, usize),
    fps: (u32, u32),
    hevc: bool,
    params: Vec<u8>,
    audio_sent: u64,
}

impl HxOut<'_> {
    /// A message's frame: an HX video or audio packet, sent at `timestamp`.
    fn frame(
        &self,
        timestamp: i64,
        hx_video: Option<([u8; 4], bool, Vec<u8>)>,
        hx_audio: Option<(Vec<u8>, u32, u32)>,
        sample_rate: u32,
        timecode: i64,
    ) -> MediaFrame {
        MediaFrame {
            captions: Vec::new(),
            fourcc: Fourcc::Shq2,
            width: self.size.0,
            height: self.size.1,
            planes: Default::default(),
            frame_rate: self.fps,
            audio: Vec::new(),
            sample_rate,
            timecode,
            timestamp,
            metadata: None,
            interlaced: false,
            hx_video,
            hx_audio,
            precise: None,
            content_id: None,
            ..Default::default()
        }
    }

    /// Access unit `au` as video frame `n` (`rate`: the sound's, as every frame says it).
    fn video(&mut self, au: &AccessUnit, n: u64, ts: i64, rate: u32) {
        if !au.params.is_empty() {
            self.params = au.params.clone();
        }
        let fourcc = if self.hevc { FOURCC_HEVC } else { FOURCC_H264 };
        let tc = timecode_of(self.fps, n);
        // Keyframes carry the parameter sets in-band AND as extra data: NDI Studio
        // Monitor shows black video with them only in extra (§7.1.1).
        let data = if au.keyframe {
            idn_open_protocol::hx::with_parameter_sets(&au.data, &self.params, self.hevc)
        } else {
            au.data.clone()
        };
        let pkt = CompressedPacket {
            fourcc,
            pts: tc,
            dts: tc,
            counter: n,
            flags: if au.keyframe { FLAG_KEYFRAME } else { 0 },
            data: &data,
            extra: if au.keyframe { &self.params } else { &[] },
        };
        self.sender.send(self.frame(
            ts,
            Some((fourcc, au.keyframe, pkt.encode())),
            None,
            rate,
            tc,
        ));
    }

    /// The AAC frames (1024 samples each) up to video frame `n`'s end time.
    fn audio(&mut self, aac: &AacTrack, n: u64, ts: i64) {
        let rate = aac.rate;
        let want = (n + 1) * rate as u64 * self.fps.1 as u64 / self.fps.0 as u64;
        while !aac.frames.is_empty() && self.audio_sent * 1024 < want {
            let f = aac.frames[(self.audio_sent as usize) % aac.frames.len()];
            // Each AAC frame's own start time on the same timeline as the video: 1024
            // samples later than the one before (not the video frame's timecode).
            let atc = (self.audio_sent * 1024 * 10_000_000 / rate as u64) as i64;
            let ap = CompressedPacket {
                fourcc: FOURCC_AAC,
                pts: atc,
                dts: atc,
                counter: self.audio_sent,
                flags: 1,
                data: f,
                extra: &aac.asc,
            };
            self.sender
                .send(self.frame(ts, None, Some((ap.encode(), 1024, aac.chans)), rate, atc));
            self.audio_sent += 1;
        }
    }
}

/// What the frames carry: the test pattern's format and timing, and the options that
/// change what is sent.
struct Pattern {
    fourcc: Fourcc,
    size: (usize, usize),
    fps: (u32, u32),
    pace: Option<f64>,
    secs: u64,
    pause: Option<(f64, f64)>,
    still: bool,
    p216: bool,
    interlaced: bool,
    separate_audio: bool,
    precise: Option<Arc<Vec<Plane16>>>,
}

/// The frames sent for `secs` (the pattern and a 1 kHz tone, paced), the receivers'
/// status shown as it goes; then the planned departure.
fn send_frames(sender: &Sender, p: Pattern, report_status: &dyn Fn(u64)) -> std::io::Result<()> {
    let Pattern {
        fourcc,
        size,
        fps,
        pace,
        secs,
        pause,
        still,
        p216,
        interlaced,
        separate_audio,
        precise,
    } = p;
    // --pace: send at this real rate while labelling frames with --fps.
    let frame_dur = match pace {
        Some(p) if p > 0.0 => {
            Duration::try_from_secs_f64(1.0 / p).unwrap_or(Duration::from_secs(3600))
        }
        _ => Duration::from_secs_f64(fps.1 as f64 / fps.0 as f64),
    };
    // Frame n's timecode, exact.
    let tc_of = |n: u64| (n as u128 * 10_000_000 * fps.1 as u128 / fps.0 as u128) as i64;
    let rate = 48_000u32;
    let start = Instant::now();
    let mut n = 0u64;
    let mut phase = 0f64;
    // The pictures sent last (the pattern's buffers are filled again once the sender
    // has let go of one).
    let mut kept: Vec<Arc<Vec<Plane>>> = Vec::new();
    // The 16-bit card in 8 bits: made once, if a receiver takes no more.
    let eight = precise.clone().map(Planes8::from_sixteen);
    while start.elapsed() < Duration::from_secs(secs) {
        let due = start + Duration::from_nanos(frame_dur.as_nanos() as u64 * n);
        if let Some(d) = due.checked_duration_since(Instant::now()) {
            std::thread::sleep(d);
        }
        let t = start.elapsed().as_secs_f64();
        if pause.is_some_and(|(at, len)| t >= at && t < at + len) {
            n += 1;
            continue;
        }
        let samples = ((n + 1) * rate as u64 * fps.1 as u64 / fps.0 as u64
            - n * rate as u64 * fps.1 as u64 / fps.0 as u64) as usize;
        let tone: Vec<f32> = (0..samples)
            .map(|i| {
                (0.25
                    * (phase + i as f64 * 2.0 * std::f64::consts::PI * 1000.0 / rate as f64).sin())
                    as f32
            })
            .collect();
        phase = (phase + samples as f64 * 2.0 * std::f64::consts::PI * 1000.0 / rate as f64)
            % (2.0 * std::f64::consts::PI);
        // As every output stamps (`Output::send_audio`, spec/extensions/idn-clock.md §C.3):
        // site time while this machine's site clock is usable, marked so with its
        // grandmaster (receivers on it play the sound by time), else the system's clock
        // and no mark.
        let ts = idn_open_protocol::api::timestamp_now();
        let clock = idn_open_protocol::node::clock::with_grandmaster(
            idn_open_protocol::ext::clock_metadata,
        );
        sender.send(MediaFrame {
            captions: Vec::new(),
            // --static: a frozen picture, re-sent every frame like a slide on screen.
            fourcc,
            width: size.0,
            height: size.1,
            frame_rate: fps,
            planes: if let Some(p) = &eight {
                p.clone()
            } else {
                // An earlier frame's planes the sender has let go of, filled again.
                let reuse = kept
                    .iter()
                    .position(|a| Arc::strong_count(a) == 1)
                    .and_then(|i| Arc::try_unwrap(kept.swap_remove(i)).ok());
                let planes = Arc::new(picture(
                    fourcc,
                    size.0,
                    size.1,
                    if still { 0 } else { n },
                    interlaced,
                    reuse,
                ));
                kept.push(planes.clone());
                if kept.len() > 6 {
                    kept.remove(0);
                }
                planes.into()
            },
            // --separate-audio: the sound goes as its own message (the API's
            // send_audio), not with the picture.
            audio: if separate_audio {
                Vec::new()
            } else {
                idn_open_protocol::api::Samples::share(vec![
                    tone.clone(),
                    tone.iter().map(|x| -x).collect(),
                ])
            },
            sample_rate: rate,
            timecode: tc_of(n),
            timestamp: ts,
            // (The picture's too, as `Output`'s pictures: §C.3.)
            metadata: clock.clone(),
            interlaced,
            hx_video: None,
            hx_audio: None,
            precise: precise.clone(),
            content_id: (still || p216).then_some(0),
            ..Default::default()
        });
        if separate_audio {
            sender.send(MediaFrame {
                captions: Vec::new(),
                fourcc,
                width: 0,
                height: 0,
                planes: Default::default(),
                frame_rate: fps,
                audio: idn_open_protocol::api::Samples::share(vec![
                    tone.clone(),
                    tone.iter().map(|x| -x).collect(),
                ]),
                sample_rate: rate,
                timecode: tc_of(n),
                timestamp: ts,
                metadata: clock,
                interlaced: false,
                hx_video: None,
                hx_audio: None,
                precise: None,
                content_id: None,
                ..Default::default()
            });
        }
        for (who, m, _) in std::mem::take(&mut *sender.metadata.lock_ok()) {
            idn_common::tool_line!("<- metadata from {who}: {m}");
        }
        n += 1;
        if n.is_multiple_of((fps.0 as u64 / fps.1 as u64).max(1)) {
            idn_common::err_part!("\r{n} frames, {} receiver(s)   ", sender.receivers());
            report_status(n);
            // Every 5 s: each receiver's encode quality and skips (adapt/1 timing).
            if n.is_multiple_of(5 * (fps.0 as u64 / fps.1 as u64).max(1)) {
                let st = sender.status();
                if !st.per_receiver.is_empty() {
                    // (`encodes`: SpeedHQ pictures encoded since the start, as receivers
                    // are told in `x-idn-shq-encodes`.)
                    idn_common::tool_line!(
                        "\nt={:.0}s tally{}{} encodes {} receivers: {}; sound by {} thread(s), turns late {}, longest {:.2} ms",
                        start.elapsed().as_secs_f64(),
                        if st.on_program { " program" } else { "" },
                        if st.on_preview {
                            " preview"
                        } else if st.on_program {
                            ""
                        } else {
                            " off"
                        },
                        st.shq_encodes,
                        st.per_receiver
                            .iter()
                            .map(|(name, q, sk, ad)| {
                                format!("{name} Q{q} skipped {sk} audio dropped {ad}")
                            })
                            .collect::<Vec<_>>()
                            .join(", "),
                        st.sound_threads,
                        st.sound_late_turns,
                        st.sound_worst_turn.as_secs_f64() * 1000.0
                    );
                }
            }
        }
    }
    idn_common::err_line!();
    if let Some((changes, members)) = sender.mc_keys() {
        idn_common::tool_line!(
            "encrypted multicast: {changes} key changes, {members} receiver(s) on it at the end"
        );
    }
    // Planned departure: IDN receivers stop their fast-reconnect attempts (§E.4).
    sender.depart(idn_open_protocol::ext::Departure::Shutdown);
    std::thread::sleep(Duration::from_millis(100));
    Ok(())
}
