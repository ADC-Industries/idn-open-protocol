//! Encoders: probing which work, opening them for streams and files (on the GPU where
//! the pictures are), and handing pictures in.

use super::*;

#[cfg(all(feature = "gpu", any(target_os = "linux", windows)))]
pub(crate) mod gpu;
#[cfg(all(feature = "gpu", any(target_os = "linux", windows)))]
use gpu::GpuWriter;

pub(super) fn test_config(codec: Codec) -> EncoderConfig {
    EncoderConfig {
        codec,
        width: 256,
        height: 144,
        frame_rate: (30, 1),
        bitrate: 1_000_000,
        keyframe_interval: 60,
    }
}

pub(super) fn test_picture() -> Vec<Plane> {
    let p = |w: usize, h: usize, v: u8| Plane {
        width: w,
        height: h,
        data: vec![v; w * h],
    };
    vec![p(256, 144, 64), p(128, 144, 128), p(128, 144, 128)]
}

pub(super) fn open_encoder(
    device: &Option<Arc<ffi::BufferRef>>,
    backend: Backend,
    cfg: &EncoderConfig,
) -> io::Result<Box<dyn VideoEncoder>> {
    Ok(Box::new(open_ff_encoder(device, backend, cfg, false)?))
}

/// An encoder for a muxer (gateways, R.12): parameter sets also as extradata.
pub(crate) struct MuxEncoder {
    pub encoder: Box<dyn VideoEncoder>,
    pub(super) params: Option<ffi::Params>,
}

impl MuxEncoder {
    pub fn parameters(&self) -> io::Result<ffi::Params> {
        match &self.params {
            Some(p) => ffi::Params::from_parameters(p),
            None => Err(io::Error::other("no parameters")),
        }
    }
}

/// An encoder for files and streams of an HDR program (R.24): 10 bits, HEVC (or AV1,
/// where that is the codec: H.264's GPU encoders have no 10 bits, so HEVC instead),
/// tagged BT.2100 with `transfer`.
pub(crate) fn open_encoder_for_files_hdr(
    ff: &Ffmpeg,
    cfg: &EncoderConfig,
    transfer: idn_open_protocol::color::Transfer,
) -> io::Result<MuxEncoder> {
    let mut cfg = cfg.clone();
    if cfg.codec == Codec::H264 {
        cfg.codec = Codec::Hevc;
    }
    let b = ff
        .encoders
        .iter()
        .find(|e| e.0 == cfg.codec)
        .map(|e| e.1)
        .ok_or_else(|| io::Error::other(format!("no hardware {} encoder", cfg.codec.name())))?;
    let e = open_ff_encoder_bits(&ff.device_for(b), b, &cfg, true, Some(transfer));
    ff.opened_on(b, e.is_ok());
    let e = e?;
    let params = e.enc.parameters()?;
    Ok(MuxEncoder {
        encoder: Box::new(e),
        params: Some(params),
    })
}

/// Where a file or stream output's encoder may be opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Side {
    /// The GPU's, else the CPU's.
    Any,
    /// Only the GPU's: a new rate for an encoder running there (its parameter sets
    /// stay the same kind).
    Gpu,
    /// Only the CPU's: an output already moved there stays there.
    Cpu,
}

/// [`open_encoder_for_files_on`] on [`Side::Any`].
#[cfg(test)]
pub(crate) fn open_encoder_for_files(ff: &Ffmpeg, cfg: &EncoderConfig) -> io::Result<MuxEncoder> {
    open_encoder_for_files_on(ff, cfg, Side::Any).map(|(e, _)| e)
}

/// What an encoder is opened for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Need {
    /// Parameter sets as extradata (a muxer's), not only in band.
    pub global_header: bool,
    /// The codec whatever the machine has: the CPU's even on a machine set to the GPU
    /// (site links, browser viewing, remote support: idn-node.md §N.13; a conversion a
    /// person asked for).
    pub must_have: bool,
}

/// The CPU's encoder for `codec`, where one may be used for `need`; not the backend `gpu`
/// itself.
fn cpu_encoder(ff: &Ffmpeg, codec: Codec, gpu: Option<Backend>, need: Need) -> Option<Backend> {
    ff.cpu_encoders
        .iter()
        .find(|e| e.0 == codec && Some(e.1) != gpu)
        .map(|e| e.1)
        .filter(|_| ff.cpu_fallback || need.must_have)
}

/// Whether the machine is set to encode on the CPU (§N.13).
fn set_to_cpu() -> bool {
    idn_open_protocol::node::video::machine().processor
        == Some(idn_open_protocol::node::video::Processor::Cpu)
}

/// Whether the CPU's encoder (`cpu`, where there is one) comes before any GPU's, the
/// application's own included: on a machine set to the CPU.
fn cpu_comes_first(set_to_cpu: bool, cpu: Option<Backend>) -> bool {
    set_to_cpu && cpu.is_some()
}

/// The one way every video encoder is opened (files and streams, site links, browser
/// viewing, remote support, conversions): the machine's for the codec (the GPU's), else,
/// where it has none or it won't open, the CPU's (OpenH264 or libx264, Kvazaar,
/// SVT-AV1), the CPU's only where the machine isn't set to the GPU
/// ([`Ffmpeg::cpu_fallback`]) or `need.must_have`. A machine set to the CPU (§N.13)
/// takes the CPU's first where there is one. Only on `side`; returns the encoder, its
/// backend and whether it is the CPU's. The move to the CPU is logged only for
/// [`Side::Any`].
pub(crate) fn open_video_encoder(
    ff: &Ffmpeg,
    cfg: &EncoderConfig,
    side: Side,
    need: Need,
) -> io::Result<(FfEncoder, Backend, bool)> {
    let gpu = ff.encoders.iter().find(|e| e.0 == cfg.codec).map(|e| e.1);
    let cpu = cpu_encoder(ff, cfg.codec, gpu, need);
    let cpu_first = side == Side::Cpu || (side == Side::Any && cpu_comes_first(set_to_cpu(), cpu));
    let mut failed = None;
    if !cpu_first && let Some(b) = gpu {
        let opened = open_ff_encoder(&ff.device_for(b), b, cfg, need.global_header);
        ff.opened_on(b, opened.is_ok());
        match opened {
            Ok(e) => return Ok((e, b, false)),
            Err(e) => failed = Some((b, e)),
        }
    }
    let name = cfg.codec.name();
    if side == Side::Gpu {
        return Err(failed
            .map(|f| f.1)
            .unwrap_or_else(|| io::Error::other(format!("no GPU {name} encoder here"))));
    }
    let Some(b) = cpu else {
        let none = if ff.cpu_fallback || need.must_have {
            "none on the CPU".to_owned()
        } else {
            "the machine is set to the GPU".to_owned()
        };
        return Err(io::Error::other(match failed {
            Some((g, e)) => format!("{name} on the GPU ({}): {e}; {none}", g.label()),
            None => format!("no {name} encoder here (no GPU one; {none})"),
        }));
    };
    match open_ff_encoder(&None, b, cfg, need.global_header) {
        Ok(e) => {
            if side == Side::Any {
                let why = match &failed {
                    Some((g, e)) => format!("the GPU's ({}) didn't open: {e}", g.label()),
                    None if cpu_first => "the machine is set to the CPU".to_owned(),
                    None => "no GPU encoder for it here".to_owned(),
                };
                idn_open_protocol::log::log(&format!(
                    "encoder: {name} on the CPU ({}) {}x{}: {why}",
                    b.label(),
                    cfg.width,
                    cfg.height
                ));
            }
            Ok((e, b, true))
        }
        Err(e) => {
            // A machine set to the CPU takes the CPU's first, not only: one that won't
            // open moves to the GPU's.
            if side == Side::Any
                && cpu_first
                && let Some(g) = gpu
            {
                let opened = open_ff_encoder(&ff.device_for(g), g, cfg, need.global_header);
                ff.opened_on(g, opened.is_ok());
                return match opened {
                    Ok(ge) => {
                        idn_open_protocol::log::log(&format!(
                            "encoder: {name} on the GPU ({}) {}x{}: the CPU's ({}) failed: {e}",
                            g.label(),
                            cfg.width,
                            cfg.height,
                            b.label()
                        ));
                        Ok((ge, g, false))
                    }
                    Err(ge) => Err(io::Error::other(format!(
                        "{name} on the CPU ({}): {e}; on the GPU ({}): {ge}",
                        b.label(),
                        g.label()
                    ))),
                };
            }
            Err(io::Error::other(match failed {
                Some((g, ge)) => format!(
                    "{name} on the GPU ({}): {ge}; on the CPU ({}): {e}",
                    g.label(),
                    b.label()
                ),
                None => format!("{name} on the CPU ({}): {e}", b.label()),
            }))
        }
    }
}

/// What a file or stream output needs of its encoder.
const FOR_FILES: Need = Need {
    global_header: true,
    must_have: false,
};

/// A file or stream output's encoder ([`open_video_encoder`] for a muxer): the encoder
/// and whether it is the CPU's.
pub(crate) fn open_encoder_for_files_on(
    ff: &Ffmpeg,
    cfg: &EncoderConfig,
    side: Side,
) -> io::Result<(MuxEncoder, bool)> {
    let (e, _, cpu) = open_video_encoder(ff, cfg, side, FOR_FILES)?;
    Ok((mux_encoder(e)?, cpu))
}

fn mux_encoder(e: FfEncoder) -> io::Result<MuxEncoder> {
    let params = e.enc.parameters()?;
    Ok(MuxEncoder {
        encoder: Box::new(e),
        params: Some(params),
    })
}

/// An encoder for a muxer taking pictures on the application's GPU `hand` (§E.27):
/// Windows, FFmpeg's Direct3D 12 encoder on that very device. `None` where there is
/// none (Linux: VA-API's encoder takes them already; another backend, or it fails), and on
/// a machine set to the CPU that has a CPU encoder for the codec ([`open_video_encoder`]).
#[cfg(feature = "gpu")]
pub(crate) fn open_encoder_for_files_on_gpu(
    ff: &Ffmpeg,
    cfg: &EncoderConfig,
    hand: &idn_open_protocol::gpu::GpuHandIn,
) -> Option<MuxEncoder> {
    #[cfg(windows)]
    {
        let name = match cfg.codec {
            Codec::H264 => "h264_d3d12va",
            Codec::Hevc => "hevc_d3d12va",
            Codec::Av1 => "av1_d3d12va",
            #[allow(unreachable_patterns)]
            _ => return None,
        };
        let gpu = ff.encoders.iter().find(|e| e.0 == cfg.codec).map(|e| e.1);
        let cpu = cpu_encoder(ff, cfg.codec, gpu, FOR_FILES);
        if cpu_comes_first(set_to_cpu(), cpu) {
            return None;
        }
        let hw = d3d12_gpu::device_of(hand).and_then(|d| ffi::HwDecode::d3d12_on(d).ok())?;
        let opened = ffi::Encoder::open(&ffi::EncoderParams {
            name,
            width: cfg.width,
            height: cfg.height,
            fps: cfg.frame_rate,
            bitrate: cfg.bitrate,
            gop: cfg.keyframe_interval,
            device: None,
            options: &[],
            global_header: true,
            planar: false,
            ten_bit: None,
            file: None,
            d3d12: Some(&hw.dev),
        });
        let enc = match opened {
            Ok(e) => e,
            Err(e) => {
                idn_open_protocol::log::log(&format!(
                    "{} encoder on the GPU (Direct3D 12): {e}; the usual one",
                    cfg.codec.name()
                ));
                return None;
            }
        };
        let params = enc.parameters().ok()?;
        idn_open_protocol::log::log(&format!(
            "{} encoder: Direct3D 12 on the application's GPU",
            cfg.codec.name()
        ));
        let device = Some(Arc::new(ffi::BufferRef(hw.dev.new_ref())));
        let e = FfEncoder::new(enc, cfg, device, false, false).ok()?;
        Some(MuxEncoder {
            encoder: Box::new(e),
            params: Some(params),
        })
    }
    #[cfg(not(windows))]
    {
        let _ = (ff, cfg, hand);
        None
    }
}

pub(super) fn open_ff_encoder(
    device: &Option<Arc<ffi::BufferRef>>,
    backend: Backend,
    cfg: &EncoderConfig,
    global_header: bool,
) -> io::Result<FfEncoder> {
    open_ff_encoder_bits(device, backend, cfg, global_header, None)
}

/// [`open_ff_encoder`], for 10-bit HDR pictures with `ten_bit` (R.24).
pub(super) fn open_ff_encoder_bits(
    device: &Option<Arc<ffi::BufferRef>>,
    backend: Backend,
    cfg: &EncoderConfig,
    global_header: bool,
    ten_bit: Option<idn_open_protocol::color::Transfer>,
) -> io::Result<FfEncoder> {
    // FFmpeg's Kvazaar wrapper doesn't pass on the group-of-pictures size: its intra
    // period set in its own parameters.
    let kvazaar: String;
    let mut options: Vec<(&str, &str)> = backend.options(cfg.codec, cfg.width * cfg.height);
    if let Some(o) = options.iter_mut().find(|o| o.0 == "kvazaar-params") {
        kvazaar = format!("{},period={}", o.1, cfg.keyframe_interval.max(1));
        o.1 = &kvazaar;
    }
    let enc = ffi::Encoder::open(&ffi::EncoderParams {
        name: backend.encoder_name(cfg.codec),
        width: cfg.width,
        height: cfg.height,
        fps: cfg.frame_rate,
        bitrate: cfg.bitrate,
        gop: cfg.keyframe_interval,
        device: match backend {
            Backend::Vaapi | Backend::Vulkan | Backend::NvencCuda => device.as_deref(),
            // Pictures from system memory: the drivers upload them.
            Backend::Nvenc
            | Backend::Amf
            | Backend::Qsv
            | Backend::OpenH264
            | Backend::X264
            | Backend::Kvazaar
            | Backend::SvtAv1 => None,
        },
        options: &options,
        global_header,
        // OpenH264, Kvazaar and SVT-AV1 take planar 4:2:0 only.
        planar: backend.planar(),
        ten_bit,
        file: None,
        #[cfg(all(windows, feature = "gpu"))]
        d3d12: None,
    })?;
    FfEncoder::new(
        enc,
        cfg,
        device.clone(),
        ten_bit.is_some(),
        backend.planar(),
    )
}

/// The H.264 encoders [`open_file_encoder`] takes, the first there is: libx264, else
/// libopenh264 (FFmpeg's LGPL builds, as shipped with IDN, have only that).
const FILE_H264: [Backend; 2] = [Backend::X264, Backend::OpenH264];

/// The CPU's H.264 encoder for a file made at leisure ([`open_file_encoder`]), if this
/// FFmpeg has one.
fn file_h264() -> Option<Backend> {
    FILE_H264
        .into_iter()
        .find(|b| ffi::has_encoder(b.encoder_name(Codec::H264)))
}

/// Whether this FFmpeg has an H.264 encoder [`open_file_encoder`] can take.
pub(crate) fn has_file_encoder() -> bool {
    file_h264().is_some()
}

/// An H.264 encoder for a file made at leisure: on the CPU (the GPU is left to live work),
/// Main profile, as `file` says.
pub(crate) fn open_file_encoder(
    cfg: &EncoderConfig,
    file: ffi::FileEncode,
) -> io::Result<FfEncoder> {
    let backend = file_h264().ok_or_else(|| io::Error::other("no H.264 encoder in this FFmpeg"))?;
    let options: &[(&str, &str)] = match backend {
        Backend::X264 => &[("preset", "veryfast"), ("profile", "main")],
        _ => &[("profile", "main")],
    };
    let enc = ffi::Encoder::open(&ffi::EncoderParams {
        name: backend.encoder_name(Codec::H264),
        width: cfg.width,
        height: cfg.height,
        fps: cfg.frame_rate,
        bitrate: cfg.bitrate,
        gop: cfg.keyframe_interval,
        device: None,
        options,
        global_header: true,
        planar: backend.planar(),
        ten_bit: None,
        file: Some(file),
        #[cfg(all(windows, feature = "gpu"))]
        d3d12: None,
    })?;
    FfEncoder::new(enc, cfg, None, false, backend.planar())
}

impl EncoderFactory for Ffmpeg {
    fn codecs(&self) -> Vec<Codec> {
        self.encoders.iter().map(|e| e.0).collect()
    }

    fn open(&self, cfg: &EncoderConfig) -> io::Result<Box<dyn VideoEncoder>> {
        let b = self
            .encoders
            .iter()
            .find(|e| e.0 == cfg.codec)
            .map(|e| e.1)
            .ok_or_else(|| io::Error::other(format!("no hardware {} encoder", cfg.codec.name())))?;
        let opened = open_encoder(&self.device_for(b), b, cfg);
        self.opened_on(b, opened.is_ok());
        opened
    }

    /// The CPU's codecs (OpenH264 or libx264, Kvazaar, SVT-AV1) where the machine may use
    /// them (not set to the GPU only): for receivers that take compressed video only.
    fn cpu_codecs(&self) -> Vec<Codec> {
        if self.cpu_fallback {
            self.cpu_encoders.iter().map(|e| e.0).collect()
        } else {
            Vec::new()
        }
    }

    fn open_cpu(&self, cfg: &EncoderConfig) -> io::Result<Box<dyn VideoEncoder>> {
        let b = self
            .cpu_fallback
            .then(|| {
                self.cpu_encoders
                    .iter()
                    .find(|e| e.0 == cfg.codec)
                    .map(|e| e.1)
            })
            .flatten()
            .ok_or_else(|| io::Error::other(format!("no CPU {} encoder", cfg.codec.name())))?;
        idn_open_protocol::log::log(&format!(
            "{} for a receiver that takes compressed video only: on the CPU ({b:?})",
            cfg.codec.name()
        ));
        open_encoder(&self.device_for(b), b, cfg)
    }
}

pub(super) struct FfEncoder {
    /// Pictures on the application's GPU drawn into the input surfaces (§E.27); `Err`:
    /// tried and it can't here, not tried again. First, so dropped first: its Vulkan and
    /// CUDA writers use FFmpeg's device (waiting for it, freeing on it) as they go, and
    /// `enc` and `_device` hold the last references to that device.
    #[cfg(all(feature = "gpu", any(target_os = "linux", windows)))]
    pub(super) gpu_writer: Option<Result<GpuWriter, ()>>,
    pub(super) enc: ffi::Encoder,
    pub(super) nv12: ffi::Frame,
    /// Opened for 10 bits (R.24): its P010 picture.
    pub(super) p010: Option<ffi::Frame>,
    /// For encoders that take planar 4:2:0 (OpenH264): the picture again, deinterleaved.
    pub(super) i420: Option<ffi::Frame>,
    pub(super) codec: Codec,
    pub(super) size: (usize, usize),
    /// Seconds converting, seconds uploading and encoding, pictures: logged every 10 s.
    pub(super) timing: (f64, f64, u32),
    pub(super) timing_since: std::time::Instant,
    /// Pictures have been drawn into it on the GPU (said once).
    pub(super) drawn_on_gpu: bool,
    /// The pictures in the encoder's pipeline: (its index in the encoder, the pts it was
    /// given), so that an access unit given out later goes with its own picture's time.
    pub(super) in_pipeline: std::collections::VecDeque<(i64, i64)>,
    /// Keeps the VA-API device open as long as the encoder.
    pub(super) _device: Option<Arc<ffi::BufferRef>>,
    /// Closed captions for the next picture (A/53 `cc_data`).
    pub(super) captions: Vec<u8>,
}

/// The longest an encoder's pipeline is taken to be: pictures in it longer than that are
/// forgotten (an encoder that dropped them gives nothing for them).
const PIPELINE_MAX: usize = 64;

impl FfEncoder {
    /// An encoder opened for `cfg`, with its pictures: NV12, P010 for 10 bits (R.24),
    /// I420 for one that takes planar 4:2:0 (`planar`). `device` is kept open as long as
    /// the encoder.
    pub(super) fn new(
        enc: ffi::Encoder,
        cfg: &EncoderConfig,
        device: Option<Arc<ffi::BufferRef>>,
        ten_bit: bool,
        planar: bool,
    ) -> io::Result<FfEncoder> {
        Ok(FfEncoder {
            enc,
            nv12: ffi::Frame::nv12(cfg.width, cfg.height)?,
            p010: ten_bit
                .then(|| ffi::Frame::p010(cfg.width, cfg.height))
                .transpose()?,
            i420: planar
                .then(|| ffi::Frame::i420(cfg.width, cfg.height))
                .transpose()?,
            codec: cfg.codec,
            size: (cfg.width, cfg.height),
            timing: (0.0, 0.0, 0),
            timing_since: std::time::Instant::now(),
            drawn_on_gpu: false,
            in_pipeline: std::collections::VecDeque::new(),
            _device: device,
            captions: Vec::new(),
            #[cfg(all(feature = "gpu", any(target_os = "linux", windows)))]
            gpu_writer: None,
        })
    }

    /// The end of a file: the pictures it still holds (media::convert).
    pub(crate) fn finish(&mut self) -> io::Result<Vec<Encoded>> {
        let out = self.enc.flush()?;
        Ok(self.encoded(out))
    }

    /// Its stream's parameters, for a muxer.
    pub(crate) fn parameters(&self) -> io::Result<ffi::Params> {
        self.enc.parameters()
    }

    /// The next picture, given `pts`, goes into the encoder: noted, for its access unit.
    fn going_in(&mut self, pts: i64) {
        self.in_pipeline.push_back((self.enc.next_index(), pts));
        if self.in_pipeline.len() > PIPELINE_MAX {
            self.in_pipeline.pop_front();
        }
    }

    /// The access units FFmpeg gave, each keyframe's parameter sets beside it and each
    /// with the pts of the picture it is of.
    pub(super) fn encoded(&mut self, out: Vec<(Vec<u8>, bool, i64)>) -> Vec<Encoded> {
        out.into_iter()
            .map(|(data, keyframe, index)| {
                let extra = if keyframe {
                    parameter_sets(self.codec, &data)
                } else {
                    Vec::new()
                };
                Encoded {
                    data,
                    keyframe,
                    extra,
                    pts: pts_of(&mut self.in_pipeline, index),
                }
            })
            .collect()
    }

    /// One picture's time into the sums (`t0` started, `t1` handed to the encoder, now
    /// encoded); every 10 s the averages logged: why a recording is slow, on every path
    /// (8 bits on the CPU, drawn on the GPU, 10 bits).
    fn timed(&mut self, t0: std::time::Instant, t1: std::time::Instant) {
        self.timing.0 += (t1 - t0).as_secs_f64();
        self.timing.1 += t1.elapsed().as_secs_f64();
        self.timing.2 += 1;
        if self.timing_since.elapsed() >= std::time::Duration::from_secs(10) {
            let n = self.timing.2.max(1) as f64;
            idn_open_protocol::log::log(&format!(
                "{} encoder {}x{}: {:.1} pictures/s, per picture convert {:.1} ms, upload + encode {:.1} ms",
                self.codec.name(),
                self.size.0,
                self.size.1,
                n / self.timing_since.elapsed().as_secs_f64(),
                self.timing.0 * 1e3 / n,
                self.timing.1 * 1e3 / n
            ));
            self.timing = (0.0, 0.0, 0);
            self.timing_since = std::time::Instant::now();
        }
    }
}

/// The pts of the picture with encoder index `index`, taken out of `pipeline` with the
/// older ones (gone through without an access unit). `None`: not known (the encoder gave
/// no index, or the picture was forgotten).
pub(super) fn pts_of(
    pipeline: &mut std::collections::VecDeque<(i64, i64)>,
    index: i64,
) -> Option<i64> {
    while let Some(&(i, pts)) = pipeline.front() {
        if i > index {
            return None;
        }
        pipeline.pop_front();
        if i == index {
            return Some(pts);
        }
    }
    None
}

/// An 8-bit picture fits a `w` × `h` encoder: Y at that size, Cb and Cr the same size as
/// each other, not empty, their data as long as their sizes say (one too short, or a
/// plane 0 high, panicked the encode thread).
pub(super) fn check_planes(planes: &[Plane], (w, h): (usize, usize)) -> io::Result<()> {
    let fits = |p: &Plane| p.width > 0 && p.height > 0 && p.data.len() >= p.width * p.height;
    if planes.len() < 3
        || (planes[0].width, planes[0].height) != (w, h)
        || !planes[..3].iter().all(fits)
        || (planes[1].width, planes[1].height) != (planes[2].width, planes[2].height)
    {
        return Err(io::Error::other(format!(
            "picture {}x{} (chroma {}x{}) for a {w}x{h} encoder",
            planes.first().map_or(0, |p| p.width),
            planes.first().map_or(0, |p| p.height),
            planes.get(1).map_or(0, |p| p.width),
            planes.get(1).map_or(0, |p| p.height),
        )));
    }
    Ok(())
}

/// A 16-bit picture fits a `w` × `h` encoder: Y `w` wide, Cb and Cr half as wide, 4:2:2
/// or 4:2:0 rows, the data as long as that (rows are read at those widths: a picture of
/// another width was encoded sheared). The chroma rows taken.
pub(super) fn check_planes16(
    planes: &[idn_open_protocol::shq::Plane16],
    (w, h): (usize, usize),
) -> io::Result<usize> {
    let cw = w.div_ceil(2);
    // 4:2:2 (P216's planes), or 4:2:0 (an HDR program composed so: its chroma rows
    // taken as they are).
    let ch = planes.get(1).map_or(h, |c| c.height.min(h));
    if planes.len() < 3
        || planes[0].width != w
        || planes[0].data.len() < w * h
        || planes[1].width != cw
        || planes[2].width != cw
        || !(ch == h || ch == h.div_ceil(2))
        || planes[1].data.len() < cw * ch
        || planes[2].data.len() < cw * ch
    {
        return Err(io::Error::other(format!(
            "16-bit picture {}x{} for a {w}x{h} encoder",
            planes.first().map_or(0, |p| p.width),
            planes.first().map_or(0, |p| p.height),
        )));
    }
    Ok(ch)
}

impl VideoEncoder for FfEncoder {
    #[cfg(all(feature = "gpu", any(target_os = "linux", windows)))]
    fn encode_gpu(
        &mut self,
        picture: &idn_open_protocol::gpu::GpuPicture,
        hand: &idn_open_protocol::gpu::GpuHandIn,
        pts: i64,
        force_keyframe: bool,
    ) -> Option<io::Result<Vec<Encoded>>> {
        // (`IDN_GPU_ENCODE=0`: read back as before, to compare.)
        if self.i420.is_some()
            || matches!(self.gpu_writer, Some(Err(())))
            || idn_common::switches::off("IDN_GPU_ENCODE")
        {
            return None;
        }
        let hw = self.enc.hw_surface()?;
        if self.gpu_writer.is_none() {
            self.gpu_writer = Some(GpuWriter::new(hand, &hw).map_err(|e| {
                idn_open_protocol::log::log(&format!(
                    "{} encoder: {e}; pictures read back to encode",
                    self.codec.name()
                ));
            }));
        }
        let t0 = std::time::Instant::now();
        let w = self.gpu_writer.as_mut()?.as_mut().ok()?;
        if let Err(e) = w.write(&hw, picture, self.size) {
            idn_open_protocol::log::log(&format!(
                "{} encoder: {e}; pictures read back to encode",
                self.codec.name()
            ));
            self.gpu_writer = Some(Err(()));
            return None;
        }
        if !self.drawn_on_gpu {
            self.drawn_on_gpu = true;
            idn_open_protocol::log::log(&format!(
                "{} encoder: pictures drawn into it on the GPU (none read back)",
                self.codec.name()
            ));
        }
        let t1 = std::time::Instant::now();
        let cc = std::mem::take(&mut self.captions);
        self.going_in(pts);
        let out = match self.enc.encode_surface(hw, force_keyframe, &cc) {
            Ok(o) => o,
            Err(e) => return Some(Err(e)),
        };
        self.timed(t0, t1);
        Some(Ok(self.encoded(out)))
    }

    fn captions_next(&mut self, cc: &[u8]) {
        self.captions = cc.to_vec();
    }

    fn encode16(
        &mut self,
        planes: &[idn_open_protocol::shq::Plane16],
        pts: i64,
        force_keyframe: bool,
    ) -> io::Result<Vec<Encoded>> {
        let size = self.size;
        if self.p010.is_none() {
            return Err(io::Error::other("an encoder for 8 bits"));
        }
        let ch = check_planes16(planes, size)?;
        let t0 = std::time::Instant::now();
        let f = self.p010.as_mut().expect("checked above");
        f.make_writable()?;
        p216_to_p010(planes, ch, f, size);
        let t1 = std::time::Instant::now();
        let cc = std::mem::take(&mut self.captions);
        self.going_in(pts);
        let f = self.p010.as_ref().expect("checked above");
        let out = self.enc.encode(f, force_keyframe, &cc)?;
        self.timed(t0, t1);
        Ok(self.encoded(out))
    }

    fn encode(
        &mut self,
        planes: &[Plane],
        _layout: Fourcc,
        pts: i64,
        force_keyframe: bool,
    ) -> io::Result<Vec<Encoded>> {
        check_planes(planes, self.size)?;
        let t0 = std::time::Instant::now();
        let cc = std::mem::take(&mut self.captions);
        // VA-API: the picture written straight into a mapped surface (one pass, not
        // NV12 here and a copy into the surface).
        let mapped = if self.i420.is_none() {
            self.enc.surface()
        } else {
            None
        };
        let (t1, out) = if let Some((hw, m)) = mapped {
            to_nv12(&planes[..3], &m);
            drop(m);
            let t1 = std::time::Instant::now();
            self.going_in(pts);
            (t1, self.enc.encode_surface(hw, force_keyframe, &cc)?)
        } else {
            // Planar encoders (OpenH264): I420 written at once, not NV12 then I420.
            if let Some(f) = self.i420.as_mut() {
                f.make_writable()?;
                to_i420(&planes[..3], f);
            } else {
                self.nv12.make_writable()?;
                to_nv12(&planes[..3], &self.nv12);
            }
            let t1 = std::time::Instant::now();
            self.going_in(pts);
            (
                t1,
                self.enc.encode(
                    self.i420.as_ref().unwrap_or(&self.nv12),
                    force_keyframe,
                    &cc,
                )?,
            )
        };
        self.timed(t0, t1);
        Ok(self.encoded(out))
    }
}
/// A keyframe's parameter sets (H.264/HEVC) or sequence header (AV1): the extra data
/// (§7.1.1, §E.18.2).
pub(super) fn parameter_sets(c: Codec, data: &[u8]) -> Vec<u8> {
    match c {
        Codec::Av1 => av1_sequence_header(data).unwrap_or_default(),
        _ => idn_open_protocol::hx::access_units(data, c == Codec::Hevc)
            .into_iter()
            .next()
            .map(|au| au.params)
            .unwrap_or_default(),
    }
}

/// The sequence header OBU of an AV1 temporal unit (low-overhead format).
pub(super) fn av1_sequence_header(mut d: &[u8]) -> Option<Vec<u8>> {
    while !d.is_empty() {
        let h = d[0];
        let (kind, ext, has_size) = ((h >> 3) & 0x0f, h & 0x04 != 0, h & 0x02 != 0);
        let mut at = 1 + usize::from(ext);
        let size = if has_size {
            let mut v = 0usize;
            for i in 0..8 {
                let b = *d.get(at)?;
                at += 1;
                v |= ((b & 0x7f) as usize) << (7 * i);
                if b & 0x80 == 0 {
                    break;
                }
            }
            v
        } else {
            d.len() - at
        };
        let end = at.checked_add(size).filter(|&e| e <= d.len())?;
        if kind == 1 {
            return Some(d[..end].to_vec());
        }
        d = &d[end..];
    }
    None
}

/// A 16-bit picture's planes (Y, then 4:2:2 Cb and Cr; alpha left out) scaled to
/// `w` × `h` by swscale (area-averaged, as the 8-bit pictures are): an HDR output whose
/// recording or stream has a size of its own. The scaler and its frame are kept between
/// pictures.
pub(crate) fn scale_p216(
    src: &[idn_open_protocol::shq::Plane16],
    (w, h): (usize, usize),
    scaler: &mut Option<crate::ffi::Scaler>,
    scaled: &mut Option<crate::ffi::Frame>,
) -> io::Result<Vec<idn_open_protocol::shq::Plane16>> {
    use ffmpeg_sys_next as ff;
    // 4:2:0 planes (half the chroma rows) are scaled as 4:2:0 and stay so.
    let s420 = src.len() >= 3 && src[0].height > 1 && src[1].height < src[0].height;
    let fmt = if s420 {
        ff::AVPixelFormat::AV_PIX_FMT_YUV420P16LE
    } else {
        ff::AVPixelFormat::AV_PIX_FMT_YUV422P16LE
    };
    let view = crate::ffi::Frame::view16(src, fmt)?;
    if scaled
        .as_ref()
        .is_none_or(|d| d.size() != (w, h) || d.format() != fmt)
    {
        *scaled = Some(crate::ffi::Frame::alloc(w, h, fmt)?);
    }
    let dst = scaled.as_ref().expect("made above");
    crate::ffi::Scaler::run(scaler, view.as_ref(), dst)?;
    let (cw, ch) = (w.div_ceil(2), if s420 { h.div_ceil(2) } else { h });
    Ok(vec![
        dst.to_plane16(0, w, h),
        dst.to_plane16(1, cw, ch),
        dst.to_plane16(2, cw, ch),
    ])
}

/// 16-bit Y'CbCr planes (checked: [`check_planes16`]; `ch` chroma rows, 4:2:2 or 4:2:0)
/// into a P010 frame: luma as it is (P010 keeps the top 10 bits), chroma brought to 4:2:0
/// ([`chroma_420_row`]) and interleaved.
pub(super) fn p216_to_p010(
    src: &[idn_open_protocol::shq::Plane16],
    ch: usize,
    f: &ffi::Frame,
    (w, h): (usize, usize),
) {
    let cw = w.div_ceil(2);
    let (y, ys) = f.plane(0);
    let (uv, uvs) = f.plane(1);
    let (mut cb, mut cr) = (vec![0u16; cw], vec![0u16; cw]);
    // SAFETY: the frame's planes, allocated for w × h P010 (rows of `ys` and `uvs` bytes).
    unsafe {
        for r in 0..h {
            let row = std::slice::from_raw_parts_mut(y.add(r * ys) as *mut u16, w);
            row.copy_from_slice(&src[0].data[r * w..r * w + w]);
        }
        for r in 0..h.div_ceil(2) {
            chroma_420_row(&src[1].data, (cw, ch), (w, h), r, &mut cb);
            chroma_420_row(&src[2].data, (cw, ch), (w, h), r, &mut cr);
            let row = std::slice::from_raw_parts_mut(uv.add(r * uvs) as *mut u16, 2 * cw);
            interleave(&cb, &cr, row);
        }
    }
}

/// A sample of a picture's plane: 8 or 16 bits.
pub(super) trait Sample: Copy {
    fn wide(self) -> u32;
    fn narrow(v: u32) -> Self;
}

impl Sample for u8 {
    fn wide(self) -> u32 {
        self as u32
    }
    fn narrow(v: u32) -> u8 {
        v as u8
    }
}

impl Sample for u16 {
    fn wide(self) -> u32 {
        self as u32
    }
    fn narrow(v: u32) -> u16 {
        v as u16
    }
}

/// Row `j` of a chroma plane (`data`, `pw` × `ph`, not empty) brought to 4:2:0 for a
/// `w` × `h` picture, into `out` (`w.div_ceil(2)` samples): 4:2:2 rows averaged in pairs,
/// rounded up (as the switcher's 4:2:0 program is made, idn-switcher.md §S.2a: the same
/// picture either way); 4:2:0 rows as they are; any other layout (4:4:4) 2×2, rounded
/// to the nearest. The one rule for every encoder's chroma (NV12, I420, P010).
pub(super) fn chroma_420_row<T: Sample>(
    data: &[T],
    (pw, ph): (usize, usize),
    (w, h): (usize, usize),
    j: usize,
    out: &mut [T],
) {
    let cw = out.len();
    // Chroma samples per 4:2:0 sample, across and down: 1 (already halved) or 2.
    let fx = if pw < w { 1 } else { 2 };
    let fy = if ph < h { 1 } else { 2 };
    let r0 = (j * fy).min(ph - 1);
    let r1 = (j * fy + fy - 1).min(ph - 1);
    // 4:2:2 and 4:2:0 without per-sample index arithmetic (the general loop took
    // several ms for a 4K picture).
    if fx == 1 && pw == cw {
        let (a, b) = (&data[r0 * pw..][..cw], &data[r1 * pw..][..cw]);
        if r0 == r1 {
            out.copy_from_slice(a);
        } else {
            for ((o, &a), &b) in out.iter_mut().zip(a).zip(b) {
                *o = T::narrow((a.wide() + b.wide()).div_ceil(2));
            }
        }
        return;
    }
    for (i, o) in out.iter_mut().enumerate() {
        let c0 = (i * fx).min(pw - 1);
        let c1 = (i * fx + fx - 1).min(pw - 1);
        let at = |r: usize, c: usize| data[r * pw + c].wide();
        *o = T::narrow((at(r0, c0) + at(r0, c1) + at(r1, c0) + at(r1, c1) + 2) / 4);
    }
}

/// Cb and Cr rows into one interleaved row (Cb Cr Cb Cr …).
fn interleave<T: Copy>(cb: &[T], cr: &[T], out: &mut [T]) {
    for ((o, &b), &c) in out.as_chunks_mut::<2>().0.iter_mut().zip(cb).zip(cr) {
        o[0] = b;
        o[1] = c;
    }
}

/// `planes` (checked: [`check_planes`]; any subsampling, Y Cb Cr) into an I420 frame of
/// their size, in one pass: for encoders that take planar 4:2:0 (OpenH264). Chroma as
/// [`chroma_420_row`] brings it to 4:2:0.
pub(super) fn to_i420(planes: &[Plane], f: &ffi::Frame) {
    let (y, cb, cr) = (&planes[0], &planes[1], &planes[2]);
    let (w, h) = (y.width, y.height);
    let (dy, sy) = f.plane(0);
    for row in 0..h {
        let src = &y.data[row * w..(row + 1) * w];
        // SAFETY: row `row` of the I420 frame's Y plane, w bytes (the frame is w × h).
        unsafe { std::ptr::copy_nonoverlapping(src.as_ptr(), dy.add(row * sy), w) };
    }
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    for (p, k) in [(cb, 1), (cr, 2)] {
        let (d, s) = f.plane(k);
        for j in 0..ch {
            // SAFETY: row j of the frame's plane k (ch rows of cw bytes at stride `s`).
            let out = unsafe { std::slice::from_raw_parts_mut(d.add(j * s), cw) };
            chroma_420_row(&p.data, (p.width, p.height), (w, h), j, out);
        }
    }
}

/// `planes` (checked: [`check_planes`]; any subsampling, Y Cb Cr) into an NV12 frame of
/// their size (the encoder's own, or its mapped surface). Chroma as [`chroma_420_row`]
/// brings it to 4:2:0, then interleaved.
pub(super) fn to_nv12(planes: &[Plane], f: &ffi::Frame) {
    let (y, cb, cr) = (&planes[0], &planes[1], &planes[2]);
    let (w, h) = (y.width, y.height);
    let (dy, sy) = f.plane(0);
    for row in 0..h {
        let src = &y.data[row * w..(row + 1) * w];
        // SAFETY: row `row` of the NV12 frame's Y plane, w bytes (the frame is w × h: the
        // encoder's own or its mapped surface).
        unsafe { std::ptr::copy_nonoverlapping(src.as_ptr(), dy.add(row * sy), w) };
    }
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    let (duv, suv) = f.plane(1);
    let (mut b, mut c) = (vec![0u8; cw], vec![0u8; cw]);
    for j in 0..ch {
        chroma_420_row(&cb.data, (cb.width, cb.height), (w, h), j, &mut b);
        chroma_420_row(&cr.data, (cr.width, cr.height), (w, h), j, &mut c);
        // SAFETY: CbCr row j of the NV12 frame (ch rows of 2 × cw bytes at stride `suv`).
        let out = unsafe { std::slice::from_raw_parts_mut(duv.add(j * suv), cw * 2) };
        interleave(&b, &c, out);
    }
}

#[cfg(test)]
mod p216_tests {
    use super::scale_p216;
    use idn_open_protocol::shq::Plane16;

    fn picture(w: usize, h: usize, y: u16, c: u16) -> Vec<Plane16> {
        let cw = w.div_ceil(2);
        vec![
            Plane16 {
                width: w,
                height: h,
                data: vec![y; w * h],
            },
            Plane16 {
                width: cw,
                height: h,
                data: vec![c; cw * h],
            },
            Plane16 {
                width: cw,
                height: h,
                data: vec![c; cw * h],
            },
        ]
    }

    /// A 4:2:0 16-bit picture (an HDR program composed in 4:2:0) scales as 4:2:0: half
    /// the chroma rows out too, the levels kept.
    #[test]
    fn a_420_16_bit_picture_scales_as_420() {
        let mut src = picture(1920, 1080, 40_000, 30_000);
        for p in &mut src[1..] {
            p.height = 540;
            p.data.truncate(960 * 540);
        }
        let (mut s, mut f) = (None, None);
        let out = scale_p216(&src, (1280, 720), &mut s, &mut f).unwrap();
        assert_eq!(
            (out[0].width, out[0].height, out[1].width, out[1].height),
            (1280, 720, 640, 360)
        );
        for (p, want) in out.iter().zip([40_000u16, 30_000, 30_000]) {
            assert!(p.data.iter().all(|&v| v.abs_diff(want) <= 2));
        }
    }

    /// 4:2:0 16-bit planes make the same P010 picture as the 4:2:2 planes they were
    /// averaged down from (each pair of rows, rounded up; the odd last row alone).
    #[test]
    fn p010_from_420_planes_is_p010_from_the_422_ones() {
        let (w, h) = (8usize, 5usize);
        let (cw, ch) = (w / 2, h.div_ceil(2));
        let down = |c422: &[u16]| -> Vec<u16> {
            let mut out = Vec::with_capacity(cw * ch);
            for r in 0..ch {
                let (a, b) = (2 * r, (2 * r + 1).min(h - 1));
                for c in 0..cw {
                    out.push(
                        (c422[a * cw + c] as u32 + c422[b * cw + c] as u32).div_ceil(2) as u16,
                    );
                }
            }
            out
        };
        let cb: Vec<u16> = (0..cw * h).map(|i| (i as u16) * 997 + 3).collect();
        let cr: Vec<u16> = (0..cw * h).map(|i| 60_000 - (i as u16) * 1201).collect();
        let planes = |cb: &[u16], cr: &[u16], rows: usize| {
            vec![
                Plane16 {
                    width: w,
                    height: h,
                    data: (0..(w * h) as u16).map(|v| v << 6).collect(),
                },
                Plane16 {
                    width: cw,
                    height: rows,
                    data: cb.to_vec(),
                },
                Plane16 {
                    width: cw,
                    height: rows,
                    data: cr.to_vec(),
                },
            ]
        };
        let chroma_of = |src: &[Plane16]| -> Vec<u16> {
            let f = crate::ffi::Frame::p010(w, h).unwrap();
            super::p216_to_p010(src, src[1].height.min(h), &f, (w, h));
            let (uv, uvs) = f.plane(1);
            (0..ch)
                .flat_map(|r| {
                    // SAFETY: row r of the P010 frame's chroma plane, 2 × cw samples.
                    unsafe { std::slice::from_raw_parts(uv.add(r * uvs) as *const u16, 2 * cw) }
                        .to_vec()
                })
                .collect()
        };
        let from_422 = chroma_of(&planes(&cb, &cr, h));
        let from_420 = chroma_of(&planes(&down(&cb), &down(&cr), ch));
        assert_eq!(from_420, from_422);
    }

    /// A flat 16-bit picture scaled down stays flat, at its sizes (4:2:2: chroma full height).
    #[test]
    fn a_16_bit_picture_scales() {
        let src = picture(1920, 1080, 40_000, 30_000);
        let (mut s, mut f) = (None, None);
        let out = scale_p216(&src, (1280, 720), &mut s, &mut f).unwrap();
        assert_eq!(
            (out[0].width, out[0].height, out[1].width, out[1].height),
            (1280, 720, 640, 720)
        );
        for (p, want) in out.iter().zip([40_000u16, 30_000, 30_000]) {
            assert!(
                p.data.iter().all(|&v| v.abs_diff(want) <= 2),
                "{:?}",
                &p.data[..4]
            );
        }
    }

    #[test]
    #[ignore = "timing: cargo test --release -p idn-ffmpeg --lib scale_p216_speed -- --ignored --nocapture"]
    fn scale_p216_speed() {
        for ((sw, sh), (dw, dh)) in [((1920, 1080), (1280, 720)), ((3840, 2160), (1920, 1080))] {
            let src = picture(sw, sh, 40_000, 30_000);
            let (mut s, mut f) = (None, None);
            let _ = scale_p216(&src, (dw, dh), &mut s, &mut f).unwrap();
            let t = std::time::Instant::now();
            for _ in 0..20 {
                std::hint::black_box(scale_p216(&src, (dw, dh), &mut s, &mut f).unwrap());
            }
            println!(
                "scale_p216 {sw}x{sh} → {dw}x{dh}: {:.2} ms",
                t.elapsed().as_secs_f64() * 50.0
            );
        }
    }
}

#[cfg(test)]
mod fallback_tests {
    use super::*;

    /// A file or stream output on a machine with no GPU encoder for its codec takes the
    /// CPU's; one set to the GPU doesn't (a machine without one couldn't record).
    #[test]
    fn a_file_output_without_a_gpu_encoder_takes_the_cpus() {
        let mut ff = Ffmpeg::probe();
        if !ff.cpu_encoders.iter().any(|e| e.0 == Codec::H264) {
            idn_common::testing::skip("ffmpeg", "no CPU H.264 encoder in this FFmpeg");
            return;
        }
        ff.encoders.retain(|e| e.0 != Codec::H264);
        let cfg = EncoderConfig {
            width: 320,
            height: 240,
            ..test_config(Codec::H264)
        };
        let e = open_encoder_for_files(&ff, &cfg).expect("the CPU's encoder");
        assert!(e.params.is_some());
        ff.cpu_fallback = false;
        let Err(err) = open_encoder_for_files(&ff, &cfg) else {
            panic!("refused when set to the GPU")
        };
        assert!(err.to_string().contains("set to the GPU"), "{err}");
        // H.264 for a remote viewer is needed whatever the machine has: the CPU's still.
        let (_, b) = ff.h264(&cfg).expect("H.264 on the CPU when set to the GPU");
        assert!(ff.cpu_encoders.iter().any(|e| e.1 == b));
        ff.cpu_fallback = true;
        assert!(
            ff.file_codecs().contains(&Codec::H264),
            "taken for streams and recordings"
        );
    }

    /// A machine set to the CPU takes the CPU's encoder before any GPU's, the one on the
    /// application's own GPU too; the GPU's stays where the CPU has none for the codec or
    /// may not be used.
    #[test]
    fn a_machine_set_to_the_cpu_encodes_there_first() {
        let mut ff = Ffmpeg::probe();
        ff.cpu_encoders = vec![(Codec::H264, Backend::OpenH264)];
        ff.cpu_fallback = true;
        let cpu = |ff: &Ffmpeg, codec| cpu_encoder(ff, codec, Some(Backend::Amf), FOR_FILES);
        assert!(cpu_comes_first(true, cpu(&ff, Codec::H264)));
        assert!(!cpu_comes_first(false, cpu(&ff, Codec::H264)));
        assert!(!cpu_comes_first(true, cpu(&ff, Codec::Hevc)));
        ff.cpu_fallback = false;
        assert!(!cpu_comes_first(true, cpu(&ff, Codec::H264)));
    }
}
