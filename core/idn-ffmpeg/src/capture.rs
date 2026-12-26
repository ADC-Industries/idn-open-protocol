//! Screens and webcams as IDN sources (roadmap R.19), through FFmpeg's capture devices:
//! on Windows Desktop Duplication (`ddagrab`) and DirectShow, on Linux X11 (`x11grab`)
//! and V4L2; on Wayland desktops through the desktop's screen-share permission and
//! PipeWire ([`crate::wayland`]). Each picture is sent as it is captured (no pacing: the device is the clock);
//! IDN inputs that take compressed video get the GPU's H.264/HEVC where the machine's
//! encoding setting says so, as for any output.

use crate::Ffmpeg;
use crate::ffi::{Demuxer, FileDecoder, Frame, Scaler};
#[cfg(feature = "gpu")]
use crate::gpu_planes::plane_sizes;
#[cfg(all(feature = "gpu", target_os = "linux"))]
use crate::gpu_planes::read_back;
use idn_open_protocol::api::{Output, OutputConfig, Publisher};
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// What to capture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// A screen: `1`, `2`, … (Windows: the monitor, Linux: the X screen `:0`), or an X11
    /// display (`:0`, `:1.0+1920,0`), or `portal`: the desktop's screen share (Wayland;
    /// also chosen by itself in a Wayland session with no X display).
    Screen(String),
    /// A webcam: its name as [`devices`] lists it, or (Linux) its device file.
    Webcam(String),
}

/// How to capture.
#[derive(Debug, Clone)]
pub struct CaptureConfig {
    /// Pictures a second (default 30).
    pub fps: u32,
    /// The size to ask the device for (webcams; a screen's region on X11); `None`: its own.
    pub size: Option<(u32, u32)>,
    /// The mouse pointer drawn in (screens; default on).
    pub pointer: bool,
    /// How the video is encoded for IDN receivers (`Cpu`: SpeedHQ only, as NDI receivers
    /// always get); `None` (the default): the machine's setting in the IDN Node.
    pub encoding: Option<idn_open_protocol::node::video::Encoding>,
    /// What its IDN receivers get when it says (H.264, HEVC, AV1 or SpeedHQ only);
    /// `None` (the default): the machine's setting.
    pub format: Option<idn_open_protocol::node::video::Format>,
    /// The site's receivers may use the keyboard and mouse (R.25). On a Wayland desktop
    /// the screen is then asked for with them (one dialog), and the capture's
    /// [`Capture::take_injector`] drives them; elsewhere the caller's injector does.
    pub control: bool,
    /// For games (R.25 stage 2): every new frame of the screen as it comes (Windows'
    /// duplication repeats none to keep a rate), and the capture's thread at real-time
    /// priority where allowed. Pair with a high `fps` (120–144).
    pub game: bool,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        CaptureConfig {
            fps: 30,
            size: None,
            pointer: true,
            encoding: None,
            format: None,
            control: false,
            game: false,
        }
    }
}

/// FFmpeg's capture input: its format, what to open, its options.
pub(crate) type Input = (&'static str, String, Vec<(&'static str, String)>);

/// FFmpeg's capture input for `src`.
pub(crate) fn capture_input(src: &Source, cfg: &CaptureConfig) -> io::Result<Input> {
    input(src, cfg)
}

/// A display named by its id that isn't connected now.
fn not_connected(which: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        format!("the display {which} isn't connected now (idn capture screens lists them)"),
    )
}

fn input(src: &Source, cfg: &CaptureConfig) -> io::Result<Input> {
    let fps = cfg.fps.clamp(1, 240).to_string();
    let size = cfg.size.map(|(w, h)| format!("{w}x{h}"));
    match src {
        Source::Screen(which) => {
            if cfg!(windows) {
                // Desktop Duplication through a filter graph: the monitor's frames on the
                // GPU, downloaded for us.
                // A display's id (it keeps it when Windows renumbers the monitors): where it
                // is now; else a position.
                let display = crate::screens::resolve(which);
                if let Some(why) = display.as_ref().and_then(|d| d.not_captured()) {
                    return Err(io::Error::new(io::ErrorKind::Unsupported, why));
                }
                let n = if crate::screens::is_id(which) {
                    display
                        .map(|d| d.position - 1)
                        .ok_or_else(|| not_connected(which))?
                } else {
                    which.trim().parse::<u32>().unwrap_or(1).max(1) - 1
                };
                let pointer = if cfg.pointer { 1 } else { 0 };
                // For games, new frames only (not repeated to keep the rate).
                let dup = if cfg.game { ":dup_frames=0" } else { "" };
                Ok((
                    "lavfi",
                    format!(
                        "ddagrab=output_idx={n}:framerate={fps}:draw_mouse={pointer}{dup},hwdownload,format=bgra"
                    ),
                    vec![],
                ))
            } else {
                // X11: a display (`:0`, with `+X,Y` for a part), the session's for "1".
                let by_id = if crate::screens::is_id(which) {
                    Some(crate::screens::resolve(which).ok_or_else(|| not_connected(which))?)
                } else {
                    None
                };
                let display = if which.starts_with(':') {
                    which.clone()
                } else {
                    std::env::var("DISPLAY")
                        .ok()
                        .filter(|d| !d.is_empty())
                        .ok_or_else(|| io::Error::other("no X display here (DISPLAY is unset)"))?
                };
                let mut opts = vec![
                    ("framerate", fps),
                    ("draw_mouse", if cfg.pointer { "1" } else { "0" }.into()),
                ];
                // Screen N of several: that monitor alone, as xrandr lists them (1 the
                // primary), as on Windows; remote control places the pointer on the same
                // one. One monitor, a display named, or no xrandr: the whole display.
                // A monitor the display doesn't have is refused, not the whole display
                // shown instead.
                let monitors = idn_common::screens::x11_monitors();
                let asked = which.trim().parse::<usize>().ok();
                if let Some(n) = asked
                    && !monitors.is_empty()
                    && n > monitors.len()
                {
                    return Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        format!(
                            "screen {n}: this display has {} monitor{}",
                            monitors.len(),
                            if monitors.len() == 1 { "" } else { "s" }
                        ),
                    ));
                }
                let picked = match &by_id {
                    // A display by its id: its place now (also when it's the only one).
                    Some(d) => (monitors.len() > 1).then(|| idn_common::screens::Monitor {
                        x: d.x,
                        y: d.y,
                        width: d.width,
                        height: d.height,
                        name: d.connector.clone(),
                        primary: d.primary,
                    }),
                    None => asked
                        .filter(|_| monitors.len() > 1)
                        .and_then(|n| monitors.get(n.max(1) - 1).cloned()),
                };
                let display = match picked {
                    Some(m) => {
                        opts.push(("video_size", format!("{}x{}", m.width, m.height)));
                        format!("{display}+{},{}", m.x.max(0), m.y.max(0))
                    }
                    None => {
                        if let Some(s) = size {
                            opts.push(("video_size", s));
                        }
                        display
                    }
                };
                Ok(("x11grab", display, opts))
            }
        }
        Source::Webcam(name) => {
            let mut opts = vec![("framerate", fps)];
            if let Some(s) = size {
                opts.push(("video_size", s));
            }
            if cfg!(windows) {
                opts.push(("rtbufsize", "64M".into()));
                Ok(("dshow", format!("video={name}"), opts))
            } else {
                // A device file, or a name from the list.
                let path = if name.starts_with('/') {
                    name.clone()
                } else {
                    let want = name.to_lowercase();
                    devices()?
                        .webcams
                        .into_iter()
                        .find(|(dev, desc)| {
                            desc.to_lowercase().contains(&want) || dev.to_lowercase() == want
                        })
                        .map(|(dev, _)| dev)
                        .ok_or_else(|| {
                            io::Error::other(format!(
                                "no webcam called {name:?} (idn capture devices lists them)"
                            ))
                        })?
                };
                Ok(("v4l2", path, opts))
            }
        }
    }
}

/// What can be captured here.
#[derive(Debug, Clone, Default)]
pub struct Devices {
    /// Webcams: (the name to give, a description).
    pub webcams: Vec<(String, String)>,
    /// Screens: (`1`, `2`, … or a display, a description).
    pub screens: Vec<(String, String)>,
}

/// The webcams and screens FFmpeg finds here.
pub fn devices() -> io::Result<Devices> {
    let mut d = Devices::default();
    if cfg!(windows) {
        for (name, desc, video) in crate::ffi::list_devices("dshow")? {
            if video {
                // DirectShow opens by the friendly name.
                d.webcams.push((
                    desc.clone(),
                    if desc == name { String::new() } else { name },
                ));
            }
        }
        d.screens
            .push(("1".into(), "the main monitor (2, 3, …: the others)".into()));
    } else {
        // V4L2's list, or the devices' own names where FFmpeg lists none.
        let listed = crate::ffi::list_devices("v4l2").unwrap_or_default();
        if listed.is_empty() {
            for e in std::fs::read_dir("/sys/class/video4linux")
                .into_iter()
                .flatten()
                .flatten()
            {
                let n = e.file_name().to_string_lossy().into_owned();
                let desc = std::fs::read_to_string(e.path().join("name"))
                    .unwrap_or_default()
                    .trim()
                    .to_owned();
                d.webcams.push((format!("/dev/{n}"), desc));
            }
        } else {
            d.webcams.extend(
                listed
                    .into_iter()
                    .filter(|x| x.2)
                    .map(|(n, desc, _)| (n, desc)),
            );
        }
        if let Ok(display) = std::env::var("DISPLAY")
            && !display.is_empty()
        {
            d.screens
                .push(("1".into(), format!("the X display {display}")));
        }
        #[cfg(target_os = "linux")]
        if crate::wayland::is_wayland() {
            d.screens.push((
                "portal".into(),
                "the desktop's screen share (Wayland: it asks which screen once)".into(),
            ));
        }
    }
    Ok(d)
}

/// The GPU's codecs for IDN inputs that take them, as this source's setting (else the
/// machine's) says; none for `cpu` (SpeedHQ only).
fn machine_codecs(
    out: &mut OutputConfig,
    ff: Arc<Ffmpeg>,
    own: Option<idn_open_protocol::node::video::Encoding>,
    format: Option<idn_open_protocol::node::video::Format>,
) {
    if out.codec.is_none() {
        out.codec = crate::output_codec(&ff, own, format);
    }
}

/// The longest a picture is taken to have waited between its capture and its arrival
/// here: a timestamp further back, or ahead, is on some other clock.
const MAX_AGE_NS: i64 = 500_000_000;

/// How long before `now` (ns) a picture timestamped `pts` (ns, on the clock `now` is
/// read from) was captured, when that is a plausible age: 0 to 500 ms.
pub(crate) fn plausible_age(pts: i64, now: i64) -> Option<i64> {
    let age = now.checked_sub(pts)?;
    (0..=MAX_AGE_NS).contains(&age).then_some(age)
}

/// The clock a capture device's timestamps were found on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PtsClock {
    /// This machine's monotonic clock ([`idn_open_protocol::ptp::mono_ns`]): V4L2's kernel
    /// timestamps (CLOCK_MONOTONIC, as FFmpeg passes them on by default), FFmpeg's own
    /// relative clock where a device stamps with it.
    Monotonic,
    /// The system's clock (ns since 1970): FFmpeg's wall clock, where a device stamps
    /// with it (x11grab, as FFmpeg's versions do).
    Wall,
}

/// The moment of capture (monotonic ns) of a device's picture whose timestamp is
/// `pts_ns` (ns, on a clock FFmpeg doesn't name), its packet having come at `arrived`
/// (monotonic ns, before decoding) while the system's clock said `wall` (ns since 1970):
/// the timestamp's age on whichever of the two clocks it is a plausible age on
/// ([`plausible_age`]), taken back from the arrival; else the arrival itself (a device
/// counting from its own start, DirectShow's graph clock, no timestamp at all). With the
/// clock it was found on.
pub(crate) fn capture_moment(
    pts_ns: Option<i64>,
    arrived: i64,
    wall: i64,
) -> (i64, Option<PtsClock>) {
    if let Some(pts) = pts_ns {
        if let Some(age) = plausible_age(pts, arrived) {
            return (arrived - age, Some(PtsClock::Monotonic));
        }
        if let Some(age) = plausible_age(pts, wall) {
            return (arrived - age, Some(PtsClock::Wall));
        }
    }
    (arrived, None)
}

/// A timestamp of `pts` stream ticks of `time_base` (seconds a tick) in ns, if it fits.
fn pts_ns(pts: i64, time_base: (i32, i32)) -> Option<i64> {
    let (num, den) = time_base;
    if num <= 0 || den <= 0 {
        return None;
    }
    i64::try_from(pts as i128 * num as i128 * 1_000_000_000 / den as i128).ok()
}

/// The system's clock now, ns since 1970.
fn wall_ns() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as i64)
}

/// A device capture's frame timestamps: the moment each picture was captured
/// ([`capture_moment`]), never before the previous picture's. Says in the log which
/// clock the device's timestamps were found on, the first time each way is taken.
#[derive(Default)]
struct DeviceStamps {
    last: i64,
    /// The ways taken so far (monotonic, wall clock, arrival), not to say again.
    said: [bool; 3],
}

impl DeviceStamps {
    /// The timestamp of a picture timestamped `pts_ns` that came at (`arrived`, `wall`).
    fn stamp(&mut self, pts_ns: Option<i64>, arrived: i64, wall: i64) -> i64 {
        let (moment, clock) = capture_moment(pts_ns, arrived, wall);
        let (i, how) = match clock {
            Some(PtsClock::Monotonic) => (0, "on the monotonic clock: stamped when captured"),
            Some(PtsClock::Wall) => (1, "on the system's clock: stamped when captured"),
            None => (
                2,
                "on no clock known here: stamped when the picture came, before decoding",
            ),
        };
        if !self.said[i] {
            self.said[i] = true;
            idn_open_protocol::log::log(&format!("capture: the device's timestamps {how}"));
        }
        let t = idn_open_protocol::api::timestamp_at(moment).max(self.last);
        self.last = t;
        t
    }
}

/// A running capture; stops when dropped.
pub struct Capture {
    out: Arc<Output>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<io::Result<()>>>,
    #[cfg(target_os = "linux")]
    share: Option<crate::wayland::ScreenStream>,
    /// Or read straight from the compositor (no portal).
    #[cfg(target_os = "linux")]
    direct: Option<crate::wayland::DirectStream>,
    /// Wayland with control: the portal's keyboard and mouse, until taken.
    #[cfg(target_os = "linux")]
    portal: Option<crate::wayland::PortalInput>,
    /// The shared screen's place and size in the desktop, as the screen share said (a
    /// Wayland desktop without a remote-control portal: uinput's pointer lands there).
    #[cfg(target_os = "linux")]
    shared_area: Option<(i32, i32, u32, u32)>,
    sent: Arc<AtomicU64>,
    /// What was opened: the device, its picture size.
    pub what: String,
    /// Why its thread ended, once it has.
    over: Option<String>,
    /// When the device last gave something ([`mark`]); `None` for a screen share, which
    /// gives nothing while the screen is still.
    heard: Option<Arc<AtomicU64>>,
}

/// A device that gives nothing for this long has stopped.
const DEVICE_QUIET: Duration = Duration::from_secs(10);

/// Milliseconds on this machine's own clock, for [`Capture::heard`].
fn mark() -> u64 {
    idn_open_protocol::ptp::mono_ns() as u64 / 1_000_000
}

/// Why a capture whose device last gave something at `heard` ([`mark`]) has ended at `now`:
/// a driver that hangs holds the read, and its thread never says so.
fn quiet_for(heard: u64, now: u64) -> Option<String> {
    let quiet = Duration::from_millis(now.saturating_sub(heard));
    let secs = DEVICE_QUIET.as_secs();
    (quiet > DEVICE_QUIET).then(|| format!("no pictures for {secs} s"))
}

/// Why the capture's `thread` ended, once it has: kept in `over`, so it is said however
/// often it is asked.
fn thread_ended(
    thread: &mut Option<std::thread::JoinHandle<io::Result<()>>>,
    over: &mut Option<String>,
) -> Option<String> {
    if let Some(t) = thread.take_if(|t| t.is_finished()) {
        *over = Some(match t.join() {
            Ok(Ok(())) => "stopped".into(),
            Ok(Err(e)) => e.to_string(),
            Err(_) => "the capture thread failed".into(),
        });
    }
    over.clone()
}

impl Capture {
    /// Opens `src` and starts sending it as an output of `publisher` (`out`'s name etc.).
    pub fn start(
        publisher: &Publisher,
        mut out: OutputConfig,
        src: &Source,
        cfg: CaptureConfig,
        ff: Arc<Ffmpeg>,
    ) -> io::Result<Capture> {
        // A Wayland desktop: its screen share (the portal), whichever screen is named. Its
        // X display, when it has one, is XWayland's, which shows only X programs' windows
        // (black on COSMIC, GNOME and KDE): only an X display named (`:0`) goes to X11.
        #[cfg(target_os = "linux")]
        if let Source::Screen(which) = src
            && (which == "portal" || (!which.starts_with(':') && crate::wayland::is_wayland()))
        {
            return Capture::start_share(publisher, out, cfg, ff, which);
        }
        let (format, url, opts) = input(src, &cfg)?;
        let o: Vec<(&str, &str)> = opts.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let mut demux = Demuxer::open_device(format, &url, &o)?;
        let v = demux
            .streams
            .iter()
            .position(|s| s.video)
            .ok_or_else(|| io::Error::other(format!("{url}: no video")))?;
        let (w, h) = (demux.streams[v].width, demux.streams[v].height);
        let what = format!("{format} {url}: {w}x{h} at {} fps", cfg.fps);
        let mut dec = FileDecoder::open_live(&demux.streams[v])?;
        // (Packets name FFmpeg's stream number, not the place in `streams`.)
        let v_idx = demux.streams[v].index;
        let time_base = demux.streams[v].time_base;
        machine_codecs(&mut out, ff, cfg.encoding, cfg.format);
        out.frame_rate = (cfg.fps.max(1), 1);
        let output = Arc::new(Output::new(publisher, out)?);
        let stop = Arc::new(AtomicBool::new(false));
        let sent = Arc::new(AtomicU64::new(0));
        let heard = Arc::new(AtomicU64::new(mark()));
        let thread = {
            let (output, stop, sent) = (output.clone(), stop.clone(), sent.clone());
            let heard = heard.clone();
            let game = cfg.game;
            // A screen's pictures are opaque whatever their format says (Windows: BGRA).
            let screen = matches!(src, Source::Screen(_));
            std::thread::Builder::new()
                .name("idn-capture".into())
                .spawn(move || -> io::Result<()> {
                    // For games: nothing on this machine holds the next frame up.
                    if game && !idn_common::rt::audio_this_thread() {
                        idn_open_protocol::log::log(
                            "capture: no real-time priority here (an rtprio limit or RealtimeKit)",
                        );
                    }
                    let (mut scaler, mut scaled): (Option<Scaler>, Option<Frame>) = (None, None);
                    #[cfg(feature = "gpu")]
                    let mut gpu = OnGpu::open(&output);
                    let mut last_ok = Instant::now();
                    let mut stamps = DeviceStamps::default();
                    while !stop.load(Ordering::Relaxed) {
                        let Some(p) = demux.read()? else {
                            return Err(io::Error::other("the device stopped"));
                        };
                        heard.store(mark(), Ordering::Relaxed);
                        if p.stream != v_idx {
                            continue;
                        }
                        // When the picture came, before it is decoded and converted: its
                        // stamp is the moment it was captured (its timestamp's age on
                        // the device's clock), else this (it was the moment it was sent).
                        let (arrived, wall) = (idn_open_protocol::ptp::mono_ns(), wall_ns());
                        dec.send_or_skip(&p)?;
                        while let Some((frame, ts)) = dec.receive_or_skip()? {
                            let pts = ts.or(p.pts).and_then(|t| pts_ns(t, time_base));
                            let taken = Some(stamps.stamp(pts, arrived, wall));
                            // A screen's RGB made planar on the GPU while what takes its
                            // pictures takes them there (§E.27).
                            #[cfg(feature = "gpu")]
                            if let Some(g) = gpu.as_mut()
                                && let Some((data, stride, bgr)) =
                                    frame.packed_rgb().filter(|_| screen || !frame.has_alpha())
                            {
                                let (w, h) = frame.size();
                                let cpu = || {
                                    if screen {
                                        crate::player::screen_to_planar(
                                            frame,
                                            &mut scaler,
                                            &mut scaled,
                                        )
                                    } else {
                                        crate::player::to_planar(
                                            frame,
                                            &mut scaler,
                                            &mut scaled,
                                            None,
                                        )
                                    }
                                };
                                match g.send(&output, data, w, h, stride, bgr, taken, cpu) {
                                    Ok(true) => {
                                        sent.fetch_add(1, Ordering::Relaxed);
                                        last_ok = Instant::now();
                                        continue;
                                    }
                                    Ok(false) => {}
                                    Err(e) => {
                                        idn_open_protocol::log::log(&format!(
                                            "capture: pictures made planar on the CPU from now ({e})"
                                        ));
                                        output.use_gpu(None);
                                        gpu = None;
                                    }
                                }
                            }
                            // Nothing takes it: not converted. (For games each frame comes
                            // once, so the last one before a still screen is always made.)
                            let (w, h) = frame.size();
                            if !game && output.picture_rests(w, h) {
                                sent.fetch_add(1, Ordering::Relaxed);
                                last_ok = Instant::now();
                                continue;
                            }
                            let mut planar = if screen {
                                crate::player::screen_to_planar(frame, &mut scaler, &mut scaled)?
                            } else {
                                crate::player::to_planar(frame, &mut scaler, &mut scaled, None)?
                            };
                            planar.timestamp = taken;
                            let _ = output.send_planes(planar);
                            sent.fetch_add(1, Ordering::Relaxed);
                            last_ok = Instant::now();
                        }
                        if last_ok.elapsed().as_secs() > 10 {
                            return Err(io::Error::other("no pictures for 10 s"));
                        }
                    }
                    Ok(())
                })?
        };
        Ok(Capture {
            out: output,
            stop,
            thread: Some(thread),
            #[cfg(target_os = "linux")]
            share: None,
            #[cfg(target_os = "linux")]
            direct: None,
            #[cfg(target_os = "linux")]
            portal: None,
            #[cfg(target_os = "linux")]
            shared_area: None,
            sent,
            what,
            over: None,
            heard: Some(heard),
        })
    }

    /// A Wayland screen: read straight from the compositor where it lets programs
    /// (COSMIC, wlroots: no dialog, no permission kept), else through the desktop's
    /// screen share: asked once, the permission kept for this source's name.
    #[cfg(target_os = "linux")]
    fn start_share(
        publisher: &Publisher,
        mut out: OutputConfig,
        cfg: CaptureConfig,
        ff: Arc<Ffmpeg>,
        which: &str,
    ) -> io::Result<Capture> {
        use crate::wayland;
        // (A control grant is a permission of its own: kept under its own key.)
        let key = if cfg.control {
            format!("{}|control", out.name)
        } else {
            out.name.clone()
        };
        machine_codecs(&mut out, ff, cfg.encoding, cfg.format);
        out.frame_rate = (cfg.fps.max(1), 1);
        let output = Arc::new(Output::new(publisher, out)?);
        let sent = Arc::new(AtomicU64::new(0));
        // At the asked rate, whatever the desktop sends.
        let period = std::time::Duration::from_secs_f64(1.0 / cfg.fps.clamp(1, 240) as f64);
        // Straight from the compositor, the screen named by its connector (`x11:DP-2`,
        // a position in the list, or the only one).
        if which != "portal" && wayland::direct_available() {
            // (A position with no list of screens to find it in: the desktop's own
            // order, `#N`, never "the first" silently.)
            let connector = crate::screens::resolve(which)
                .map(|d| d.connector)
                .or_else(|| which.strip_prefix("x11:").map(str::to_owned))
                .or_else(|| {
                    which
                        .trim()
                        .parse::<u32>()
                        .ok()
                        .map(|n| format!("#{}", n.max(1)))
                });
            let (dev, sink) = share_sink(&output, &sent);
            match wayland::DirectStream::start(connector, period, cfg.pointer, dev, sink) {
                Ok(d) => {
                    let (w, h) = d.info.size;
                    let what = format!(
                        "the screen {} straight from the desktop: {w}x{h} at up to {} fps{}",
                        d.info.connector,
                        cfg.fps,
                        if d.info.on_gpu { ", on the GPU" } else { "" }
                    );
                    let shared_area = d.info.area;
                    return Ok(Capture {
                        out: output,
                        stop: Arc::new(AtomicBool::new(false)),
                        thread: None,
                        share: None,
                        direct: Some(d),
                        portal: None,
                        shared_area,
                        sent,
                        what,
                        over: None,
                        heard: None,
                    });
                }
                Err(e) => {
                    idn_open_protocol::log::log(&format!("{e}; the desktop's screen share instead"))
                }
            }
        }
        let restore = wayland::saved_token(&key);
        // Control through the desktop's remote-control portal; where it has none (COSMIC),
        // the screen alone, and the keyboard and mouse through uinput (the caller's).
        let (grant, portal) = if cfg.control && wayland::remote_desktop_available() {
            let (g, p) = wayland::ask_with_control(restore.as_deref(), cfg.pointer)?;
            (g, Some(p))
        } else {
            if cfg.control {
                idn_open_protocol::log::log(
                    "this desktop has no remote-control portal: the screen through its screen share, the keyboard and mouse through uinput",
                );
            }
            (wayland::ask(restore.as_deref(), cfg.pointer)?, None)
        };
        let shared_area = match (grant.position, grant.size) {
            (Some((x, y)), Some((w, h))) if w > 0 && h > 0 => Some((x, y, w as u32, h as u32)),
            _ => None,
        };
        if let Some(t) = &grant.restore_token {
            wayland::save_token(&key, t);
        }
        let size = grant.size;
        let (dev, sink) = share_sink(&output, &sent);
        let share = wayland::ScreenStream::start(grant, period, dev, sink)?;
        let what = match size {
            Some((w, h)) => format!(
                "the desktop's screen share: {w}x{h} at up to {} fps",
                cfg.fps
            ),
            None => format!("the desktop's screen share at up to {} fps", cfg.fps),
        };
        Ok(Capture {
            out: output,
            stop: Arc::new(AtomicBool::new(false)),
            thread: None,
            share: Some(share),
            direct: None,
            portal,
            shared_area,
            sent,
            what,
            over: None,
            heard: None,
        })
    }

    pub fn output(&self) -> &Arc<Output> {
        &self.out
    }

    /// The keyboard and mouse that come with the screen (a Wayland desktop's portal,
    /// [`CaptureConfig::control`]), once; `None` elsewhere: the caller uses
    /// `idn_input::injector`. Its pointer places are the screen's own (the whole
    /// picture, area (0, 0, 1, 1)).
    pub fn take_injector(&mut self) -> Option<Box<dyn idn_input::Injector>> {
        #[cfg(target_os = "linux")]
        {
            self.portal
                .take()
                .map(|p| Box::new(p) as Box<dyn idn_input::Injector>)
        }
        #[cfg(not(target_os = "linux"))]
        None
    }

    /// Where the shared screen is in the desktop (x, y, width, height), when the screen
    /// share says (Linux, Wayland); `None` elsewhere.
    pub fn shared_area(&self) -> Option<(i32, i32, u32, u32)> {
        #[cfg(target_os = "linux")]
        {
            // Straight from the desktop: where the screen is now.
            if let Some(d) = &self.direct {
                return d.area();
            }
            self.shared_area
        }
        #[cfg(not(target_os = "linux"))]
        None
    }

    /// Pictures sent so far, those left unmade while nothing took them among them.
    pub fn sent(&self) -> u64 {
        self.sent.load(Ordering::Relaxed)
    }

    /// `Some` once the capture has ended (the device went away, or gives nothing any more):
    /// why, at every call from then on.
    pub fn ended(&mut self) -> Option<String> {
        #[cfg(target_os = "linux")]
        if let Some(s) = &self.share {
            return s.ended();
        }
        #[cfg(target_os = "linux")]
        if let Some(d) = &self.direct {
            return d.ended();
        }
        thread_ended(&mut self.thread, &mut self.over).or_else(|| {
            let heard = self.heard.as_ref()?.load(Ordering::Relaxed);
            self.over = quiet_for(heard, mark());
            self.over.clone()
        })
    }
}

/// What takes a Wayland screen's pictures (direct or the screen share's) to `o`: kept
/// on the capture's GPU where the desktop's buffers import there (DMA-BUF: planar
/// there, SpeedHQ and the GPU's encoder from there), else made planar from memory. The
/// device the pictures may stay on, and the sink. A picture is stamped with the moment
/// the desktop captured it (the stream's `taken`), a repeat of the last one (a still
/// screen) with the moment it is sent; never before the picture before.
#[cfg(target_os = "linux")]
#[allow(clippy::type_complexity)]
fn share_sink(
    output: &Arc<Output>,
    sent: &Arc<AtomicU64>,
) -> (
    Option<crate::wayland::ShareDevice>,
    Box<dyn FnMut(usize, usize, crate::wayland::Shot, Option<i64>) + Send>,
) {
    use crate::wayland;
    let (o, n) = (output.clone(), sent.clone());
    #[cfg(feature = "gpu")]
    let mut gpu = OnGpu::open(output);
    #[cfg(feature = "gpu")]
    let share_dev = gpu.as_ref().map(|g| g.hand.clone());
    #[cfg(not(feature = "gpu"))]
    let share_dev: Option<wayland::ShareDevice> = None;
    let mut last = i64::MIN;
    let sink = move |w: usize, h: usize, shot: wayland::Shot, taken: Option<i64>| {
        let t = taken
            .unwrap_or_else(idn_open_protocol::api::timestamp_now)
            .max(last);
        last = t;
        let taken = Some(t);
        // In memory as the desktop gave it (BGRx mostly, its stride kept): converted as
        // it is, here or on the GPU, with no reordered copy first. (Without `gpu` a shot
        // is only ever in memory: the match is kept for the GPU's arm.)
        #[cfg_attr(not(feature = "gpu"), allow(clippy::infallible_destructuring_match))]
        let (data, stride, bgr) = match shot {
            wayland::Shot::Memory { data, stride, bgr } => (data, stride, bgr),
            #[cfg(feature = "gpu")]
            wayland::Shot::Gpu(pic) => {
                if let Some(g) = gpu.as_ref() {
                    g.send_picture(&o, w, h, &pic, taken);
                }
                n.fetch_add(1, Ordering::Relaxed);
                return;
            }
        };
        #[cfg(feature = "gpu")]
        if let Some(g) = gpu.as_mut() {
            let cpu = || {
                use idn_open_protocol::color::{
                    AlphaMode, ColorConfig, bgra_to_planes, rgba_to_planes,
                };
                let convert = if bgr { bgra_to_planes } else { rgba_to_planes };
                let planes = convert(
                    &data,
                    w,
                    h,
                    stride,
                    idn_open_protocol::shq::Fourcc::Shq2,
                    AlphaMode::Opaque,
                    &ColorConfig::default(),
                );
                Ok(OnGpu::planar(w, h, planes, taken))
            };
            match g.send(&o, &data, w, h, stride, bgr, taken, cpu) {
                Ok(true) => {
                    n.fetch_add(1, Ordering::Relaxed);
                    return;
                }
                Ok(false) => {}
                Err(e) => {
                    idn_open_protocol::log::log(&format!(
                        "capture: pictures made planar on the CPU from now ({e})"
                    ));
                    o.use_gpu(None);
                    gpu = None;
                }
            }
        }
        let pixels = idn_open_protocol::api::Pixels::Rgba {
            data,
            stride,
            alpha: idn_open_protocol::color::AlphaMode::Opaque,
            bgr,
        };
        let _ = o.send(idn_open_protocol::api::VideoFrame {
            timestamp: taken,
            ..idn_open_protocol::api::VideoFrame::new(w, h, pixels)
        });
        n.fetch_add(1, Ordering::Relaxed);
    };
    (share_dev, Box::new(sink))
}

/// A screen's pictures made planar on a GPU of the capture's own while what takes them
/// takes them there (§E.27): a receiver whose SpeedHQ is encoded on the GPU (an NDI
/// decoder), one on this machine on the GPU (a switcher), a recording from the GPU. The
/// RGB goes up and nothing more is done on the CPU; with samples wanted too (a receiver
/// that takes them in memory) the CPU's conversion goes with it. `IDN_CAPTURE_GPU=0`:
/// always on the CPU (to compare).
#[cfg(feature = "gpu")]
struct OnGpu {
    // (Read on Linux only: the DMA-BUF path.)
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    hand: idn_open_protocol::gpu::GpuHandIn,
    conv: idn_open_protocol::rgb_gpu::RgbToPlanes,
    /// Its pictures' read-back buffers.
    #[cfg(target_os = "linux")]
    down: idn_open_protocol::gpu::ReadBuffers,
    on: bool,
}

#[cfg(feature = "gpu")]
impl OnGpu {
    /// A GPU for `output` (given it), or `None` (none here, a software one, turned off).
    fn open(output: &Output) -> Option<OnGpu> {
        // (Not with the machine's processor set to the CPU, §N.13: everything there.)
        if idn_common::switches::off("IDN_CAPTURE_GPU")
            || idn_open_protocol::node::video::machine().processor
                == Some(idn_open_protocol::node::video::Processor::Cpu)
        {
            return None;
        }
        // A second sink for the same output (the direct stream failed: the screen share
        // instead) takes the device the first gave it: no second device opened and given
        let hand = match output.gpu() {
            Some(hand) => hand,
            None => {
                let hand = idn_open_protocol::gpu::open_device("idn capture", false)?;
                output.use_gpu(Some(hand.clone()));
                hand
            }
        };
        Some(OnGpu {
            conv: idn_open_protocol::rgb_gpu::RgbToPlanes::new(&hand),
            hand,
            #[cfg(target_os = "linux")]
            down: Default::default(),
            on: false,
        })
    }

    /// A picture already planar on this GPU (a Wayland desktop's, DMA-BUF), timestamped
    /// `taken`, sent from there: its samples read back only while a receiver takes them
    /// in memory.
    #[cfg(target_os = "linux")]
    fn send_picture(
        &self,
        output: &Output,
        w: usize,
        h: usize,
        pic: &idn_open_protocol::gpu::GpuPicture,
        taken: Option<i64>,
    ) {
        if output.samples_wanted() {
            let sizes = plane_sizes(pic);
            match read_back(&sizes, pic, &self.hand, &self.down) {
                Ok(planes) => {
                    let _ = output.send_planes_gpu(
                        OnGpu::planar(w, h, planes, taken),
                        &pic.buffer,
                        &pic.planes,
                    );
                }
                Err(e) => idn_open_protocol::log::log(&format!("capture: {e}")),
            }
        } else {
            OnGpu::send_sizes(output, w, h, pic, taken);
        }
    }

    /// The picture (`data`, RGB rows `stride` apart, BGRA with `bgr`, its timestamp
    /// `taken`) sent from the GPU, `cpu` making its planes in memory if they are wanted
    /// too; false (not sent) while nothing takes it on the GPU.
    #[allow(clippy::too_many_arguments)]
    fn send(
        &mut self,
        output: &Output,
        data: &[u8],
        w: usize,
        h: usize,
        stride: usize,
        bgr: bool,
        taken: Option<i64>,
        cpu: impl FnOnce() -> io::Result<idn_open_protocol::api::PlanarFrame>,
    ) -> io::Result<bool> {
        let on = output.wants_gpu_pictures();
        if on != self.on {
            self.on = on;
            idn_open_protocol::log::log(if on {
                "capture: pictures made planar on the GPU (what takes them takes them there)"
            } else {
                "capture: pictures made planar on the CPU (nothing takes them on the GPU)"
            });
        }
        if !on {
            return Ok(false);
        }
        let cfg = idn_open_protocol::color::ColorConfig::default();
        let pic = self
            .conv
            .convert(data, w, h, stride, bgr, &cfg)
            .map_err(io::Error::other)?;
        if output.samples_wanted() {
            let mut f = cpu()?;
            f.timestamp = taken;
            let _ = output.send_planes_gpu(f, &pic.buffer, &pic.planes);
        } else {
            OnGpu::send_sizes(output, w, h, &pic, taken);
        }
        Ok(true)
    }

    /// `pic` sent from the GPU with its planes' sizes only: nothing takes its samples in
    /// memory.
    fn send_sizes(
        output: &Output,
        w: usize,
        h: usize,
        pic: &idn_open_protocol::gpu::GpuPicture,
        taken: Option<i64>,
    ) {
        let f = OnGpu::planar(w, h, plane_sizes(pic), taken);
        let _ = output.send_planes_gpu_sizes(f, &pic.buffer, &pic.planes);
    }

    /// A 4:2:2 picture of `planes`, timestamped `taken` (`None`: when sent).
    fn planar(
        w: usize,
        h: usize,
        planes: Vec<idn_open_protocol::shq::Plane>,
        taken: Option<i64>,
    ) -> idn_open_protocol::api::PlanarFrame {
        idn_open_protocol::api::PlanarFrame {
            layout: idn_open_protocol::shq::Fourcc::Shq2,
            width: w,
            height: h,
            planes: Arc::new(planes),
            timestamp: taken,
            timecode: None,
            audio: None,
            coded: None,
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Waited for 3 s at most, as `Ingest`: a device that stopped giving pictures (a
        // capture card that lost its signal) holds its read for ever, and whoever stopped
        // or replaced the capture hung with it. Left then; it ends when
        // the read does.
        if let Some(t) = self.thread.take()
            && t.thread().id() != std::thread::current().id()
            && !idn_common::worker::join_within(t, Duration::from_secs(3))
        {
            idn_open_protocol::log::log("capture: the device didn't let go in 3 s: left");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn why_a_capture_ended_is_said_each_time() {
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let mut thread = Some(std::thread::spawn(move || {
            let _ = wait.recv();
            Err(io::Error::other("the device went away"))
        }));
        let mut over = None;
        assert_eq!(thread_ended(&mut thread, &mut over), None, "still running");
        drop(go);
        while thread.as_ref().is_some_and(|t| !t.is_finished()) {
            std::thread::sleep(Duration::from_millis(1));
        }
        for _ in 0..3 {
            assert_eq!(
                thread_ended(&mut thread, &mut over).as_deref(),
                Some("the device went away")
            );
        }
    }

    #[test]
    fn an_age_is_plausible_from_0_to_500_ms() {
        assert_eq!(plausible_age(1_000, 1_000), Some(0));
        assert_eq!(plausible_age(0, 40_000_000), Some(40_000_000));
        assert_eq!(plausible_age(0, 500_000_000), Some(500_000_000));
        assert_eq!(plausible_age(0, 500_000_001), None, "older: another clock");
        assert_eq!(plausible_age(1_000, 999), None, "ahead: another clock");
        assert_eq!(plausible_age(i64::MIN, 1), None, "no overflow");
    }

    #[test]
    fn a_devices_timestamps_are_read_on_the_clock_they_fit() {
        let (arrived, wall) = (3_600_000_000_000, 1_765_000_000_000_000_000);
        // V4L2: the kernel's monotonic time of capture, 25 ms before it came.
        assert_eq!(
            capture_moment(Some(arrived - 25_000_000), arrived, wall),
            (arrived - 25_000_000, Some(PtsClock::Monotonic))
        );
        // FFmpeg's wall clock (x11grab), 3 ms before.
        assert_eq!(
            capture_moment(Some(wall - 3_000_000), arrived, wall),
            (arrived - 3_000_000, Some(PtsClock::Wall))
        );
        // Counted from the device's start, or none: when it came.
        assert_eq!(
            capture_moment(Some(4_000_000_000), arrived, wall),
            (arrived, None)
        );
        assert_eq!(capture_moment(None, arrived, wall), (arrived, None));
        // A second old on its clock: not believed.
        assert_eq!(
            capture_moment(Some(arrived - 1_000_000_000), arrived, wall),
            (arrived, None)
        );
    }

    #[test]
    fn stream_ticks_become_nanoseconds() {
        assert_eq!(pts_ns(1_500_000, (1, 1_000_000)), Some(1_500_000_000));
        assert_eq!(pts_ns(15_000_000, (1, 10_000_000)), Some(1_500_000_000));
        assert_eq!(pts_ns(3, (1001, 30_000)), Some(100_100_000));
        assert_eq!(pts_ns(1, (0, 1)), None);
        assert_eq!(pts_ns(i64::MAX, (1, 1)), None, "too far to fit");
    }

    #[test]
    fn device_stamps_never_go_back() {
        let mut s = DeviceStamps::default();
        let now = idn_open_protocol::ptp::mono_ns();
        let a = s.stamp(None, now, wall_ns());
        // A picture captured before the last one was stamped: kept at the last one's.
        let b = s.stamp(Some(now - 400_000_000), now, wall_ns());
        assert!(b >= a);
        assert!(b <= idn_open_protocol::api::timestamp_now() + 10_000);
    }
}
