//! Screens and webcams as IDN sources (roadmap R.19), through FFmpeg's capture devices:
//! on Windows Desktop Duplication (`ddagrab`) and DirectShow, on Linux X11 (`x11grab`)
//! and V4L2; on Wayland desktops through the desktop's screen-share permission and
//! PipeWire ([`crate::wayland`]). Each picture is sent as it is captured (no pacing: the device is the clock);
//! IDN inputs that take compressed video get the GPU's H.264/HEVC where the machine's
//! encoding setting says so, as for any output.

use crate::Ffmpeg;
use crate::ffi::{Demuxer, FileDecoder, Frame, Scaler};
use idn_open_protocol::api::{Output, OutputConfig, Publisher};
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

#[cfg(feature = "gpu")]
mod gpu;
#[cfg(target_os = "linux")]
mod share;
mod stamps;
#[cfg(feature = "gpu")]
use gpu::OnGpu;
#[cfg(target_os = "linux")]
pub(crate) use stamps::plausible_age;
use stamps::{DeviceStamps, pts_ns, wall_ns};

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
    /// Send the pictures of a camera or capture card that gives 10 bits or more in 10 bits
    /// (default on; 12-bit ones as 10). Off, or in an output the application described
    /// ([`OutputConfig::color_info`]) as 8 bits: in 8, as a screen's always are.
    /// `IDN_PLAYER_10BIT=0` turns it off for the whole program.
    pub ten_bit: bool,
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
            ten_bit: true,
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
        let described = crate::player::stream_description(&demux.streams[v]);
        machine_codecs(&mut out, ff, cfg.encoding, cfg.format);
        out.frame_rate = (cfg.fps.max(1), 1);
        // (Bits the application described its output with stay as it said.)
        let own_colour = out.color_info.is_none();
        let output = Arc::new(Output::new(publisher, out)?);
        let make = crate::player::Make {
            rotation: 0,
            ten_bit: crate::player::may_send_ten(&output, cfg.ten_bit, own_colour),
        };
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
                    let mut said =
                        crate::player::Said::new(own_colour.then_some(make.ten_bit));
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
                            // (A screen's RGB is made BT.709 here.)
                            if !screen {
                                said.say(&output, &frame, &described);
                            }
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
                            let mut made: crate::player::Sent = if screen {
                                crate::player::screen_to_planar(frame, &mut scaler, &mut scaled)?
                                    .into()
                            } else {
                                make.sent(frame, &mut scaler, &mut scaled, None, false)?
                            };
                            made.frame.timestamp = taken;
                            let _ = made.go(&output);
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
}
