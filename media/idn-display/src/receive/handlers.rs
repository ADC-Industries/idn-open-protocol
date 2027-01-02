//! The receiving thread's steps: the input's settings, and each event the
//! input gives (a picture, the source's capabilities, the connection's state).

use super::aside::Aside;
use super::*;

/// What is kept from picture to picture by the thread that makes them ready to draw
/// ([`super::aside`]): the GPU's tone map and SpeedHQ reconstruction, and what it said once.
pub(super) struct Pictures {
    pub(super) shq: idn_shq_gpu::Decode,
    pub(super) tone: ToneOnGpu,
    /// Read-back buffers, for HDR pictures the GPU can't tone-map.
    pub(super) down: idn_open_protocol::gpu::ReadBuffers,
    pub(super) on_gpu_said: bool,
    pub(super) unshown_said: bool,
    /// What the input is to be asked for from now on, until it is told: SpeedHQ's
    /// coefficients, or pictures it decodes by itself.
    pub(super) coefficients: Option<bool>,
}

impl Pictures {
    pub(super) fn new(making: &Making) -> Pictures {
        // A picture too large for the GPU's buffers on the CPU alone; every one while the GPU
        // fails, or where the CPU's decoder measures better on this machine.
        let recon = making.gpu.as_ref().filter(|_| shq_on_gpu()).map(|h| {
            let gpu = idn_shq_gpu::Gpu::adopt(h.device.clone(), h.queue.clone())
                .with_errors(making.gpu_errors.clone());
            idn_shq_gpu::Reconstructor::new(Arc::new(gpu))
        });
        Pictures {
            shq: idn_shq_gpu::Decode::new(recon),
            tone: ToneOnGpu::new(making.gpu_software, making.gpu_errors.clone()),
            down: Default::default(),
            on_gpu_said: false,
            unshown_said: false,
            coefficients: None,
        }
    }
}

/// What that thread has to know of the feed.
pub(super) struct Making {
    pub(super) source: String,
    pub(super) gpu: Option<idn_open_protocol::gpu::GpuHandIn>,
    pub(super) gpu_software: bool,
    pub(super) gpu_errors: idn_open_protocol::gpu::ErrorSlot,
    pub(super) game: bool,
    pub(super) link: Arc<Link>,
}

/// A picture ready to draw.
pub(super) struct Ready {
    picture: Picture,
    timestamp: i64,
    metadata: Option<String>,
    received: Instant,
    present_at: Option<Instant>,
}

/// What comes back from that thread for each picture.
pub(super) struct Made {
    /// `None`: it can't be shown.
    pub(super) ready: Option<Ready>,
    /// [`Pictures::coefficients`], said once.
    pub(super) coefficients: Option<bool>,
}

/// A picture that is made ready no later than this after it came is not late, in milliseconds
/// ([`Aside::new`]).
const MADE_WITHIN_MS: u32 = 50;

/// That thread, for the feed of `making`; `woken` is called for each picture it is done with.
pub(super) fn pictures_aside(
    making: Making,
    woken: impl Fn() + Send + 'static,
) -> std::io::Result<Aside<idn_open_protocol::input::VideoIn, Made>> {
    // (For games: none waiting behind the one being made.)
    let most = if making.game {
        1
    } else {
        InputConfig::new("").queue
    };
    let within = idn_common::switches::value("IDN_DISPLAY_MADE_WITHIN_MS")
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(MADE_WITHIN_MS);
    let keep = std::time::Duration::from_millis(u64::from(within));
    let make = move || {
        if making.game {
            // (Said by the receiving thread, where it isn't allowed.)
            idn_common::rt::audio_this_thread();
        }
        let mut pics = Pictures::new(&making);
        move |v| {
            let ready = make_ready(v, &making, &mut pics);
            Made {
                ready,
                coefficients: pics.coefficients.take(),
            }
        }
    };
    Aside::new(most, keep, make, woken)
}

/// Whether SpeedHQ's inverse DCT may run on the GPU (`IDN_DISPLAY_GPU_DECODE=0`: never).
pub(super) fn shq_on_gpu() -> bool {
    idn_common::switches::on("IDN_DISPLAY_GPU_DECODE")
}

/// The input's settings for `cfg`'s source, asking for the channels `asked`.
pub(super) fn input_config(cfg: &Config, asked: &Option<Vec<u16>>) -> InputConfig {
    InputConfig {
        receiver_name: cfg.receiver_name.clone(),
        secure: cfg.secure.clone(),
        discovery_server: cfg.discovery_server.clone(),
        mdns_fallback: cfg.mdns_fallback.clone(),
        // The newest picture only: a late one is dropped, not shown late.
        skip_late: true,
        // For games: none waiting behind the one being shown.
        queue: if cfg.game {
            2
        } else {
            InputConfig::new("").queue
        },
        gpu: cfg.gpu.clone(),
        // SpeedHQ's inverse DCT on the GPU, its pictures left there (§E.27):
        // the CPU only reads the bitstream. `IDN_DISPLAY_GPU_DECODE=0`: decoded
        // on the CPU (to compare).
        coefficients: cfg.gpu.is_some() && shq_on_gpu(),
        // A source above 8 bits or in HDR in 16 bits a sample, from either decoder.
        precise: deep::asked(cfg),
        precise_coefficients: deep::asked(cfg),
        // Sound handed over at once: it waits for its moment in the engine's ring.
        // Pictures by time a refresh and a little early.
        sync: cfg.sync.clone().map(|s| {
            let s = s.with_audio_lead(engine::SOUND_EARLY);
            match cfg.lead {
                Some(l) => s.with_lead(l),
                None => s,
            }
        }),
        // The source's requests are shown (below): `identify/1` announced.
        identify: true,
        // Only the channels played: none without a sound card.
        audio_channels: asked.clone(),
        ..InputConfig::new(&cfg.source)
    }
}

/// A picture that came, made ready to draw (reconstructed, tone-mapped as it needs) and
/// counted in what was seen. `None`: it can't be shown.
fn make_ready(
    mut v: idn_open_protocol::input::VideoIn,
    making: &Making,
    pics: &mut Pictures,
) -> Option<Ready> {
    let link = &*making.link;
    let (w, h) = (v.picture.width, v.picture.height);
    // On the GPU (§E.27). Read back only for what needs the samples
    // here: HDR the GPU couldn't tone-map, tone-mapped on the CPU.
    let mut on_gpu = v.gpu.take();
    // SpeedHQ as coefficients: reconstructed there, as a picture
    // handed over there; on the CPU what the GPU can't take.
    rebuild(&mut v, &mut on_gpu, pics, &making.source);
    if v.picture.planes.len() < 3 || w == 0 || h == 0 {
        return None;
    }
    // HDR on the GPU: tone-mapped there into RGBA (the CPU's
    // arithmetic), else read back for the CPU's. HDR decoded on the
    // CPU: its planes up and tone-mapped on the GPU (less to upload
    // than its RGBA, none of the work here), else on the CPU.
    let (toned, toned_from_memory) =
        tone_hdr(&mut v, &mut on_gpu, (w, h), &making.gpu, pics, link)?;
    let kind = if let Some(kind) = toned {
        v.picture.recycle();
        kind
    } else if let Some(picture) = on_gpu {
        let cb = &v.picture.planes[1];
        Kind::Gpu {
            chroma: (cb.width as u32, cb.height as u32),
            picture,
            rgb: v.rgb,
        }
    } else if v.rgb.transfer == Transfer::Sdr {
        let mut it = v.picture.planes.into_iter();
        let (y, cb, cr) = (it.next().unwrap(), it.next().unwrap(), it.next().unwrap());
        Kind::Planes {
            chroma: (cb.width as u32, cb.height as u32),
            y: y.data,
            cb: cb.data,
            cr: cr.data,
            rgb: v.rgb,
        }
    } else {
        // PQ / HLG: tone-mapped to SDR on the CPU, as the library does.
        // Into memory an earlier picture left (every byte of it is written).
        let mut rgba = Plane::buffer(w * h * 4);
        idn_open_protocol::color::planes_to_rgba_into(
            &v.picture.planes,
            w,
            h,
            AlphaMode::Opaque,
            &v.rgb,
            &mut rgba,
        );
        v.picture.recycle();
        Kind::Rgba(rgba)
    };
    {
        let mut s = link.seen.lock_ok();
        s.last_picture = Some(std::time::Instant::now());
        s.pictures += 1;
        s.size = Some((w as u32, h as u32));
        s.frame_rate = (v.header.frame_rate_d > 0)
            .then(|| v.header.frame_rate_n as f64 / v.header.frame_rate_d as f64);
        // (Decoded or handed over there: not a CPU's picture put
        // there to be tone-mapped.)
        s.on_gpu = matches!(
            kind,
            Kind::Gpu { .. } | Kind::GpuRgba(_) | Kind::GpuRgb10(_)
        ) && !toned_from_memory;
        s.via = v.via;
    }
    let picture = Picture {
        width: w as u32,
        height: h as u32,
        kind,
        came: Some(crate::timing::Came::new(
            v.received,
            idn_open_protocol::node::clock::stamped_ago(
                v.header.timestamp,
                v.header.metadata.as_deref(),
            ),
            Instant::now(),
        )),
    };
    Some(Ready {
        picture,
        timestamp: v.header.timestamp,
        metadata: v.header.metadata,
        received: v.received,
        present_at: v.present_at,
    })
}

/// A picture that is ready handed to `latest`, the window woken, or to the engine, where it
/// waits for its moment.
pub(super) fn on_ready(
    ready: Ready,
    cfg: &Config,
    engine: &mut engine::Engine,
    latest: &Latest,
    woken: &impl Fn(),
) {
    let picture = ready.picture;
    // It waits for its moment, in step with the sound.
    if engine.takes_pictures() {
        let meta = ready.metadata.as_deref();
        engine.picture(ready.timestamp, meta, ready.received, picture);
        return;
    }
    // A wall's by time: queued with its moment, shown at its refresh; else (a game's) the
    // newest at once. (The screen is woken all the same: one due by the next refresh goes
    // at once.)
    match ready.present_at.filter(|_| cfg.lead.is_some()) {
        Some(at) => latest.put_timed(at, picture),
        None => latest.put(picture),
    }
    woken();
}

/// A picture's SpeedHQ coefficients, if it came as them, reconstructed: on the GPU into
/// `on_gpu` (the planes kept for their sizes), else on the CPU into the picture. Whether
/// the next ones are to come as coefficients or decoded by the input is left in
/// [`Pictures::coefficients`].
#[inline]
fn rebuild(
    v: &mut idn_open_protocol::input::VideoIn,
    on_gpu: &mut Option<idn_open_protocol::gpu::GpuPicture>,
    pics: &mut Pictures,
    source: &str,
) {
    let Pictures {
        shq,
        on_gpu_said,
        coefficients,
        ..
    } = pics;
    let Some(came) = idn_shq_gpu::Came::of(v) else {
        return;
    };
    if let Some(c) = v.picture.coefficients.take() {
        match shq.make(&c) {
            Some(g) => {
                if !*on_gpu_said {
                    idn_common::err_line!("idn-display: SpeedHQ reconstructed on the GPU");
                    *on_gpu_said = true;
                }
                v.picture.planes = c
                    .planes
                    .iter()
                    .map(|p| idn_open_protocol::shq::Plane {
                        width: p.width,
                        height: p.height,
                        data: Vec::new(),
                    })
                    .collect();
                *on_gpu = Some(g);
            }
            None => v.picture = idn_open_protocol::shq::reconstruct(&c),
        }
    }
    let told = shq.after(&came);
    for line in &told.lines {
        idn_common::err_line!("idn-display: {source}: {line}");
    }
    if told.coefficients.is_some() {
        *coefficients = told.coefficients;
    }
}

/// An HDR picture tone-mapped on the GPU where it can be, and one of 16 bits a sample made
/// ready to draw there (one there read back for the CPU where not): what was made, and
/// whether from a picture in memory. `None`: it can't be shown.
#[inline]
fn tone_hdr(
    v: &mut idn_open_protocol::input::VideoIn,
    on_gpu: &mut Option<idn_open_protocol::gpu::GpuPicture>,
    (w, h): (usize, usize),
    gpu: &Option<idn_open_protocol::gpu::GpuHandIn>,
    pics: &mut Pictures,
    link: &Link,
) -> Option<(Option<Kind>, bool)> {
    let Pictures {
        tone,
        down,
        unshown_said,
        ..
    } = pics;
    let mut toned = None;
    let mut toned_from_memory = false;
    let hdr = v.rgb.transfer != Transfer::Sdr;
    if let Some(g) = &*on_gpu
        && (hdr || g.desc.depth == idn_open_protocol::picture::Depth::Sixteen)
    {
        let Some(hand) = gpu else { return None };
        toned = tone.screen(hand, g, (w as u32, h as u32), &v.rgb);
        if toned.is_none() {
            match g.read_planes_kept(hand, down) {
                Ok(data) => {
                    for (pl, d) in v.picture.planes.iter_mut().zip(data) {
                        pl.data = d;
                    }
                    *on_gpu = None;
                }
                // Not shown: said once (the screen stayed black
                // with nothing in the log), and counted.
                Err(e) => {
                    if !*unshown_said {
                        idn_common::err_line!(
                            "idn-display: pictures on the GPU can be neither tone-mapped there nor read back ({e}): not shown"
                        );
                        *unshown_said = true;
                    }
                    link.seen.lock_ok().unshown += 1;
                    return None;
                }
            }
        }
    } else if on_gpu.is_none()
        && (hdr || deep::planes(v).is_some())
        && let Some(hand) = gpu
    {
        toned = tone.screen_from_memory(hand, v, (w as u32, h as u32));
        toned_from_memory = toned.is_some();
    }
    Some((toned, toned_from_memory))
}

/// The source's capabilities: whether it takes keyboard and mouse, over a session
/// trusted for it.
pub(super) fn on_capabilities(xml: &str, input: &Input, link: &Link) {
    let (k, v) = idn_open_protocol::remote::CAPABILITY;
    let takes = xml.contains(&format!("{k}=\"{v}\""));
    let st = input.stats();
    let trusted = st.encrypted
        && (st.site_trust || st.linked)
        && link
            .peer
            .as_deref()
            .is_none_or(|p| st.peer_fp.as_deref() == Some(p));
    if takes && !trusted {
        idn_common::err_line!(
            "idn-display: the source takes keyboard and mouse, but not over a session with {}: not sent",
            if link.peer.is_some() {
                "the computer chosen"
            } else {
                "a site member or a linked computer"
            }
        );
    }
    link.controllable.store(takes && trusted, Ordering::Relaxed);
}

/// The connection's state, in what was seen.
pub(super) fn on_state(st: idn_open_protocol::input::ConnectionState, link: &Link) {
    // A new session (or none): control waits for its capabilities.
    link.controllable.store(false, Ordering::Relaxed);
    use idn_open_protocol::input::ConnectionState as C;
    let mut s = link.seen.lock_ok();
    match st {
        C::Connected(_) => s.connected = true,
        C::Routed { name, .. } => {
            s.connected = true;
            s.routed_to = Some(name);
        }
        C::Connecting => s.connected = false,
        C::Lost(why) => {
            s.connected = false;
            s.reason = why;
            // (Said again when a routing source sends it on again.)
            s.routed_to = None;
        }
    }
}
