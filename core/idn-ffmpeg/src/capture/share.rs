//! A Wayland screen captured: straight from the compositor, or through the desktop's screen
//! share.

use super::*;

impl Capture {
    /// A Wayland screen: read straight from the compositor where it lets programs
    /// (COSMIC, wlroots: no dialog, no permission kept), else through the desktop's
    /// screen share: asked once, the permission kept for this source's name.
    pub(super) fn start_share(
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
}

/// What takes a Wayland screen's pictures (direct or the screen share's) to `o`: kept
/// on the capture's GPU where the desktop's buffers import there (DMA-BUF: planar
/// there, SpeedHQ and the GPU's encoder from there), else made planar from memory. The
/// device the pictures may stay on, and the sink. A picture is stamped with the moment
/// the desktop captured it (the stream's `taken`), a repeat of the last one (a still
/// screen) with the moment it is sent; never before the picture before. The sink says
/// whether it still takes what it was given: `false` for a picture on a GPU that was given
/// up (it isn't sent), the next ones then to come in memory.
#[allow(clippy::type_complexity)]
fn share_sink(
    output: &Arc<Output>,
    sent: &Arc<AtomicU64>,
) -> (
    Option<crate::wayland::ShareDevice>,
    Box<dyn FnMut(usize, usize, crate::wayland::Shot, Option<i64>) -> bool + Send>,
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
                let went = gpu.as_ref().map(|g| g.send_picture(&o, w, h, &pic, taken));
                match went {
                    Some(Ok(went)) => {
                        n.fetch_add(u64::from(went), Ordering::Relaxed);
                        return true;
                    }
                    Some(Err(e)) => {
                        idn_open_protocol::log::log(&format!(
                            "capture: pictures through memory from now ({e})"
                        ));
                        o.use_gpu(None);
                        gpu = None;
                    }
                    None => {}
                }
                return false;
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
                    return true;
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
        true
    };
    (share_dev, Box::new(sink))
}

#[cfg(all(test, feature = "gpu"))]
mod tests {
    use super::*;
    use crate::wayland::Shot;
    use idn_open_protocol::api::PublisherConfig;
    use idn_open_protocol::gpu::{GpuPicture, slot_layout};
    use idn_open_protocol::picture::Depth;

    /// An error on the capture's GPU, whoever made it, ends nothing: the pictures go through
    /// memory from then on, and those that still come on that GPU aren't taken or counted.
    #[test]
    fn a_gpu_with_an_error_is_given_up() {
        let publisher = Publisher::new(PublisherConfig {
            mdns: Some(false),
            ..Default::default()
        })
        .unwrap();
        let output = Output::new(&publisher, OutputConfig::new("Share")).unwrap();
        let (output, sent) = (Arc::new(output), Arc::new(AtomicU64::new(0)));
        let (dev, mut sink) = share_sink(&output, &sent);
        let Some(dev) = dev else {
            idn_common::testing::skip("gpu", "no GPU here");
            return;
        };
        let (w, h) = (64, 32);
        let buffer = |size, usage| {
            Arc::new(dev.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("test"),
                size,
                usage,
                mapped_at_creation: false,
            }))
        };
        let (planes, bytes) = slot_layout(&[(64, 32), (32, 32), (32, 32)], Depth::Eight);
        let usage = wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC;
        let pic = GpuPicture::eight(buffer(bytes, usage), planes);
        let sent = || sent.load(Ordering::Relaxed);
        assert!(sink(w, h, Shot::Gpu(pic.clone()), None));
        assert_eq!(sent(), 1);
        // A buffer for nothing is refused.
        buffer(256, wgpu::BufferUsages::empty());
        assert!(!sink(w, h, Shot::Gpu(pic.clone()), None));
        assert!(output.gpu().is_none());
        assert!(!sink(w, h, Shot::Gpu(pic), None));
        assert_eq!(sent(), 1);
        let memory = Shot::Memory {
            data: vec![0u8; w * h * 4].into(),
            stride: w * 4,
            bgr: true,
        };
        assert!(sink(w, h, memory, None));
        assert_eq!(sent(), 2);
    }
}
