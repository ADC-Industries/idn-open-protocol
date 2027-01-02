//! Screen capture as H.264 for the Node's remote support
//! (spec/extensions/idn-site-manager.md §SM.10.3): a machine's monitors, and a pull API
//! that turns the captured screen into H.264 access units, ready to relay to a browser
//! that decodes them with WebCodecs.
//!
//! The screens and their capture are R.19's ([`crate::screens`], [`crate::capture`]):
//! the monitors in Desktop Duplication's order on Windows (what `ddagrab` counts), each
//! xrandr monitor on X11, and on a Wayland desktop the screen straight from the
//! compositor where it allows that, else its screen share. The encode is the live
//! encoder browser viewing and the site link use ([`crate::live`]); FFmpeg is probed once
//! a process, not once a session.

use crate::Ffmpeg;
use crate::capture::{CaptureConfig, Source};
use crate::ffi::{Demuxer, FileDecoder, Frame, Scaler};
use crate::live::{LiveEncoder, LivePicture};
use idn_open_protocol::codec::Codec;
use idn_open_protocol::shq::{Fourcc, Plane};
use std::collections::VecDeque;
use std::io;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// The bit rates a session may ask for (bits a second).
const MIN_BITRATE: u64 = 300_000;
const MAX_BITRATE: u64 = 40_000_000;
/// The highest frame rate a session may ask for.
const MAX_FPS: u32 = 60;
/// A screen that gives no picture for this long has stopped.
const NO_PICTURES: Duration = Duration::from_secs(10);

/// A monitor a machine has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Monitor {
    /// 0-based, in the capture's order: Desktop Duplication's on Windows, xrandr's on
    /// Linux (the primary first). [`crate::screens::Display::position`] less one.
    pub index: u32,
    /// The display's identity, which stays when the monitors are renumbered (`mon:…`,
    /// `x11:DP-1`); empty where the desktop lists no monitors.
    pub id: String,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

/// One encoded picture.
pub struct RemotePicture {
    /// H.264 Annex B; parameter sets are in band on keyframes.
    pub data: Vec<u8>,
    pub keyframe: bool,
    pub pts_ms: i64,
}

/// The machine's monitors ([`crate::screens::displays`]). Where the desktop lists none
/// (a Wayland desktop without XWayland), the one screen its capture finds, its size
/// unknown (0) until a capture opens.
pub fn monitors() -> io::Result<Vec<Monitor>> {
    let all: Vec<Monitor> = crate::screens::displays()
        .into_iter()
        .map(|d| Monitor {
            index: d.position.saturating_sub(1),
            id: d.id,
            name: d.name,
            width: d.width,
            height: d.height,
            primary: d.primary,
        })
        .collect();
    if !all.is_empty() {
        return Ok(all);
    }
    if cfg!(windows) {
        return Err(io::Error::other("no monitors found"));
    }
    Ok(vec![Monitor {
        index: 0,
        id: String::new(),
        name: "This screen".to_owned(),
        width: 0,
        height: 0,
        primary: true,
    }])
}

/// FFmpeg as this process found it, probed at the first capture.
fn ffmpeg() -> Arc<Ffmpeg> {
    static FF: OnceLock<Arc<Ffmpeg>> = OnceLock::new();
    FF.get_or_init(|| Arc::new(Ffmpeg::probe())).clone()
}

/// A screen's picture before it is encoded.
struct Raw {
    planes: Arc<Vec<Plane>>,
    layout: Fourcc,
    width: usize,
    height: usize,
}

/// Where the pictures come from.
enum Feed {
    /// An FFmpeg capture device (`ddagrab`, `x11grab`).
    Device {
        demux: Demuxer,
        dec: FileDecoder,
        /// FFmpeg's stream number, which packets carry (not the place in `streams`).
        stream: usize,
        scaler: Option<Scaler>,
        scaled: Option<Frame>,
    },
    /// A Wayland desktop's screen, in memory as it gave it.
    #[cfg(target_os = "linux")]
    Desktop {
        rx: std::sync::mpsc::Receiver<DesktopPicture>,
        _keep: Desktop,
    },
}

/// A Wayland screen's picture: width, height, its bytes (four a pixel), stride, and
/// whether they are B, G, R rather than R, G, B.
#[cfg(target_os = "linux")]
type DesktopPicture = (usize, usize, Arc<[u8]>, usize, bool);

/// What keeps a Wayland screen coming; stops when dropped.
#[cfg(target_os = "linux")]
#[allow(dead_code)] // (Held, never read.)
enum Desktop {
    Direct(crate::wayland::DirectStream),
    Share(crate::wayland::ScreenStream),
}

impl Feed {
    /// The next picture; blocks until there is one.
    fn next(&mut self) -> io::Result<Raw> {
        match self {
            Feed::Device {
                demux,
                dec,
                stream,
                scaler,
                scaled,
            } => {
                let start = Instant::now();
                loop {
                    if let Some((frame, _)) = dec.receive_or_skip()? {
                        let p = crate::player::to_planar(frame, scaler, scaled, None)?;
                        return Ok(Raw {
                            planes: p.planes,
                            layout: p.layout,
                            width: p.width,
                            height: p.height,
                        });
                    }
                    if start.elapsed() > NO_PICTURES {
                        return Err(io::Error::other("the screen gave no picture"));
                    }
                    let Some(p) = demux.read()? else {
                        return Err(io::Error::other("the screen capture stopped"));
                    };
                    if p.stream == *stream {
                        dec.send_or_skip(&p)?;
                    }
                }
            }
            #[cfg(target_os = "linux")]
            Feed::Desktop { rx, .. } => {
                let (w, h, data, stride, bgr) = rx.recv_timeout(NO_PICTURES).map_err(|_| {
                    io::Error::other("the desktop stopped giving pictures of the screen")
                })?;
                use idn_open_protocol::color::{
                    AlphaMode, ColorConfig, bgra_to_planes, rgba_to_planes,
                };
                // In the desktop's own byte order (BGRx mostly), converted as it is.
                let convert = if bgr { bgra_to_planes } else { rgba_to_planes };
                let planes = convert(
                    &data,
                    w,
                    h,
                    stride,
                    Fourcc::Shq2,
                    AlphaMode::Opaque,
                    &ColorConfig::default(),
                );
                Ok(Raw {
                    planes: Arc::new(planes),
                    layout: Fourcc::Shq2,
                    width: w,
                    height: h,
                })
            }
        }
    }
}

/// A Wayland desktop's screen `monitor` (0-based, as [`monitors`] counts): straight from
/// the compositor where it lets programs, else through the desktop's screen share (asked
/// once, the permission kept for remote support).
#[cfg(target_os = "linux")]
fn desktop_feed(monitor: Option<u32>, fps: u32, pointer: bool) -> io::Result<(Feed, String)> {
    use crate::wayland;
    // Two pictures at most wait for the encoder; the stream repeats the last anyway.
    let (tx, rx) = std::sync::mpsc::sync_channel::<DesktopPicture>(2);
    let sink = |tx: std::sync::mpsc::SyncSender<DesktopPicture>| {
        move |w: usize, h: usize, shot: wayland::Shot, _taken: Option<i64>| {
            // (No device is given, so pictures come in memory; the GPU's arm is never
            // taken. Remote sessions send pictures as they come: no capture time.)
            #[cfg_attr(not(feature = "gpu"), allow(clippy::infallible_destructuring_match))]
            let (data, stride, bgr) = match shot {
                wayland::Shot::Memory { data, stride, bgr } => (data, stride, bgr),
                #[cfg(feature = "gpu")]
                wayland::Shot::Gpu(_) => return false,
            };
            let _ = tx.try_send((w, h, data, stride, bgr));
            true
        }
    };
    let period = Duration::from_secs_f64(1.0 / fps.max(1) as f64);
    if wayland::direct_available() {
        let connector = crate::screens::resolve(&(monitor.unwrap_or(0) + 1).to_string())
            .map(|d| d.connector)
            .or_else(|| monitor.map(|n| format!("#{}", n + 1)));
        match wayland::DirectStream::start(connector, period, pointer, None, sink(tx.clone())) {
            Ok(d) => {
                let what = format!("the screen {} straight from the desktop", d.info.connector);
                return Ok((
                    Feed::Desktop {
                        rx,
                        _keep: Desktop::Direct(d),
                    },
                    what,
                ));
            }
            Err(e) => idn_open_protocol::log::log(&format!(
                "remote: {e}; the desktop's screen share instead"
            )),
        }
    }
    const KEY: &str = "remote support";
    let grant = wayland::ask(wayland::saved_token(KEY).as_deref(), pointer)?;
    if let Some(t) = &grant.restore_token {
        wayland::save_token(KEY, t);
    }
    let s = wayland::ScreenStream::start(grant, period, None, sink(tx))?;
    Ok((
        Feed::Desktop {
            rx,
            _keep: Desktop::Share(s),
        },
        "the desktop's screen share".to_owned(),
    ))
}

/// An FFmpeg capture device for `monitor` (0-based, as [`monitors`] counts).
fn device_feed(monitor: Option<u32>, fps: u32, pointer: bool) -> io::Result<(Feed, String)> {
    let which = (monitor.unwrap_or(0) + 1).to_string();
    let cfg = CaptureConfig {
        fps,
        pointer,
        ..CaptureConfig::default()
    };
    let (format, url, opts) = crate::capture::capture_input(&Source::Screen(which), &cfg)?;
    let o: Vec<(&str, &str)> = opts.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let demux = Demuxer::open_device(format, &url, &o)?;
    let v = demux
        .streams
        .iter()
        .position(|s| s.video)
        .ok_or_else(|| io::Error::other(format!("{url}: no video")))?;
    let dec = FileDecoder::open_live(&demux.streams[v])?;
    let stream = demux.streams[v].index;
    Ok((
        Feed::Device {
            demux,
            dec,
            stream,
            scaler: None,
            scaled: None,
        },
        format!("{format} {url}"),
    ))
}

/// A running screen-to-H.264 capture; stops when dropped.
pub struct ScreenCapture {
    ff: Arc<Ffmpeg>,
    feed: Feed,
    enc: LiveEncoder,
    fps: u32,
    bitrate: u64,
    /// The encoded size (even sides).
    size: (u32, u32),
    start: Instant,
    want_key: bool,
    /// Access units an encode gave beyond its first (an encoder working ahead): handed
    /// out next, in order.
    queued: VecDeque<RemotePicture>,
}

/// Opens a capture of `monitor` (0-based, as [`monitors`] counts; `None`: the first) at
/// `fps` and `bitrate`, with the mouse pointer if `pointer`. Fails when the screen or an
/// H.264 encoder can't be opened (its first picture is encoded here).
pub fn capture(
    monitor: Option<u32>,
    fps: u32,
    bitrate: u64,
    pointer: bool,
) -> io::Result<ScreenCapture> {
    let fps = fps.clamp(1, MAX_FPS);
    // A Wayland desktop: its own capture (its X display, when it has one, is XWayland's,
    // which shows only X programs' windows).
    #[cfg(target_os = "linux")]
    let (feed, what) = if crate::wayland::is_wayland() {
        desktop_feed(monitor, fps, pointer)?
    } else {
        device_feed(monitor, fps, pointer)?
    };
    #[cfg(not(target_os = "linux"))]
    let (feed, what) = device_feed(monitor, fps, pointer)?;
    let mut c = ScreenCapture {
        ff: ffmpeg(),
        feed,
        enc: LiveEncoder::new(Codec::H264, "remote"),
        fps,
        bitrate: bitrate.clamp(MIN_BITRATE, MAX_BITRATE),
        size: (0, 0),
        start: Instant::now(),
        want_key: true,
        queued: VecDeque::new(),
    };
    c.encode_next()?;
    let Some(backend) = c.enc.backend() else {
        return Err(io::Error::other("no H.264 encoder opened for the screen"));
    };
    idn_open_protocol::log::log(&format!(
        "remote: capturing {what} ({}x{}) as H.264 on {} at {:.1} Mbit/s",
        c.size.0,
        c.size.1,
        backend.label(),
        c.bitrate as f64 / 1e6
    ));
    Ok(c)
}

impl ScreenCapture {
    /// Captures and encodes one picture into `queued` (nothing when the encoder dropped
    /// it).
    fn encode_next(&mut self) -> io::Result<()> {
        let raw = self.feed.next()?;
        let (w, h) = LiveEncoder::size_for(raw.width, raw.height);
        self.size = (w as u32, h as u32);
        let pts = self.start.elapsed().as_millis() as i64;
        let force = std::mem::take(&mut self.want_key);
        let bitrate = self.bitrate;
        let pic = LivePicture {
            planes: &raw.planes,
            layout: raw.layout,
            width: raw.width,
            height: raw.height,
            fps: (self.fps, 1),
            // (Made so from the screen's RGB.)
            color: Default::default(),
        };
        let Some(out) = self.enc.encode(&self.ff, &pic, |_| bitrate, pts, force)? else {
            self.want_key |= force;
            return Ok(());
        };
        for e in out {
            let keyframe = e.keyframe;
            self.queued.push_back(RemotePicture {
                data: crate::h264::with_params(e),
                keyframe,
                pts_ms: pts,
            });
        }
        Ok(())
    }

    /// The next encoded picture; blocks until one is ready (about the frame rate, paced
    /// by the screen's capture).
    #[allow(clippy::should_implement_trait)] // a blocking pull, not an Iterator.
    pub fn next(&mut self) -> io::Result<RemotePicture> {
        loop {
            if let Some(p) = self.queued.pop_front() {
                return Ok(p);
            }
            self.encode_next()?;
        }
    }

    /// Ask for a keyframe on the next picture (a viewer joined, so it can start decoding).
    pub fn want_keyframe(&mut self) {
        self.want_key = true;
    }

    /// The picture size (width, height) as encoded.
    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    /// Which encoder is in use, once one is open.
    pub fn backend(&self) -> Option<crate::Backend> {
        self.enc.backend()
    }
}
