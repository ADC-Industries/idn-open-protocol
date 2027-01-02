//! A source's two threads: the one that receives hands the host its sound and sends the
//! tally back; the other works on the pictures and hands them over. And the notes they log
//! (formats, tone mapping, levels).

use super::pictures::Pictures;
use super::*;
use crate::frame::{
    ColorSpace, MAX_PLANES, PlaneRef, Range, frame_for, gpu_tone_map, levels, timestamp_ns,
    tonemap_note,
};
use crate::settings::Timing;
use crate::shq_choice::{Choice, Mode, Prefer, candidates, choice};
use crate::{info, warn};
use idn_open_protocol::ext::ColorInfo;
use idn_open_protocol::input::{AudioIn, Input, InputConfig, InputEvent, VideoIn};
use idn_shq_gpu::idct::Precision;
use std::time::Instant;

/// The picture thread, which starts the receiving one ([`take_in`]) and ends after it: one
/// `Input` for the settings' lifetime, pictures handed to the host as they come.
pub(super) fn receive(cfg: SourceSettings, shared: Arc<Shared>, mut sink: Box<dyn SourceSink>) {
    crate::apply_threads(cfg.threads);
    shared.step(1);
    let full_name = idn_open_protocol::discovery::full_name(
        &idn_open_protocol::discovery::hostname(),
        &cfg.receiver_name,
    );
    let net = crate::net_config(
        &cfg.net,
        &full_name,
        idn_open_protocol::trust::DeviceRole::Input,
    )
    .unwrap_or_else(|e| {
        // A source sends no pictures or sound: it receives without waiting (whether its
        // sender gives an unencrypted receiver anything is the sender's to say), with the
        // passphrase if that much can be used.
        if let crate::NoNet::Wrong(why) = &e {
            warn(&format!("source {:?}: {why}; not used", cfg.source));
        }
        let p = cfg.net.passphrase.as_deref();
        crate::NetConfig {
            secure: p.and_then(|p| idn_open_protocol::secure::SecureConfig::new(p).ok()),
            link: None,
            server: cfg.net.server.clone(),
        }
    });
    shared.step(2);
    let gpu = sink.gpu();
    let mut shq = ShqDecode::new(&cfg);
    let Some(input) = open_input(&cfg, &net, gpu.as_ref(), shq.recon.on_gpu(), &shared) else {
        return;
    };
    info(&format!(
        "source {:?}: receiving as {full_name}",
        cfg.source
    ));
    let cx = Ctx {
        cfg: &cfg,
        shared: &shared,
        gpu: gpu.is_some(),
        input: &input,
    };
    let mut sound = sink.sound();
    let pictures = Pictures::new();
    std::thread::scope(|s| {
        let _ends = pictures.until_end();
        let taking = std::thread::Builder::new()
            .name("idn-kit-receive".into())
            .spawn_scoped(s, || take_in(&cx, &pictures, &mut *sound));
        if let Err(e) = taking {
            warn(&format!(
                "source {:?}: its receiving thread: {e}",
                cfg.source
            ));
            return;
        }
        let mut seen = Receiving::new();
        while !shared.stop.load(Ordering::Relaxed) && !pictures.ended() {
            seen.report_holds(&cfg);
            shared.step(3);
            let next = pictures.next(Duration::from_millis(100));
            if pictures.take_lost() {
                seen.timing_said = false;
            }
            if let Some(v) = next {
                seen.video(&cx, &mut shq, &mut *sink, v);
            }
        }
    });
    let left_out = pictures.dropped();
    drop(pictures);
    let st = input.stats();
    info(&format!(
        "source {:?}: stopped after {} pictures ({left_out} left out, the host being behind), {} audio blocks, {} errors, {} keyframes received, {} asked for, {} pictures discarded waiting for one",
        cfg.source,
        st.video,
        st.audio,
        st.video_errors,
        st.hx_keyframes,
        st.hx_key_requests,
        st.hx_discarded
    ));
    shared.step(5);
    drop(input);
}

/// The receiving thread: sound handed to the host as it comes, pictures to the picture
/// thread, tally sent when the host changes it.
fn take_in(cx: &Ctx, pictures: &Pictures<VideoIn>, sound: &mut dyn SoundSink) {
    let _ends = pictures.until_end();
    let (cfg, shared, input) = (cx.cfg, cx.shared, cx.input);
    while !shared.stop.load(Ordering::Relaxed) && !pictures.ended() {
        if shared.tally_changed.swap(false, Ordering::Relaxed) {
            input.set_tally(
                shared.program.load(Ordering::Relaxed),
                shared.preview.load(Ordering::Relaxed),
            );
        }
        let Some(ev) = input.recv(Duration::from_millis(100)) else {
            continue;
        };
        match ev {
            InputEvent::Video(v) => {
                for old in pictures.put(Instant::now(), v) {
                    // (Its memory back to the decoder.)
                    old.picture.recycle();
                }
            }
            InputEvent::Audio(a) => audio(&a, shared, sound),
            InputEvent::State(idn_open_protocol::input::ConnectionState::Lost(_)) => {
                pictures.session_lost();
            }
            InputEvent::Error(e) => warn(&format!("source {:?}: {e}", cfg.source)),
            InputEvent::Networks { text, .. } => info(&format!("source {:?}: {text}", cfg.source)),
            InputEvent::Log(m) => info(&format!("source {:?}: {m}", cfg.source)),
            _ => {}
        }
    }
}

/// The source's input. Tried again while it can't open (the source stayed empty until its
/// settings changed before): [`idn_open_protocol::input::Reopen`]. `coefficients`: SpeedHQ read only as far
/// as its coefficients, for the GPU's inverse DCT. `gpu`: the host's device, for a host
/// that draws from GPU textures. `None`: the source was stopped first.
fn open_input(
    cfg: &SourceSettings,
    net: &crate::NetConfig,
    gpu: Option<&GpuHandIn>,
    coefficients: bool,
    shared: &Shared,
) -> Option<Input> {
    let make = || InputConfig {
        receiver_name: cfg.receiver_name.clone(),
        low_bandwidth: cfg.low,
        discovery_server: net.server.clone(),
        mdns_fallback: cfg.mdns_fallback.into(),
        secure: net.secure.clone(),
        link: net.link.clone(),
        reconnect: true,
        // Compressed pictures (NDI|HX, or codec/1 from IDN senders that offer it) are
        // decoded for the host; without a decoder they would never reach it.
        codec: Some(idn_open_protocol::codec::CodecInput::new(
            crate::ffmpeg_decoding(cfg.decoder),
            cfg.codec_use,
        )),
        parallel_decode: cfg.parallel_decode,
        // A host drawing from GPU textures: SpeedHQ decoded to samples (uploaded),
        // not coefficients read back.
        coefficients: coefficients && gpu.is_none(),
        // Its GPU: a source on this machine's pictures there (§E.27).
        gpu: gpu.cloned(),
        // What it is, in its health reports: the source lists the host as a program
        // among who listens (idn-routing.md §A.16).
        kind: Some(idn_open_protocol::node::routing::ReceiverKind::Program),
        ..InputConfig::new(&cfg.source)
    };
    let stopped = || shared.stop.load(Ordering::Relaxed);
    let (input, _) = idn_open_protocol::input::open_kept(make, stopped, |e, say| {
        if say {
            warn(&format!("source {:?}: {e} (trying again)", cfg.source));
        }
    })?;
    Some(input)
}

/// What the source's threads work with: its settings, the source's shared state, whether
/// the host draws from GPU textures, and the input.
struct Ctx<'a> {
    cfg: &'a SourceSettings,
    shared: &'a Shared,
    gpu: bool,
    input: &'a Input,
}

/// SpeedHQ on the GPU: the input reads the bitstream as far as the coefficients, the GPU
/// does the inverse DCT and the samples are read back for the host; or the CPU's own
/// decoder, on every core. Which: the source's setting (`shq_decode`: automatic, GPU or
/// CPU); automatic is a short trial on the source's own pictures, the GPU first
/// ([`crate::shq_choice`]). Automatic never tries the GPU when decoding is set to
/// software (here or on the machine). `IDN_OBS_SHQ_GPU=off` or `on` overrides the setting
/// (CPU, GPU); `IDN_GPU_IDCT=f32` or `f64` fixes the GPU's arithmetic.
struct ShqDecode {
    /// The measured choice between the GPU and the CPU decoder.
    choice: Choice,
    /// The GPU's reconstruction: a too-large picture on the CPU alone; every one
    /// once the GPU fails, until it is tried again.
    recon: idn_shq_gpu::OrCpu,
    /// The GPU (the plugin's one device, the host's GPU views' too), if one is used.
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
    fn new(cfg: &SourceSettings) -> Self {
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
        let gpu = (prefer != Prefer::Cpu).then(crate::gpu::shq_gpu).flatten();
        let choice = choice(candidates(
            prefer,
            gpu.as_ref().map(|g| g.has_f64),
            Precision::from_switch(),
        ));
        if let Some(g) = &gpu {
            info(&format!(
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
            ));
        } else if prefer == Prefer::Gpu {
            warn(&format!(
                "source {:?}: SpeedHQ set to the GPU, but there is no usable GPU: the CPU decoder",
                cfg.source
            ));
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
    /// reconstructed on the CPU here; a GPU that fails is left for a while (said in the log,
    /// the input asked for samples), a picture too large for it goes to the CPU alone.
    fn rebuild(&mut self, cx: &Ctx, pic: &Picture) -> Remade {
        // Failed earlier, and its wait is over: measured against the CPU's again, from this
        // picture on (`step` asks for coefficients).
        if self.recon.try_again() {
            let to = self.choice.gpu_back().switch;
            self.switch(cx, to);
        }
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
            warn(&format!("source {:?}: {}", cx.cfg.source, n.line()));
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
    /// the host (`hold`: ms since it arrived): to the choice between the GPU and the CPU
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
            info(&format!("source {:?}: {line}", cx.cfg.source));
        }
        self.switch(cx, step.switch);
    }

    /// The choice moved `to` another way, if it did.
    fn switch(&mut self, cx: &Ctx, to: Option<Mode>) {
        match to {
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

/// What arrives, as its parts: the wire format's four letters, four numbers of its
/// shape, and a word for it.
type Arriving = ([u8; 4], u32, u32, u32, u32, &'static str);

/// What the picture thread keeps from one picture to the next.
struct Receiving {
    /// The colour space and range last handed over (said in the log on a change).
    last_color: Option<(ColorSpace, Range)>,
    /// What arrives, logged once and on change: the wire format tells whether an IDN
    /// sender's codec/1 or an HX stream is in use (H264/HEVC) or SpeedHQ (SHQ2…).
    /// (Compared as its parts: not a string formatted for every picture.)
    last_desc: Option<Arriving>,
    /// The tone-mapped RGBA picture, its buffer kept from one picture to the next (33 MB
    /// at 2160p).
    rgba: Vec<u8>,
    /// The GPU path's last complaint (said once).
    gpu_err: Option<String>,
    /// Hold-back from a picture's arrival (compressed or not) to its hand-over to the
    /// host: the decoder's and the worker's share of the latency, logged every 10 s.
    holds: Vec<f32>,
    hold_report: Instant,
    /// Sample levels of every 300th picture, reported with the hold-back line: tells
    /// whether the planes handed over are limited (Y 16–235) or full range.
    n_pics: u64,
    last_levels: Option<String>,
    /// The timing said for this session (again after a reconnect).
    timing_said: bool,
}

impl Receiving {
    fn new() -> Self {
        Receiving {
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
    fn report_holds(&mut self, cfg: &SourceSettings) {
        if self.hold_report.elapsed() < Duration::from_secs(10) || self.holds.is_empty() {
            return;
        }
        let holds = &mut self.holds;
        holds.sort_by(|a, b| a.total_cmp(b));
        info(&format!(
            "source {:?}: {} pictures in 10 s, arrival-to-{} hold-back median {:.1} ms, max {:.1} ms{}",
            cfg.source,
            holds.len(),
            crate::host().name,
            holds[holds.len() / 2],
            holds[holds.len() - 1],
            self.last_levels
                .take()
                .map(|l| format!("; {l}"))
                .unwrap_or_default()
        ));
        holds.clear();
        self.hold_report = Instant::now();
    }

    /// One picture: made from its coefficients if it came so, described in the log
    /// when its format or colour changes, then into the host's GPU textures, or handed
    /// to the host as samples (and the SpeedHQ choice told).
    fn video(&mut self, cx: &Ctx, shq: &mut ShqDecode, sink: &mut dyn SourceSink, v: VideoIn) {
        self.say_timing(cx.cfg);
        let made = shq.rebuild(cx, &v.picture);
        let pic = made.picture.as_ref().unwrap_or(&v.picture);
        let (w, h) = (pic.width as u32, pic.height as u32);
        cx.shared.width.store(w, Ordering::Relaxed);
        cx.shared.height.store(h, Ordering::Relaxed);
        self.say_format(cx.cfg, &v, (w, h));
        // A host drawing from GPU textures draws the planes as they are, an HDR picture
        // tone-mapped in its effect: nothing tone-mapped here (its matrix and range then
        // the picture's own, not the RGBA's; BT.2100 drawn as full-range sRGB, and a CPU
        // tone map of every picture thrown away).
        let tone_here = cx.cfg.hdr_in_plugin && !cx.gpu;
        let ff = frame_for(
            pic,
            &v.color,
            tone_here.then_some(cx.cfg.sdr_white),
            &mut self.rgba,
        );
        self.say_color(cx.cfg, &v.color, pic, ff);
        self.n_pics += 1;
        if self.n_pics.is_multiple_of(300) && v.gpu.is_none() {
            self.last_levels = Some(levels(pic));
        }
        // Into the host's textures (copied GPU to GPU when the picture is on the GPU),
        // not handed over as samples.
        if cx.gpu {
            cx.shared.step(4);
            let tone = gpu_tone_map(&v.color, ff, cx.cfg.sdr_white);
            if let Err(e) = sink.video_gpu(pic, v.gpu.as_ref(), ff, tone)
                && self.gpu_err.as_deref() != Some(e.as_str())
            {
                warn(&format!("source {:?}: {e}", cx.cfg.source));
                self.gpu_err = Some(e);
            }
        } else {
            self.hand_over(cx, sink, &v, pic, ff);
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
    fn say_timing(&mut self, cfg: &SourceSettings) {
        if self.timing_said {
            return;
        }
        self.timing_said = true;
        let (buffered, why) = match cfg.timing {
            Timing::Auto => (true, "automatic"),
            Timing::Buffered => (true, "as set"),
            Timing::Unbuffered => (false, "as set"),
        };
        info(&format!(
            "source {:?}: {} timing ({why})",
            cfg.source,
            if buffered { "buffered" } else { "unbuffered" },
        ));
    }

    /// The picture's wire format, size and rate, said when they change.
    fn say_format(&mut self, cfg: &SourceSettings, v: &VideoIn, (w, h): (u32, u32)) {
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
        info(&format!(
            "source {:?}: video {} {w}x{h} {}/{} via {}",
            cfg.source,
            String::from_utf8_lossy(&v.header.fourcc).trim(),
            v.header.frame_rate_n,
            v.header.frame_rate_d,
            v.via
        ));
        self.last_desc = Some(desc);
    }

    /// `ff`'s colour space and range, said in the log with what the source announced
    /// when they change.
    fn say_color(
        &mut self,
        cfg: &SourceSettings,
        color: &ColorInfo,
        pic: &Picture,
        ff: FrameFormat,
    ) {
        if self.last_color == Some((ff.cs, ff.range)) {
            return;
        }
        self.last_color = Some((ff.cs, ff.range));
        let host = crate::host().name;
        let cs = match ff.cs {
            ColorSpace::Bt601 => "BT.601".to_owned(),
            ColorSpace::Bt709 => "BT.709".to_owned(),
            ColorSpace::Bt2100Pq => format!("BT.2100 PQ (HDR; {host} tone-maps it)"),
            ColorSpace::Bt2100Hlg => format!("BT.2100 HLG (HDR; {host} tone-maps it)"),
            ColorSpace::Srgb => tonemap_note(&color.transfer, cfg.sdr_white),
        };
        info(&format!(
            "source {:?}: handing {host} {} as {cs}, {} range (source says primaries {}, transfer {}, matrix {}, range {}); first picture {}",
            cfg.source,
            ff.format.name(),
            if ff.range == Range::Full {
                "full"
            } else {
                "limited"
            },
            color.primaries,
            color.transfer,
            color.matrix,
            color.range,
            levels(pic)
        ));
    }

    /// The picture handed to the host as samples: its planes, or the RGBA it was
    /// tone-mapped into.
    fn hand_over(
        &self,
        cx: &Ctx,
        sink: &mut dyn SourceSink,
        v: &VideoIn,
        pic: &Picture,
        ff: FrameFormat,
    ) {
        let (w, h) = (pic.width as u32, pic.height as u32);
        // IDN: 100 ns since the epoch; the host: nanoseconds.
        let ts = timestamp_ns(v.header.timestamp);
        let mut planes = [PlaneRef::default(); MAX_PLANES];
        let n = if ff.tonemapped {
            planes[0] = PlaneRef {
                data: self.rgba.as_slice(),
                stride: w * 4,
            };
            1
        } else {
            for (slot, p) in planes.iter_mut().zip(pic.planes.iter()) {
                *slot = PlaneRef {
                    data: p.data.as_slice(),
                    stride: p.width as u32,
                };
            }
            pic.planes.len().min(MAX_PLANES)
        };
        let frame = VideoFrame::new(w, h, ts, ff, &planes[..n]);
        cx.shared.step(4);
        sink.video(&frame);
    }
}

/// A block of sound handed to the host.
fn audio(a: &AudioIn, shared: &Shared, sink: &mut dyn SoundSink) {
    if a.channels.is_empty() || a.channels[0].is_empty() {
        return;
    }
    let frame = AudioFrame {
        sample_rate: a.header.sample_rate,
        timestamp_ns: timestamp_ns(a.header.timestamp),
        channels: &a.channels[..],
    };
    shared.in_sound.store(true, Ordering::Relaxed);
    sink.audio(&frame);
    shared.in_sound.store(false, Ordering::Relaxed);
}
