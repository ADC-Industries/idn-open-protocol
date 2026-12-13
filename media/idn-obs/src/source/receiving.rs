//! The receiving thread: pictures and sound handed to OBS, tally sent back, and the
//! notes it logs (formats, tone mapping, levels).

use super::*;
use crate::shq_choice::{Choice, Mode, Prefer, candidates, choice};
use idn_open_protocol::ext::ColorInfo;
use idn_open_protocol::input::{AudioIn, VideoIn};
use idn_open_protocol::shq::Picture;
use idn_shq_gpu::idct::Precision;
use std::time::Instant;

/// The receiving thread: one `Input` for the settings' lifetime, pictures and sound
/// handed to OBS as they come, tally sent when OBS changes it.
pub(super) fn receive(
    cfg: Settings,
    shared: Arc<Shared>,
    source: SourcePtr,
    gpu: Option<Arc<crate::gpu_view::GpuView>>,
) {
    crate::apply_threads(cfg.threads);
    shared.step(1);
    let full_name = format!(
        "{} ({})",
        idn_open_protocol::discovery::hostname(),
        cfg.receiver_name
    );
    let net = crate::net_config(
        &cfg.net,
        &full_name,
        idn_open_protocol::trust::DeviceRole::Input,
    );
    shared.step(2);
    let mut shq = ShqDecode::new(&cfg);
    let Some(input) = open_input(&cfg, &net, gpu.as_deref(), shq.recon.on_gpu(), &shared) else {
        return;
    };
    log(
        ffi::LOG_INFO,
        &format!("source {:?}: receiving as {full_name}", cfg.source),
    );
    let cx = Ctx {
        cfg: &cfg,
        shared: &shared,
        source,
        gpu: gpu.as_deref(),
        input: &input,
    };
    let mut seen = Receiving::new();
    while !shared.stop.load(Ordering::Relaxed) {
        seen.report_holds(&cfg);
        if shared.tally_changed.swap(false, Ordering::Relaxed) {
            input.set_tally(
                shared.program.load(Ordering::Relaxed),
                shared.preview.load(Ordering::Relaxed),
            );
        }
        shared.step(3);
        let Some(ev) = input.recv(Duration::from_millis(100)) else {
            continue;
        };
        match ev {
            InputEvent::Video(v) => seen.video(&cx, &mut shq, v),
            InputEvent::Audio(a) => audio(&a, &shared, source),
            InputEvent::State(idn_open_protocol::input::ConnectionState::Lost(_)) => {
                seen.timing_said = false;
            }
            InputEvent::Error(e) => log(ffi::LOG_WARNING, &format!("source {:?}: {e}", cfg.source)),
            InputEvent::Log(m) => log(ffi::LOG_INFO, &format!("source {:?}: {m}", cfg.source)),
            _ => {}
        }
    }
    let st = input.stats();
    log(
        ffi::LOG_INFO,
        &format!(
            "source {:?}: stopped after {} pictures, {} audio blocks, {} errors, {} keyframes received, {} asked for, {} pictures discarded waiting for one",
            cfg.source,
            st.video,
            st.audio,
            st.video_errors,
            st.hx_keyframes,
            st.hx_key_requests,
            st.hx_discarded
        ),
    );
    shared.step(7);
    drop(input);
}

/// The source's input. Tried again while it can't open (only its local ports can fail,
/// which can pass: the source stayed empty until its settings changed before), 1 s after
/// the first try and twice as long each time, up to `IDN_INPUT_OPEN_RETRY_S` (default
/// 30 s; the switch read at the first failure). `coefficients`: SpeedHQ read only as far
/// as its coefficients, for the GPU's inverse DCT. `None`: the source was stopped first.
fn open_input(
    cfg: &Settings,
    net: &crate::NetConfig,
    gpu: Option<&crate::gpu_view::GpuView>,
    coefficients: bool,
    shared: &Shared,
) -> Option<Input> {
    let open = || {
        Input::open(InputConfig {
            receiver_name: cfg.receiver_name.clone(),
            low_bandwidth: cfg.low,
            discovery_server: net.server.clone(),
            secure: net.secure.clone(),
            link: net.link.clone(),
            reconnect: true,
            // Compressed pictures (NDI|HX, or codec/1 from IDN senders that offer it) are
            // decoded for OBS; without a decoder they would never reach it.
            codec: Some(idn_open_protocol::codec::CodecInput::new(
                crate::ffmpeg_decoding(cfg.decoder),
                cfg.codec_use,
            )),
            parallel_decode: cfg.parallel_decode,
            // The GPU source: SpeedHQ decoded to samples (uploaded), not coefficients
            // read back.
            coefficients: coefficients && gpu.is_none(),
            // Its GPU: a source on this machine's pictures there (§E.27).
            gpu: gpu.map(|g| g.hand.clone()),
            // What it is, in its health reports: the source lists OBS as a program among
            // who listens (idn-routing.md §A.16).
            kind: Some(idn_open_protocol::node::routing::ReceiverKind::Program),
            ..InputConfig::new(&cfg.source)
        })
    };
    let mut wait: Option<idn_common::backoff::Backoff> = None;
    let mut said = false;
    loop {
        match open() {
            Ok(i) => return Some(i),
            Err(e) => {
                if !said {
                    log(
                        ffi::LOG_WARNING,
                        &format!("source {:?}: {e} (trying again)", cfg.source),
                    );
                    said = true;
                }
                let backoff = wait.get_or_insert_with(|| {
                    idn_common::backoff::Backoff::new(
                        Duration::from_secs(1),
                        crate::input_retry_max(),
                    )
                });
                let until = Instant::now() + backoff.next();
                while Instant::now() < until {
                    if shared.stop.load(Ordering::Relaxed) {
                        return None;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
    }
}

/// What the receiving thread works with: its settings, the source's shared state, OBS's
/// source, the GPU view ("IDN Source (GPU)"; `None` for "IDN Source") and the input.
struct Ctx<'a> {
    cfg: &'a Settings,
    shared: &'a Shared,
    source: SourcePtr,
    gpu: Option<&'a crate::gpu_view::GpuView>,
    input: &'a Input,
}

/// SpeedHQ on the GPU (perf queue 2b): the input reads the bitstream as far as the
/// coefficients, the GPU does the inverse DCT and the samples are read back for OBS; or
/// the CPU's own decoder, on every core. Which: the source's setting (`shq_decode`:
/// automatic, GPU or CPU); automatic is a short trial on the source's own pictures, the
/// GPU first ([`crate::shq_choice`]). Automatic never tries the GPU when decoding is set
/// to software (here or on the machine). `IDN_OBS_SHQ_GPU=off` or `on` overrides the
/// setting (CPU, GPU); `IDN_GPU_IDCT=f32` or `f64` fixes the GPU's arithmetic.
struct ShqDecode {
    /// The measured choice between the GPU and the CPU decoder.
    choice: Choice,
    /// The GPU's reconstruction: a too-large picture on the CPU alone (K7-6); every one
    /// once the GPU fails.
    recon: idn_shq_gpu::OrCpu,
    /// The GPU (the plugin's one device, the GPU views' too), if one is used.
    gpu: Option<Arc<idn_shq_gpu::Gpu>>,
}

/// A picture's samples made here from its coefficients, and what that took.
struct Remade {
    /// The samples, when the picture came as coefficients.
    picture: Option<Picture>,
    /// The GPU's time for it, seconds (`None`: made on the CPU, or nothing made).
    gpu_secs: Option<f64>,
    /// This thread's CPU time for it.
    cpu: Duration,
    /// Where it was made.
    decoded: Mode,
}

impl ShqDecode {
    /// The choice for `cfg`'s setting (and the switches), its GPU found, said in the log.
    fn new(cfg: &Settings) -> Self {
        let forced = idn_common::switches::value("IDN_OBS_SHQ_GPU")
            .and_then(|v| idn_common::text::parse_on_off(&v));
        let prefer = match forced {
            Some(false) => Prefer::Cpu,
            Some(true) => Prefer::Gpu,
            _ if cfg.shq == Prefer::Auto
                && crate::ffmpeg_decoding(cfg.decoder).decoding()
                    == idn_ffmpeg::DecoderChoice::Software =>
            {
                Prefer::Cpu
            }
            _ => cfg.shq,
        };
        let gpu = (prefer != Prefer::Cpu)
            .then(crate::gpu_view::shq_gpu)
            .flatten();
        let choice = choice(candidates(
            prefer,
            gpu.as_ref().map(|g| g.has_f64),
            Precision::from_switch(),
        ));
        if let Some(g) = &gpu {
            log(
                ffi::LOG_INFO,
                &format!(
                    "source {:?}: SpeedHQ: {} the GPU, {}{}{}",
                    cfg.source,
                    if prefer == Prefer::Gpu {
                        "set to"
                    } else {
                        "trying"
                    },
                    g.name,
                    if g.has_f64 { " (f64, f32)" } else { " (f32)" },
                    if prefer == Prefer::Gpu {
                        ""
                    } else {
                        ", against the CPU decoder"
                    }
                ),
            );
        } else if prefer == Prefer::Gpu {
            log(
                ffi::LOG_WARNING,
                &format!(
                    "source {:?}: SpeedHQ set to the GPU, but there is no usable GPU: the CPU decoder",
                    cfg.source
                ),
            );
        }
        let mut s = ShqDecode {
            recon: idn_shq_gpu::OrCpu::new(None),
            choice,
            gpu,
        };
        if let Mode::Gpu(p) = s.choice.mode {
            s.recon = idn_shq_gpu::OrCpu::new(s.new_recon(p));
        }
        s
    }

    /// A reconstructor on the GPU in arithmetic `p`; `None` without a GPU.
    fn new_recon(&self, p: Precision) -> Option<idn_shq_gpu::Reconstructor> {
        self.gpu
            .clone()
            .map(|g| idn_shq_gpu::Reconstructor::with_precision(g, p))
    }

    /// Coefficients (SpeedHQ for the GPU): the samples, read back, in step (the GPU's
    /// time and this thread's CPU for it go to the choice). Pictures still on their way
    /// after a switch to the CPU decoder, and every picture once the GPU has failed, are
    /// reconstructed on the CPU here; a GPU that fails is left for good (said in the log,
    /// the input asked for samples), a picture too large for it goes to the CPU alone.
    fn rebuild(&mut self, cx: &Ctx, pic: &Picture) -> Remade {
        let (mut gpu_secs, mut cpu) = (None, Duration::ZERO);
        let picture = pic.coefficients.as_ref().map(|c| {
            let (t, c0) = (Instant::now(), idn_open_protocol::thread_cpu_time());
            let p = match self.recon.reconstruct(c) {
                Some(p) => {
                    gpu_secs = Some(t.elapsed().as_secs_f64());
                    p
                }
                None => idn_open_protocol::shq::reconstruct(c),
            };
            cpu = idn_open_protocol::thread_cpu_time().saturating_sub(c0);
            p
        });
        let decoded = match (gpu_secs, self.recon.reconstructor()) {
            (Some(_), Some(r)) => Mode::Gpu(r.precision()),
            _ => Mode::Cpu,
        };
        if let Some(n) = self.recon.take_note() {
            log(
                ffi::LOG_WARNING,
                &format!("source {:?}: {}", cx.cfg.source, n.line()),
            );
            if n.gpu_gone() {
                self.choice.gpu_failed();
                cx.input.set_coefficients(false);
            }
        }
        Remade {
            picture,
            gpu_secs,
            cpu,
            decoded,
        }
    }

    /// A SpeedHQ picture decoded here (not by compressed video's decoder) and handed to
    /// OBS (`hold`: ms since it arrived): to the choice between the GPU and the CPU
    /// decoder, which may switch.
    fn step(&mut self, cx: &Ctx, v: &VideoIn, (w, h): (u32, u32), made: &Remade, hold: f32) {
        let period = v.header.frame_rate_d.max(1) as f64 / v.header.frame_rate_n.max(1) as f64;
        let step = self.choice.picture(
            (v.header.fourcc, w, h),
            made.decoded,
            v.decode_cpu + made.cpu,
            made.gpu_secs,
            hold,
            period,
        );
        if let Some(line) = step.log {
            log(
                ffi::LOG_INFO,
                &format!("source {:?}: {line}", cx.cfg.source),
            );
        }
        match step.switch {
            Some(Mode::Gpu(p)) => {
                if self.recon.reconstructor().map(|r| r.precision()) != Some(p) {
                    let r = self.new_recon(p);
                    self.recon.set(r);
                }
                cx.input.set_coefficients(true);
            }
            // (The reconstructor stays for pictures still on their way.)
            Some(Mode::Cpu) => cx.input.set_coefficients(false),
            None => {}
        }
    }
}

/// What OBS is handed for one picture: its plane layout, colour space, range and
/// transfer, and whether the picture was tone-mapped here into RGBA.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FrameFormat {
    format: ffi::video_format,
    cs: ffi::video_colorspace,
    range: ffi::video_range_type,
    trc: ffi::video_trc,
    /// Tone-mapped here: OBS gets the RGBA picture, not the planes.
    tonemapped: bool,
}

/// How picture `pic`, whose source announced `color` (§3.10.4, §7.1.2), goes to OBS: no
/// OBS call, so it can be tested on its own. PQ/HLG pictures go to OBS as HDR (on an SDR
/// canvas it tone-maps them itself, with its SDR White Level setting), unless
/// `tone_map_white` gives the SDR white (nits) to tone-map them here with: then the
/// library's tone map (PQ/HLG → linear → SDR white → BT.709 → sRGB) writes plain
/// full-range RGBA into `rgba` (its buffer kept from one picture to the next), so the
/// picture is right whatever OBS's own HDR settings say (OBS's conversion left an 80 nit
/// white at Y 177 even at a matching white level).
fn frame_for(
    pic: &Picture,
    color: &ColorInfo,
    tone_map_white: Option<u32>,
    rgba: &mut Vec<u8>,
) -> FrameFormat {
    let format = match (pic.fourcc, pic.planes.len()) {
        (Fourcc::Shq0, _) => ffi::video_format_VIDEO_FORMAT_I420,
        (Fourcc::Shq2, 3) => ffi::video_format_VIDEO_FORMAT_I422,
        (Fourcc::Shq4, 3) => ffi::video_format_VIDEO_FORMAT_I444,
        (Fourcc::Shq7, _) | (Fourcc::Shq2, _) => ffi::video_format_VIDEO_FORMAT_I42A,
        (_, 4) => ffi::video_format_VIDEO_FORMAT_YUVA,
        _ => ffi::video_format_VIDEO_FORMAT_I444,
    };
    let (cs, trc) = match color.transfer.as_str() {
        "bt_2100_pq" => (
            ffi::video_colorspace_VIDEO_CS_2100_PQ,
            ffi::video_trc_VIDEO_TRC_PQ,
        ),
        "bt_2100_hlg" => (
            ffi::video_colorspace_VIDEO_CS_2100_HLG,
            ffi::video_trc_VIDEO_TRC_HLG,
        ),
        _ => (
            match color.matrix.as_str() {
                "bt_601" => ffi::video_colorspace_VIDEO_CS_601,
                _ => ffi::video_colorspace_VIDEO_CS_709,
            },
            ffi::video_trc_VIDEO_TRC_DEFAULT,
        ),
    };
    let range = if color.range == "full" {
        ffi::video_range_type_VIDEO_RANGE_FULL
    } else {
        ffi::video_range_type_VIDEO_RANGE_PARTIAL
    };
    let hdr = trc != ffi::video_trc_VIDEO_TRC_DEFAULT;
    let Some(white) = tone_map_white.filter(|_| hdr) else {
        return FrameFormat {
            format,
            cs,
            range,
            trc,
            tonemapped: false,
        };
    };
    use idn_open_protocol::color::{AlphaMode, ColorConfig, Matrix, Primaries, Transfer};
    let c = ColorConfig {
        matrix: Matrix::from_name(&color.matrix).unwrap_or(Matrix::Bt2020),
        limited: color.range != "full",
        transfer: Transfer::from_name(&color.transfer),
        primaries: Primaries::from_name(&color.primaries),
        sdr_white_nits: white as f32,
        ..Default::default()
    };
    let alpha = if pic.planes.len() == 4 {
        AlphaMode::Straight
    } else {
        AlphaMode::Opaque
    };
    idn_open_protocol::color::planes_to_rgba_into(
        &pic.planes,
        pic.width,
        pic.height,
        alpha,
        &c,
        rgba,
    );
    FrameFormat {
        format: ffi::video_format_VIDEO_FORMAT_RGBA,
        cs: ffi::video_colorspace_VIDEO_CS_SRGB,
        range: ffi::video_range_type_VIDEO_RANGE_FULL,
        trc: ffi::video_trc_VIDEO_TRC_DEFAULT,
        tonemapped: true,
    }
}

/// How the GPU source's effect tone-maps a picture of colour `color` handed over as `ff`
/// (not tone-mapped here): PQ or HLG to SDR white at `white` nits, BT.2020 primaries to
/// BT.709, as the library's tone map on the CPU; `None` for SDR (drawn as it is).
fn gpu_tone_map(
    color: &ColorInfo,
    ff: FrameFormat,
    white: u32,
) -> Option<crate::gpu_view::ToneMap> {
    let hlg = match ff.trc {
        ffi::video_trc_VIDEO_TRC_PQ => false,
        ffi::video_trc_VIDEO_TRC_HLG => true,
        _ => return None,
    };
    Some(crate::gpu_view::ToneMap {
        hlg,
        white: white as f32,
        wide: matches!(color.primaries.as_str(), "bt_2020" | "bt_2100"),
    })
}

/// What the receiving thread keeps from one picture to the next.
struct Receiving {
    /// OBS's colour matrix and ranges for the colour space last handed over.
    matrix: [f32; 16],
    range_min: [f32; 3],
    range_max: [f32; 3],
    /// That colour space and range (OBS asked for its parameters again on a change).
    last_color: Option<(ffi::video_colorspace, ffi::video_range_type)>,
    /// What arrives, logged once and on change: the wire format tells whether an IDN
    /// sender's codec/1 or an HX stream is in use (H264/HEVC) or SpeedHQ (SHQ2…).
    /// (Compared as its parts: not a string formatted for every picture.)
    last_desc: Option<([u8; 4], u32, u32, u32, u32, &'static str)>,
    /// The tone-mapped RGBA picture, its buffer kept from one picture to the next (33 MB
    /// at 2160p).
    rgba: Vec<u8>,
    /// The GPU source's last complaint (said once).
    gpu_err: Option<String>,
    /// Hold-back from a picture's arrival (compressed or not) to its hand-over to OBS:
    /// the decoder's and the worker's share of the latency, logged every 10 s.
    holds: Vec<f32>,
    hold_report: Instant,
    /// Sample levels of every 300th picture, reported with the hold-back line: tells
    /// whether the planes handed to OBS are limited (Y 16–235) or full range.
    n_pics: u64,
    last_levels: Option<String>,
    /// The timing said for this session (again after a reconnect).
    timing_said: bool,
}

impl Receiving {
    fn new() -> Self {
        Receiving {
            matrix: [0f32; 16],
            range_min: [0f32; 3],
            range_max: [0f32; 3],
            last_color: None,
            last_desc: None,
            rgba: Vec::new(),
            gpu_err: None,
            holds: Vec::new(),
            hold_report: Instant::now(),
            n_pics: 0,
            last_levels: None,
            timing_said: false,
        }
    }

    /// Every 10 s: the pictures handed over and their hold-back (median, max), with the
    /// last sample levels taken.
    fn report_holds(&mut self, cfg: &Settings) {
        if self.hold_report.elapsed() < Duration::from_secs(10) || self.holds.is_empty() {
            return;
        }
        let holds = &mut self.holds;
        holds.sort_by(|a, b| a.total_cmp(b));
        log(
            ffi::LOG_INFO,
            &format!(
                "source {:?}: {} pictures in 10 s, arrival-to-OBS hold-back median {:.1} ms, max {:.1} ms{}",
                cfg.source,
                holds.len(),
                holds[holds.len() / 2],
                holds[holds.len() - 1],
                self.last_levels
                    .take()
                    .map(|l| format!("; {l}"))
                    .unwrap_or_default()
            ),
        );
        holds.clear();
        self.hold_report = Instant::now();
    }

    /// One picture: made from its coefficients if it came so, described in the log
    /// when its format or colour changes, then into the GPU view's textures, or handed
    /// to OBS (and the SpeedHQ choice told).
    fn video(&mut self, cx: &Ctx, shq: &mut ShqDecode, v: VideoIn) {
        self.say_timing(cx.cfg);
        let made = shq.rebuild(cx, &v.picture);
        let pic = made.picture.as_ref().unwrap_or(&v.picture);
        let (w, h) = (pic.width as u32, pic.height as u32);
        cx.shared.width.store(w, Ordering::Relaxed);
        cx.shared.height.store(h, Ordering::Relaxed);
        self.say_format(cx.cfg, &v, (w, h));
        // The GPU source draws the planes as they are, an HDR picture tone-mapped in its
        // effect: nothing tone-mapped here (OBS's matrix and range then the picture's own,
        // not the RGBA's; bug run 2026-12: BT.2100 drawn as full-range sRGB, and a CPU tone
        // map of every picture thrown away).
        let tone_here = cx.cfg.hdr_in_plugin && cx.gpu.is_none();
        let ff = frame_for(
            pic,
            &v.color,
            tone_here.then_some(cx.cfg.sdr_white),
            &mut self.rgba,
        );
        self.color_parameters(cx.cfg, &v.color, pic, ff);
        self.n_pics += 1;
        if self.n_pics.is_multiple_of(300) && v.gpu.is_none() {
            self.last_levels = Some(levels(pic));
        }
        // "IDN Source (GPU)": into the textures OBS draws (copied GPU to GPU when the
        // picture is on the GPU), not handed over as samples.
        if let Some(view) = cx.gpu {
            cx.shared.step(4);
            let tone = gpu_tone_map(&v.color, ff, cx.cfg.sdr_white);
            if let Err(e) = view.put(
                pic,
                v.gpu.as_ref(),
                self.matrix,
                self.range_min,
                self.range_max,
                tone,
            ) && self.gpu_err.as_deref() != Some(e.as_str())
            {
                log(
                    ffi::LOG_WARNING,
                    &format!("source {:?}: {e}", cx.cfg.source),
                );
                self.gpu_err = Some(e);
            }
        } else {
            self.hand_over(cx, &v, pic, ff);
            let hold = v.received.elapsed().as_secs_f32() * 1e3;
            self.holds.push(hold);
            if v.header.fourcc.starts_with(b"SHQ") {
                shq.step(cx, &v, (w, h), &made, hold);
            }
        }
        // Its memory back to the decoder for the next picture, and a picture read back
        // from the GPU to its reconstructor.
        v.picture.recycle();
        if let Some(p) = made.picture {
            shq.recon.recycle(p);
        }
    }

    /// The timing in use, said once a session.
    fn say_timing(&mut self, cfg: &Settings) {
        if self.timing_said {
            return;
        }
        self.timing_said = true;
        let (buffered, why) = match cfg.timing {
            Timing::Auto => (true, "automatic"),
            Timing::Buffered => (true, "as set"),
            Timing::Unbuffered => (false, "as set"),
        };
        log(
            ffi::LOG_INFO,
            &format!(
                "source {:?}: {} timing ({why})",
                cfg.source,
                if buffered { "buffered" } else { "unbuffered" },
            ),
        );
    }

    /// The picture's wire format, size and rate, said when they change.
    fn say_format(&mut self, cfg: &Settings, v: &VideoIn, (w, h): (u32, u32)) {
        let desc = (
            v.header.fourcc,
            w,
            h,
            v.header.frame_rate_n,
            v.header.frame_rate_d,
            v.via,
        );
        if self.last_desc == Some(desc) {
            return;
        }
        log(
            ffi::LOG_INFO,
            &format!(
                "source {:?}: video {} {w}x{h} {}/{} via {}",
                cfg.source,
                String::from_utf8_lossy(&v.header.fourcc).trim(),
                v.header.frame_rate_n,
                v.header.frame_rate_d,
                v.via
            ),
        );
        self.last_desc = Some(desc);
    }

    /// OBS's colour matrix and ranges for `ff`'s colour space and range, asked of OBS
    /// when they change, and said in the log with what the source announced.
    fn color_parameters(
        &mut self,
        cfg: &Settings,
        color: &ColorInfo,
        pic: &Picture,
        ff: FrameFormat,
    ) {
        if self.last_color == Some((ff.cs, ff.range)) {
            return;
        }
        let note = tonemap_note(&color.transfer, cfg.sdr_white);
        // SAFETY: room for the 16 floats and the two sets of 3 it writes.
        unsafe {
            ffi::video_format_get_parameters(
                ff.cs,
                ff.range,
                self.matrix.as_mut_ptr(),
                self.range_min.as_mut_ptr(),
                self.range_max.as_mut_ptr(),
            );
        }
        self.last_color = Some((ff.cs, ff.range));
        log(
            ffi::LOG_INFO,
            &format!(
                "source {:?}: handing OBS {} as {}, {} range (source says primaries {}, transfer {}, matrix {}, range {}); first picture {}",
                cfg.source,
                format_name(ff.format),
                match ff.cs {
                    ffi::video_colorspace_VIDEO_CS_601 => "BT.601",
                    ffi::video_colorspace_VIDEO_CS_2100_PQ =>
                        "BT.2100 PQ (HDR; OBS tone-maps with its SDR White Level)",
                    ffi::video_colorspace_VIDEO_CS_2100_HLG =>
                        "BT.2100 HLG (HDR; OBS tone-maps with its SDR White Level)",
                    ffi::video_colorspace_VIDEO_CS_SRGB => note.as_str(),
                    _ => "BT.709",
                },
                if ff.range == ffi::video_range_type_VIDEO_RANGE_FULL {
                    "full"
                } else {
                    "limited"
                },
                color.primaries,
                color.transfer,
                color.matrix,
                color.range,
                levels(pic)
            ),
        );
    }

    /// The picture handed to OBS as samples: its planes, or the RGBA it was tone-mapped
    /// into. OBS copies them before returning.
    fn hand_over(&self, cx: &Ctx, v: &VideoIn, pic: &Picture, ff: FrameFormat) {
        let (w, h) = (pic.width as u32, pic.height as u32);
        let mut frame = ffi::obs_source_frame {
            width: w,
            height: h,
            // IDN: 100 ns since the epoch; OBS: nanoseconds, any base.
            timestamp: (v.header.timestamp.max(0) as u64).saturating_mul(100),
            format: ff.format,
            color_matrix: self.matrix,
            full_range: ff.range == ffi::video_range_type_VIDEO_RANGE_FULL,
            color_range_min: self.range_min,
            color_range_max: self.range_max,
            trc: ff.trc as u8,
            ..Default::default()
        };
        if ff.tonemapped {
            frame.data[0] = self.rgba.as_ptr() as *mut u8;
            frame.linesize[0] = w * 4;
        } else {
            for (i, p) in pic
                .planes
                .iter()
                .take(ffi::MAX_AV_PLANES as usize)
                .enumerate()
            {
                frame.data[i] = p.data.as_ptr() as *mut u8;
                frame.linesize[i] = p.width as u32;
            }
        }
        cx.shared.step(4);
        // SAFETY: the source lives until `destroy`, which joins this thread first; the
        // planes (or the RGBA picture) are sized as `ff.format`, chosen from the
        // picture's layout, and outlive the call.
        unsafe { ffi::obs_source_output_video(cx.source.0, &frame) };
    }
}

/// A block of sound handed to OBS: its channels in OBS's speaker layout for their count.
fn audio(a: &AudioIn, shared: &Shared, source: SourcePtr) {
    let n = a.channels.len();
    if n == 0 || a.channels[0].is_empty() {
        return;
    }
    let speakers = match n {
        1 => ffi::speaker_layout_SPEAKERS_MONO,
        2 => ffi::speaker_layout_SPEAKERS_STEREO,
        3 => ffi::speaker_layout_SPEAKERS_2POINT1,
        4 => ffi::speaker_layout_SPEAKERS_4POINT0,
        5 => ffi::speaker_layout_SPEAKERS_4POINT1,
        6 => ffi::speaker_layout_SPEAKERS_5POINT1,
        8 => ffi::speaker_layout_SPEAKERS_7POINT1,
        _ => ffi::speaker_layout_SPEAKERS_STEREO,
    };
    // The shortest channel's length: OBS reads that many from every one.
    let mut audio = ffi::obs_source_audio {
        frames: a.channels.iter().map(Vec::len).min().unwrap_or(0) as u32,
        speakers,
        format: ffi::audio_format_AUDIO_FORMAT_FLOAT_PLANAR,
        samples_per_sec: a.header.sample_rate,
        timestamp: (a.header.timestamp.max(0) as u64).saturating_mul(100),
        ..Default::default()
    };
    let take = if speakers == ffi::speaker_layout_SPEAKERS_STEREO {
        n.min(2)
    } else {
        n
    };
    for (i, ch) in a
        .channels
        .iter()
        .take(take.min(ffi::MAX_AV_PLANES as usize))
        .enumerate()
    {
        audio.data[i] = ch.as_ptr() as *const u8;
    }
    shared.step(5);
    // SAFETY: the source as above; one plane per channel the layout reads, each at least
    // `frames` long, alive through the call.
    unsafe { ffi::obs_source_output_audio(source.0, &audio) };
}

/// OBS's name for a plane layout the plugin hands over.
fn format_name(f: ffi::video_format) -> &'static str {
    match f {
        ffi::video_format_VIDEO_FORMAT_I420 => "I420",
        ffi::video_format_VIDEO_FORMAT_I422 => "I422",
        ffi::video_format_VIDEO_FORMAT_I444 => "I444",
        ffi::video_format_VIDEO_FORMAT_I42A => "I42A",
        ffi::video_format_VIDEO_FORMAT_YUVA => "YUVA",
        ffi::video_format_VIDEO_FORMAT_RGBA => "RGBA",
        _ => "other",
    }
}

/// The log's description of an HDR frame converted in the plugin.
fn tonemap_note(transfer: &str, white: u32) -> String {
    format!(
        "sRGB, tone-mapped here from {} with SDR white {} nits",
        if transfer == "bt_2100_hlg" {
            "BT.2100 HLG"
        } else {
            "BT.2100 PQ"
        },
        white
    )
}

/// Min/max of the Y plane and of the chroma planes: limited-range video stays within
/// 16–235 (Y) and 16–240 (Cb/Cr); full range reaches 0 and 255.
fn levels(pic: &Picture) -> String {
    let span = |d: &[u8]| {
        d.iter()
            .fold((255u8, 0u8), |(lo, hi), &v| (lo.min(v), hi.max(v)))
    };
    let mut out = String::from("levels");
    for (name, p) in ["Y", "Cb", "Cr", "A"].iter().zip(pic.planes.iter()) {
        let (lo, hi) = span(&p.data);
        out.push_str(&format!(" {name} {lo}-{hi}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_open_protocol::shq::{Format, Plane};

    /// A 4×2 picture of `planes` full-size planes (mid grey).
    fn picture(fourcc: Fourcc, planes: usize) -> Picture {
        let (width, height) = (4, 2);
        Picture {
            fourcc,
            width,
            height,
            format: Format::New,
            quality: 90,
            short_dc: false,
            high_precision: false,
            planes: (0..planes)
                .map(|_| Plane {
                    width,
                    height,
                    data: vec![128; width * height],
                })
                .collect(),
            precise: None,
            coefficients: None,
        }
    }

    fn color(transfer: &str, matrix: &str, range: &str) -> ColorInfo {
        ColorInfo {
            transfer: transfer.into(),
            matrix: matrix.into(),
            range: range.into(),
            ..ColorInfo::default()
        }
    }

    /// Each picture layout goes to OBS in the plane layout it is in.
    #[test]
    fn plane_layouts_for_obs() {
        let sdr = ColorInfo::default();
        let mut rgba = Vec::new();
        for (fourcc, planes, want) in [
            (Fourcc::Shq0, 3, ffi::video_format_VIDEO_FORMAT_I420),
            (Fourcc::Shq2, 3, ffi::video_format_VIDEO_FORMAT_I422),
            (Fourcc::Shq2, 4, ffi::video_format_VIDEO_FORMAT_I42A),
            (Fourcc::Shq7, 4, ffi::video_format_VIDEO_FORMAT_I42A),
            (Fourcc::Shq4, 3, ffi::video_format_VIDEO_FORMAT_I444),
            (Fourcc::Shq9, 4, ffi::video_format_VIDEO_FORMAT_YUVA),
            (Fourcc::Shq9, 3, ffi::video_format_VIDEO_FORMAT_I444),
        ] {
            let ff = frame_for(&picture(fourcc, planes), &sdr, Some(203), &mut rgba);
            assert_eq!(ff.format, want, "{fourcc:?} with {planes} planes");
            assert!(!ff.tonemapped);
        }
        assert!(rgba.is_empty(), "an SDR picture isn't tone-mapped");
    }

    /// SDR: the colour space from the matrix, the range as announced, OBS's default
    /// transfer. HDR: as HDR for OBS's own tone map, or tone-mapped here to full-range
    /// sRGB RGBA when the source's setting says so.
    #[test]
    fn colour_space_range_and_tone_map() {
        let pic = picture(Fourcc::Shq4, 3);
        let mut rgba = Vec::new();
        let ff = frame_for(&pic, &ColorInfo::default(), None, &mut rgba);
        assert_eq!(
            (ff.cs, ff.range, ff.trc),
            (
                ffi::video_colorspace_VIDEO_CS_709,
                ffi::video_range_type_VIDEO_RANGE_PARTIAL,
                ffi::video_trc_VIDEO_TRC_DEFAULT
            )
        );
        let ff = frame_for(&pic, &color("bt_601", "bt_601", "full"), None, &mut rgba);
        assert_eq!(
            (ff.cs, ff.range),
            (
                ffi::video_colorspace_VIDEO_CS_601,
                ffi::video_range_type_VIDEO_RANGE_FULL
            )
        );
        // HDR handed to OBS as HDR.
        let pq = color("bt_2100_pq", "bt_2020", "limited");
        let ff = frame_for(&pic, &pq, None, &mut rgba);
        assert_eq!(
            ff,
            FrameFormat {
                format: ffi::video_format_VIDEO_FORMAT_I444,
                cs: ffi::video_colorspace_VIDEO_CS_2100_PQ,
                range: ffi::video_range_type_VIDEO_RANGE_PARTIAL,
                trc: ffi::video_trc_VIDEO_TRC_PQ,
                tonemapped: false,
            }
        );
        assert!(rgba.is_empty());
        let hlg = color("bt_2100_hlg", "bt_2020", "limited");
        let ff = frame_for(&pic, &hlg, None, &mut rgba);
        assert_eq!(
            (ff.cs, ff.trc),
            (
                ffi::video_colorspace_VIDEO_CS_2100_HLG,
                ffi::video_trc_VIDEO_TRC_HLG
            )
        );
        // HDR tone-mapped here.
        for hdr in [&pq, &hlg] {
            let ff = frame_for(&pic, hdr, Some(203), &mut rgba);
            assert_eq!(
                ff,
                FrameFormat {
                    format: ffi::video_format_VIDEO_FORMAT_RGBA,
                    cs: ffi::video_colorspace_VIDEO_CS_SRGB,
                    range: ffi::video_range_type_VIDEO_RANGE_FULL,
                    trc: ffi::video_trc_VIDEO_TRC_DEFAULT,
                    tonemapped: true,
                }
            );
            assert_eq!(rgba.len(), pic.width * pic.height * 4);
        }
    }

    /// The GPU source: an HDR picture goes to its effect as the picture's own colour space
    /// and range (nothing tone-mapped on the CPU), with the effect's tone map for its
    /// transfer and primaries; SDR is drawn as it is.
    #[test]
    fn the_gpu_source_tone_maps_in_its_effect() {
        let pic = picture(Fourcc::Shq4, 3);
        let mut rgba = Vec::new();
        let pq = ColorInfo {
            primaries: "bt_2020".into(),
            ..color("bt_2100_pq", "bt_2020", "limited")
        };
        let ff = frame_for(&pic, &pq, None, &mut rgba);
        assert!(!ff.tonemapped && rgba.is_empty());
        assert_eq!(
            gpu_tone_map(&pq, ff, 203),
            Some(crate::gpu_view::ToneMap {
                hlg: false,
                white: 203.0,
                wide: true,
            })
        );
        let hlg = color("bt_2100_hlg", "bt_2020", "limited");
        let ff = frame_for(&pic, &hlg, None, &mut rgba);
        let t = gpu_tone_map(&hlg, ff, 100).unwrap();
        assert!(t.hlg && t.white == 100.0);
        let sdr = ColorInfo::default();
        let ff = frame_for(&pic, &sdr, None, &mut rgba);
        assert_eq!(gpu_tone_map(&sdr, ff, 203), None);
    }
}
