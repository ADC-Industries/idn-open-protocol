//! Encoders: probing which work, opening them for streams and files (on the GPU where
//! the pictures are), and handing pictures in.

use super::*;
use idn_open_protocol::color::{ColorConfig, Matrix, Primaries, Transfer};
use idn_open_protocol::picture::Depth;
use idn_open_protocol::shq::Plane16;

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
        ..Default::default()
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

/// An 8-bit plane as 16-bit samples of the same values.
pub(super) fn sixteen(p: &Plane) -> Plane16 {
    Plane16 {
        width: p.width,
        height: p.height,
        data: p.data.iter().map(|&v| u16::from(v) << 8).collect(),
    }
}

/// Whether `backend` encodes `codec` in 10 bits here: a test picture put in and video
/// got out (up to four pictures: an encoder with one in flight gives the first later).
pub(super) fn encodes_ten(
    device: &Option<Arc<ffi::BufferRef>>,
    backend: Backend,
    codec: Codec,
) -> bool {
    if !backend.may_do_ten(codec) {
        return false;
    }
    let cfg = EncoderConfig {
        depth: Depth::Sixteen,
        ..test_config(codec)
    };
    let picture: Vec<Plane16> = test_picture().iter().map(sixteen).collect();
    open_encoder(device, backend, &cfg).is_ok_and(|mut e| {
        (0..4).any(|i| {
            e.encode16(&picture, i, i == 0)
                .is_ok_and(|out| !out.is_empty())
        })
    })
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

/// The codecs to try in 10 bits for an output that asks for `asked`, in this order: that
/// one, then HEVC, which most GPUs have in 10 bits (H.264's 10 bits hardly anything plays).
fn ten_bit_codecs(asked: Codec) -> &'static [Codec] {
    match asked {
        Codec::Av1 => &[Codec::Av1, Codec::Hevc],
        Codec::H264 | Codec::Hevc => &[Codec::Hevc],
    }
}

/// An encoder for files and streams of an HDR program (R.24): 10 bits, described as BT.2100
/// with `transfer`; the codec asked for, else HEVC ([`ten_bit_codecs`]). `running`: the
/// codec of the stream it is to go on with, and then no other.
pub(crate) fn open_encoder_for_files_hdr(
    ff: &Ffmpeg,
    cfg: &EncoderConfig,
    transfer: Transfer,
    at_leisure: bool,
    running: Option<Codec>,
) -> io::Result<MuxEncoder> {
    let color = match transfer {
        Transfer::Sdr => cfg.color,
        Transfer::Pq | Transfer::Hlg => ColorConfig {
            matrix: Matrix::Bt2020,
            primaries: Primaries::Bt2020,
            transfer,
            limited: true,
            ..cfg.color
        },
    };
    let need = Need {
        at_leisure,
        ..FOR_FILES
    };
    let codecs = match &running {
        Some(c) => std::slice::from_ref(c),
        None => ten_bit_codecs(cfg.codec),
    };
    let mut failed: Vec<String> = Vec::new();
    for &codec in codecs {
        let cfg = EncoderConfig {
            codec,
            color,
            depth: Depth::Sixteen,
            ..cfg.clone()
        };
        match open_video_encoder(ff, &cfg, Side::Any, need).and_then(|(e, _, _)| mux_encoder(e)) {
            Ok(e) => {
                if !failed.is_empty() {
                    idn_open_protocol::log::log(&format!(
                        "encoder: 10-bit {} instead: {}",
                        codec.name(),
                        failed.join("; ")
                    ));
                }
                return Ok(e);
            }
            Err(e) => failed.push(e.to_string()),
        }
    }
    Err(io::Error::other(failed.join("; ")))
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
    open_encoder_for_files_on(ff, cfg, Side::Any, false).map(|(e, _)| e)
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
    /// For a recording's own encoder: settings made for a file ([`Backend::file_options`]),
    /// nobody waiting for its pictures. Where they don't open, the live ones.
    pub at_leisure: bool,
}

/// The CPU's encoder for `codec` with pictures of `depth`, where one may be used for `need`.
pub(super) fn cpu_encoder(
    ff: &Ffmpeg,
    (codec, depth): (Codec, Depth),
    need: Need,
) -> Option<Backend> {
    let list = match depth {
        Depth::Eight => &ff.cpu_encoders,
        Depth::Sixteen => &ff.ten,
    };
    list.iter()
        .find(|e| e.0 == codec && e.1.on_cpu())
        .map(|e| e.1)
        .filter(|_| ff.cpu_fallback || need.must_have)
}

/// The encoders to try on `side`, in this order: the GPU's (`gpus`, as they are preferred),
/// then the CPU's; the CPU's before them with `cpu_first`.
fn to_try(gpus: &[Backend], cpu: Option<Backend>, side: Side, cpu_first: bool) -> Vec<Backend> {
    let cpu = cpu.filter(|_| side != Side::Gpu);
    let gpus = gpus
        .iter()
        .copied()
        .filter(|b| side != Side::Cpu && Some(*b) != cpu);
    if cpu_first {
        cpu.into_iter().chain(gpus).collect()
    } else {
        gpus.chain(cpu).collect()
    }
}

/// Whether the machine is set to encode on the CPU (§N.13).
pub(super) fn set_to_cpu() -> bool {
    idn_open_protocol::node::video::machine().processor
        == Some(idn_open_protocol::node::video::Processor::Cpu)
}

/// Whether the CPU's encoder (`cpu`, where there is one) comes before any GPU's, the
/// application's own included: on a machine set to the CPU.
fn cpu_comes_first(set_to_cpu: bool, cpu: Option<Backend>) -> bool {
    set_to_cpu && cpu.is_some()
}

/// The one way every video encoder is opened (outputs, files and streams, site links,
/// browser viewing, remote support, conversions), for pictures of `cfg.depth` in the
/// colours `cfg.color`: the machine's for the codec (the GPU's), then its other GPU
/// encoders that work here ([`Ffmpeg::gpu_encoders`]: the ones that keep up first, where
/// they were measured), then, where none opens, the CPU's (OpenH264 or libx264, Kvazaar,
/// SVT-AV1; in 10 bits SVT-AV1 only), that only where the machine isn't set to the GPU
/// ([`Ffmpeg::cpu_fallback`]) or `need.must_have`. A machine set to the CPU (§N.13)
/// takes the CPU's first where there is one. Only on `side`; returns the encoder, its
/// backend and whether it is the CPU's. One taken after another failed is logged with why,
/// and the move to the CPU, that only for [`Side::Any`].
pub(crate) fn open_video_encoder(
    ff: &Ffmpeg,
    cfg: &EncoderConfig,
    side: Side,
    need: Need,
) -> io::Result<(FfEncoder, Backend, bool)> {
    let gpus = ff.gpu_encoders(cfg);
    let cpu = cpu_encoder(ff, (cfg.codec, cfg.depth), need);
    let cpu_first = side == Side::Any && cpu_comes_first(set_to_cpu(), cpu);
    let name = match cfg.depth {
        Depth::Eight => cfg.codec.name().to_owned(),
        Depth::Sixteen => format!("10-bit {}", cfg.codec.name()),
    };
    let place = |b: Backend| {
        let on = if b.on_cpu() { "CPU" } else { "GPU" };
        format!("on the {on} ({})", b.label())
    };
    let mut failed: Vec<String> = Vec::new();
    for b in to_try(&gpus, cpu, side, cpu_first) {
        let opened = open_ff_encoder_for(&ff.device_for(b), b, cfg, need);
        ff.opened_on(b, opened.is_ok());
        let e = match opened {
            Ok(e) => e,
            Err(e) => {
                failed.push(format!("{}: {e}", place(b)));
                continue;
            }
        };
        if !failed.is_empty() || (b.on_cpu() && side == Side::Any) {
            let why = if !failed.is_empty() {
                format!("didn't open {}", failed.join("; "))
            } else if cpu_first {
                "the machine is set to the CPU".to_owned()
            } else {
                "no GPU encoder for it here".to_owned()
            };
            idn_open_protocol::log::log(&format!(
                "encoder: {name} {} {}x{}: {why}",
                place(b),
                cfg.width,
                cfg.height
            ));
        }
        if !b.on_cpu() {
            ff.try_encoders_later(cfg);
        }
        return Ok((e, b, b.on_cpu()));
    }
    let mut why = failed;
    if side != Side::Cpu && gpus.is_empty() {
        why.push("no GPU one".to_owned());
    }
    if side != Side::Gpu && cpu.is_none() {
        why.push(if ff.cpu_fallback || need.must_have {
            "none on the CPU".to_owned()
        } else {
            "the machine is set to the GPU".to_owned()
        });
    }
    Err(io::Error::other(format!(
        "no {name} encoder: {}",
        why.join("; ")
    )))
}

/// What an output to receivers needs of its encoder: each picture sent as it comes out.
pub(super) const LIVE: Need = Need {
    global_header: false,
    must_have: false,
    at_leisure: false,
};

/// What a file or stream output needs of its encoder.
pub(super) const FOR_FILES: Need = Need {
    global_header: true,
    must_have: false,
    at_leisure: false,
};

/// A file or stream output's encoder ([`open_video_encoder`] for a muxer): the encoder
/// and whether it is the CPU's. `at_leisure`: a recording's own ([`Need::at_leisure`]).
pub(crate) fn open_encoder_for_files_on(
    ff: &Ffmpeg,
    cfg: &EncoderConfig,
    side: Side,
    at_leisure: bool,
) -> io::Result<(MuxEncoder, bool)> {
    let need = Need {
        at_leisure,
        ..FOR_FILES
    };
    let (e, _, cpu) = open_video_encoder(ff, cfg, side, need)?;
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
    at_leisure: bool,
) -> Option<MuxEncoder> {
    #[cfg(windows)]
    {
        // (10 bits go in from this memory.)
        if cfg.depth != Depth::Eight {
            return None;
        }
        let name = match cfg.codec {
            Codec::H264 => "h264_d3d12va",
            Codec::Hevc => "hevc_d3d12va",
            Codec::Av1 => "av1_d3d12va",
            #[allow(unreachable_patterns)]
            _ => return None,
        };
        let cpu = cpu_encoder(ff, (cfg.codec, cfg.depth), FOR_FILES);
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
            ten_bit: false,
            color: cfg.color,
            file: None,
            leisure: at_leisure.then(|| ffi::Leisure::of(cfg.bitrate)),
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
        let mut e = FfEncoder::new(enc, cfg, device, false).ok()?;
        e.opened_on = idn_open_protocol::gpu::device_key(&hand.device);
        Some(MuxEncoder {
            encoder: Box::new(e),
            params: Some(params),
        })
    }
    #[cfg(not(windows))]
    {
        let _ = (ff, cfg, hand, at_leisure);
        None
    }
}

pub(super) fn open_ff_encoder(
    device: &Option<Arc<ffi::BufferRef>>,
    backend: Backend,
    cfg: &EncoderConfig,
    global_header: bool,
) -> io::Result<FfEncoder> {
    let need = Need {
        global_header,
        ..LIVE
    };
    open_ff_encoder_for(device, backend, cfg, need)
}

/// [`open_ff_encoder`] for `need`. For a recording's own encoder (`need.at_leisure`) the
/// settings made for a file first; a driver or a card that doesn't take them gets the live
/// ones.
fn open_ff_encoder_for(
    device: &Option<Arc<ffi::BufferRef>>,
    backend: Backend,
    cfg: &EncoderConfig,
    need: Need,
) -> io::Result<FfEncoder> {
    if need.at_leisure {
        match open_ff_encoder_as(device, backend, cfg, need) {
            Ok(e) => return Ok(e),
            Err(e) => idn_open_protocol::log::log(&format!(
                "encoder: {} ({}) with a recording's settings: {e}; with the live ones",
                cfg.codec.name(),
                backend.label()
            )),
        }
    }
    let live = Need {
        at_leisure: false,
        ..need
    };
    open_ff_encoder_as(device, backend, cfg, live)
}

/// `backend`'s encoder with the settings `need` asks for, and no others.
fn open_ff_encoder_as(
    device: &Option<Arc<ffi::BufferRef>>,
    backend: Backend,
    cfg: &EncoderConfig,
    need: Need,
) -> io::Result<FfEncoder> {
    let ten_bit = cfg.depth == Depth::Sixteen;
    if ten_bit && !backend.may_do_ten(cfg.codec) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("{} has no 10-bit {}", backend.label(), cfg.codec.name()),
        ));
    }
    // FFmpeg's Kvazaar wrapper doesn't pass on the group-of-pictures size: its intra
    // period set in its own parameters.
    let kvazaar: String;
    let pixels = cfg.width * cfg.height;
    let mut options: Vec<(&str, &str)> = if need.at_leisure {
        backend.file_options(cfg.codec, pixels)
    } else {
        backend.options(cfg.codec, pixels)
    };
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
        global_header: need.global_header,
        // OpenH264, Kvazaar and SVT-AV1 take planar 4:2:0 only.
        planar: backend.planar(),
        ten_bit,
        color: cfg.color,
        file: None,
        leisure: need.at_leisure.then(|| ffi::Leisure::of(cfg.bitrate)),
        #[cfg(all(windows, feature = "gpu"))]
        d3d12: None,
    })?;
    FfEncoder::new(enc, cfg, device.clone(), backend.planar())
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
    if cfg.depth != Depth::Eight {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "a file made at leisure takes 8-bit pictures",
        ));
    }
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
        ten_bit: false,
        color: cfg.color,
        file: Some(file),
        leisure: None,
        #[cfg(all(windows, feature = "gpu"))]
        d3d12: None,
    })?;
    FfEncoder::new(enc, cfg, None, backend.planar())
}

impl EncoderFactory for Ffmpeg {
    fn codecs(&self) -> Vec<Codec> {
        self.encoders.iter().map(|e| e.0).collect()
    }

    /// The machine's encoder for the codec, then its other GPU ones ([`open_video_encoder`]).
    fn open(&self, cfg: &EncoderConfig) -> io::Result<Box<dyn VideoEncoder>> {
        let (e, _, _) = open_video_encoder(self, cfg, Side::Gpu, LIVE)?;
        Ok(Box::new(e))
    }

    /// Whether [`open`](Self::open) has an encoder of `codec` for 16-bit pictures: what the
    /// probe found (asked for every picture).
    fn encodes_ten_bits(&self, codec: Codec) -> bool {
        self.encoders.iter().any(|e| e.0 == codec)
            && self.ten.iter().any(|t| {
                t.0 == codec && (self.encoders.contains(t) || self.gpu_alternatives.contains(t))
            })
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

    fn cpu_encodes_ten_bits(&self, codec: Codec) -> bool {
        cpu_encoder(self, (codec, Depth::Sixteen), LIVE).is_some()
    }

    fn open_cpu(&self, cfg: &EncoderConfig) -> io::Result<Box<dyn VideoEncoder>> {
        let b = cpu_encoder(self, (cfg.codec, cfg.depth), LIVE)
            .ok_or_else(|| io::Error::other(format!("no CPU {} encoder", cfg.codec.name())))?;
        idn_open_protocol::log::log(&format!(
            "{} for a receiver that takes compressed video only: on the CPU ({b:?})",
            cfg.codec.name()
        ));
        open_encoder(&None, b, cfg)
    }
}

pub(super) struct FfEncoder {
    /// Pictures on the application's GPU drawn into the input surfaces (§E.27); `Err`:
    /// tried and it can't here, not tried again. First, so dropped first: its Vulkan and
    /// CUDA writers use FFmpeg's device (waiting for it, freeing on it) as they go, and
    /// `enc` and `_device` hold the last references to that device.
    #[cfg(all(feature = "gpu", any(target_os = "linux", windows)))]
    pub(super) gpu_writer: Option<Result<GpuWriter, ()>>,
    /// The key of the GPU that one is for (`idn_open_protocol::gpu::device_key`): another is
    /// made, or tried, for another.
    #[cfg(all(feature = "gpu", any(target_os = "linux", windows)))]
    pub(super) gpu_writer_on: Option<u64>,
    /// Opened on the application's GPU itself ([`open_encoder_for_files_on_gpu`]): its key.
    /// Another's pictures don't go into it.
    #[cfg(all(feature = "gpu", windows))]
    pub(super) opened_on: Option<u64>,
    pub(super) enc: ffi::Encoder,
    pub(super) nv12: ffi::Frame,
    /// Opened for 10 bits (R.24): its P010 picture.
    pub(super) p010: Option<ffi::Frame>,
    /// Opened for 10 bits, planar 4:2:0 (SVT-AV1): its picture, 10 bits in the low ones.
    pub(super) i420p10: Option<ffi::Frame>,
    /// For encoders that take planar 4:2:0 (OpenH264): the picture again, deinterleaved.
    pub(super) i420: Option<ffi::Frame>,
    /// More of the frame it is given, for while it still holds the last ones
    /// ([`write_anew`](ffi::Frame::write_anew)).
    pub(super) spare: Vec<ffi::Frame>,
    pub(super) codec: Codec,
    pub(super) size: (usize, usize),
    /// Seconds converting, seconds uploading and encoding, pictures: logged every 10 s.
    pub(super) timing: (f64, f64, u32),
    /// Of the seconds converting, those getting a frame to write.
    pub(super) timing_frame: f64,
    pub(super) timing_since: std::time::Instant,
    /// Pictures have been drawn into it on the GPU (said once).
    pub(super) drawn_on_gpu: bool,
    /// Why pictures came to it through memory, each reason said once.
    #[cfg(all(feature = "gpu", any(target_os = "linux", windows)))]
    pub(super) memory_said: Vec<FromMemory>,
    /// The picture that comes through memory next was refused on the GPU (and why, said).
    #[cfg(all(feature = "gpu", any(target_os = "linux", windows)))]
    pub(super) refused_on_gpu: bool,
    /// The pictures in the encoder's pipeline: (its index in the encoder, the pts it was
    /// given), so that an access unit given out later goes with its own picture's time.
    pub(super) in_pipeline: std::collections::VecDeque<(i64, i64)>,
    /// Keeps the VA-API device open as long as the encoder.
    pub(super) _device: Option<Arc<ffi::BufferRef>>,
    /// Closed captions for the next picture (A/53 `cc_data`).
    pub(super) captions: Vec<u8>,
}

/// Why an encoder's pictures come through memory and aren't drawn into it on the GPU.
#[cfg(all(feature = "gpu", any(target_os = "linux", windows)))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FromMemory {
    /// Switched off (`IDN_GPU_ENCODE=0`).
    SwitchedOff,
    /// It takes planar pictures: one on the CPU.
    Planar,
    /// It is of 8 bits and the picture of 16.
    Deeper,
    /// It gave no surface to draw into: it takes pictures from memory, or has none free.
    NoSurface,
    /// The pictures aren't on the GPU, or the one they are on isn't known.
    NotThere,
}

#[cfg(all(feature = "gpu", any(target_os = "linux", windows)))]
impl FromMemory {
    /// Why an encoder (`planar`: of planar pictures; `ten`: of 10 bits) isn't given a picture
    /// of `depth` on the GPU; `None`: it is, if it has a surface for it. (One of 10 bits takes
    /// both depths.)
    fn of(planar: bool, ten: bool, depth: Depth, off: bool) -> Option<FromMemory> {
        if off {
            Some(FromMemory::SwitchedOff)
        } else if planar {
            Some(FromMemory::Planar)
        } else if depth == Depth::Sixteen && !ten {
            Some(FromMemory::Deeper)
        } else {
            None
        }
    }

    fn why(self) -> &'static str {
        match self {
            FromMemory::SwitchedOff => "drawing on the GPU is switched off (IDN_GPU_ENCODE=0)",
            FromMemory::Planar => "it takes planar pictures, from memory only",
            FromMemory::Deeper => "pictures of 16 bits on the GPU, and it is of 8",
            FromMemory::NoSurface => "it has no surface on the GPU to draw into",
            FromMemory::NotThere => "one came that isn't on the GPU",
        }
    }
}

/// The longest an encoder's pipeline is taken to be: pictures in it longer than that are
/// forgotten (an encoder that dropped them gives nothing for them).
const PIPELINE_MAX: usize = 64;

impl FfEncoder {
    /// An encoder opened for `cfg`, with its pictures: NV12, P010 for 10 bits (R.24),
    /// planar 4:2:0 in 8 or 10 bits for one that takes that (`planar`). `device` is kept open as long as
    /// the encoder.
    pub(super) fn new(
        enc: ffi::Encoder,
        cfg: &EncoderConfig,
        device: Option<Arc<ffi::BufferRef>>,
        planar: bool,
    ) -> io::Result<FfEncoder> {
        let ten = cfg.depth == Depth::Sixteen;
        Ok(FfEncoder {
            enc,
            nv12: ffi::Frame::nv12(cfg.width, cfg.height)?,
            p010: (ten && !planar)
                .then(|| ffi::Frame::p010(cfg.width, cfg.height))
                .transpose()?,
            i420p10: (ten && planar)
                .then(|| {
                    let format = ff::AVPixelFormat::AV_PIX_FMT_YUV420P10LE;
                    ffi::Frame::alloc(cfg.width, cfg.height, format)
                })
                .transpose()?,
            i420: (planar && !ten)
                .then(|| ffi::Frame::i420(cfg.width, cfg.height))
                .transpose()?,
            spare: Vec::new(),
            codec: cfg.codec,
            size: (cfg.width, cfg.height),
            timing: (0.0, 0.0, 0),
            timing_frame: 0.0,
            timing_since: std::time::Instant::now(),
            drawn_on_gpu: false,
            #[cfg(all(feature = "gpu", any(target_os = "linux", windows)))]
            memory_said: Vec::new(),
            #[cfg(all(feature = "gpu", any(target_os = "linux", windows)))]
            refused_on_gpu: false,
            in_pipeline: std::collections::VecDeque::new(),
            _device: device,
            captions: Vec::new(),
            #[cfg(all(feature = "gpu", any(target_os = "linux", windows)))]
            gpu_writer: None,
            #[cfg(all(feature = "gpu", any(target_os = "linux", windows)))]
            gpu_writer_on: None,
            #[cfg(all(feature = "gpu", windows))]
            opened_on: None,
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

    /// A picture comes through memory for `why`: said the first time.
    #[cfg(all(feature = "gpu", any(target_os = "linux", windows)))]
    fn say_memory(&mut self, why: FromMemory) {
        if self.memory_said.contains(&why) {
            return;
        }
        self.memory_said.push(why);
        idn_open_protocol::log::log(&format!(
            "{} encoder {}x{}: pictures taken from memory, not drawn into it on the GPU: {}",
            self.codec.name(),
            self.size.0,
            self.size.1,
            why.why()
        ));
    }

    /// The picture on the GPU isn't drawn into it, for `why` (`None`: said already).
    #[cfg(all(feature = "gpu", any(target_os = "linux", windows)))]
    fn refuse_on_gpu(&mut self, why: Option<FromMemory>) {
        self.refused_on_gpu = true;
        if let Some(why) = why {
            self.say_memory(why);
        }
    }

    /// A picture came through memory: where none on the GPU was refused for it, none came.
    #[cfg(all(feature = "gpu", any(target_os = "linux", windows)))]
    fn came_through_memory(&mut self) {
        if !std::mem::take(&mut self.refused_on_gpu) {
            self.say_memory(FromMemory::NotThere);
        }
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
                "{} encoder {}x{}: {:.1} pictures/s, per picture convert {:.1} ms, upload + encode {:.1} ms (of the converting, getting a frame {:.1} ms)",
                self.codec.name(),
                self.size.0,
                self.size.1,
                n / self.timing_since.elapsed().as_secs_f64(),
                self.timing.0 * 1e3 / n,
                self.timing.1 * 1e3 / n,
                self.timing_frame * 1e3 / n
            ));
            self.timing = (0.0, 0.0, 0);
            self.timing_frame = 0.0;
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
pub(super) fn check_planes16(planes: &[Plane16], (w, h): (usize, usize)) -> io::Result<usize> {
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
    fn finish(&mut self) -> io::Result<Vec<Encoded>> {
        // (Its own, above.)
        FfEncoder::finish(self)
    }

    #[cfg(all(feature = "gpu", any(target_os = "linux", windows)))]
    fn encode_gpu(
        &mut self,
        picture: &idn_open_protocol::gpu::GpuPicture,
        hand: &idn_open_protocol::gpu::GpuHandIn,
        pts: i64,
        force_keyframe: bool,
    ) -> Option<io::Result<Vec<Encoded>>> {
        // (The application opened its GPU again, say: a writer of the old device can't take
        // the new one's pictures, and what the old one couldn't do the new one may.)
        let on = idn_open_protocol::gpu::device_key(&hand.device);
        // (Its own surfaces are the old device's: an error, and it is opened again.)
        #[cfg(windows)]
        if self.opened_on.is_some() && self.opened_on != on {
            return Some(Err(io::Error::other(
                "the encoder is on a GPU the application no longer gives",
            )));
        }
        if self.gpu_writer_on != on {
            self.gpu_writer = None;
            self.gpu_writer_on = on;
        }
        if matches!(self.gpu_writer, Some(Err(()))) {
            self.refuse_on_gpu(None);
            return None;
        }
        // (`IDN_GPU_ENCODE=0`: read back as before, to compare.)
        let planar = self.i420.is_some() || self.i420p10.is_some();
        let off = idn_common::switches::off("IDN_GPU_ENCODE");
        let why = FromMemory::of(planar, self.p010.is_some(), picture.desc.depth, off);
        if why.is_some() {
            self.refuse_on_gpu(why);
            return None;
        }
        let Some(hw) = self.enc.hw_surface() else {
            self.refuse_on_gpu(Some(FromMemory::NoSurface));
            return None;
        };
        if self.gpu_writer.is_none() {
            self.gpu_writer = Some(GpuWriter::new(hand, &hw).map_err(|e| {
                idn_open_protocol::log::log(&format!(
                    "{} encoder: {e}; pictures read back to encode",
                    self.codec.name()
                ));
            }));
        }
        let t0 = std::time::Instant::now();
        let Some(Ok(w)) = self.gpu_writer.as_mut() else {
            self.refuse_on_gpu(None);
            return None;
        };
        if let Err(e) = w.write(&hw, picture, self.size) {
            self.refused_on_gpu = true;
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
        planes: &[Plane16],
        pts: i64,
        force_keyframe: bool,
    ) -> io::Result<Vec<Encoded>> {
        let size = self.size;
        if self.p010.is_none() && self.i420p10.is_none() {
            return Err(io::Error::other("an encoder for 8 bits"));
        }
        let ch = check_planes16(planes, size)?;
        #[cfg(all(feature = "gpu", any(target_os = "linux", windows)))]
        self.came_through_memory();
        let t0 = std::time::Instant::now();
        if let Some(f) = self.i420p10.as_mut() {
            f.write_anew(&mut self.spare)?;
            self.timing_frame += t0.elapsed().as_secs_f64();
            p216_to_i420p10(planes, ch, f, size);
        } else if let Some(f) = self.p010.as_mut() {
            f.write_anew(&mut self.spare)?;
            self.timing_frame += t0.elapsed().as_secs_f64();
            p216_to_p010(planes, ch, f, size);
        }
        let t1 = std::time::Instant::now();
        let cc = std::mem::take(&mut self.captions);
        self.going_in(pts);
        let f = self.i420p10.as_ref().or(self.p010.as_ref());
        let f = f.expect("checked above");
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
        // (Its surfaces are P010: bytes written into them as NV12 made a broken picture.)
        if self.p010.is_some() || self.i420p10.is_some() {
            return Err(io::Error::other("an encoder for 10 bits"));
        }
        check_planes(planes, self.size)?;
        #[cfg(all(feature = "gpu", any(target_os = "linux", windows)))]
        self.came_through_memory();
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
                f.write_anew(&mut self.spare)?;
                self.timing_frame += t0.elapsed().as_secs_f64();
                to_i420(&planes[..3], f);
            } else {
                self.nv12.write_anew(&mut self.spare)?;
                self.timing_frame += t0.elapsed().as_secs_f64();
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
    src: &[Plane16],
    (w, h): (usize, usize),
    scaler: &mut Option<crate::ffi::Scaler>,
    scaled: &mut Option<crate::ffi::Frame>,
) -> io::Result<Vec<Plane16>> {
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
pub(super) fn p216_to_p010(src: &[Plane16], ch: usize, f: &ffi::Frame, (w, h): (usize, usize)) {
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

/// As [`p216_to_p010`], into a planar 4:2:0 frame of 10-bit samples in the low bits
/// (SVT-AV1's): the same ten bits of the same picture.
pub(super) fn p216_to_i420p10(src: &[Plane16], ch: usize, f: &ffi::Frame, (w, h): (usize, usize)) {
    let low = |from: &[u16], out: &mut [u16]| {
        for (o, &v) in out.iter_mut().zip(from) {
            *o = v >> 6;
        }
    };
    let cw = w.div_ceil(2);
    let (y, ys) = f.plane(0);
    for r in 0..h {
        // SAFETY: luma row r of the frame, w samples of two bytes (allocated w × h, rows
        // of `ys` bytes).
        let row = unsafe { std::slice::from_raw_parts_mut(y.add(r * ys) as *mut u16, w) };
        low(&src[0].data[r * w..r * w + w], row);
    }
    let mut c = vec![0u16; cw];
    for (k, plane) in src.iter().enumerate().take(3).skip(1) {
        let (p, ps) = f.plane(k);
        for r in 0..h.div_ceil(2) {
            chroma_420_row(&plane.data, (cw, ch), (w, h), r, &mut c);
            // SAFETY: row r of the frame's plane k, cw samples of two bytes (rows of `ps`
            // bytes).
            let row = unsafe { std::slice::from_raw_parts_mut(p.add(r * ps) as *mut u16, cw) };
            low(&c, row);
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
/// to the nearest. The one rule for every encoder's chroma (NV12, I420, P010, 10-bit planar).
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
        let cpu = |ff: &Ffmpeg, codec| cpu_encoder(ff, (codec, Depth::Eight), FOR_FILES);
        assert!(cpu_comes_first(true, cpu(&ff, Codec::H264)));
        assert!(!cpu_comes_first(false, cpu(&ff, Codec::H264)));
        assert!(!cpu_comes_first(true, cpu(&ff, Codec::Hevc)));
        ff.cpu_fallback = false;
        assert!(!cpu_comes_first(true, cpu(&ff, Codec::H264)));
    }

    /// The GPU's encoders in their order, then the CPU's; the CPU's first on a machine set
    /// to it, and never on the other side than asked for.
    #[test]
    fn the_encoders_are_tried_in_order() {
        use Backend::*;
        let gpus = [Vaapi, Vulkan];
        for (gpus, cpu, side, cpu_first, want) in [
            (
                &gpus[..],
                Some(X264),
                Side::Any,
                false,
                &[Vaapi, Vulkan, X264][..],
            ),
            (
                &gpus[..],
                Some(X264),
                Side::Any,
                true,
                &[X264, Vaapi, Vulkan][..],
            ),
            (
                &gpus[..],
                Some(X264),
                Side::Gpu,
                false,
                &[Vaapi, Vulkan][..],
            ),
            (&gpus[..], Some(X264), Side::Cpu, false, &[X264][..]),
            (&gpus[..], None, Side::Any, false, &[Vaapi, Vulkan][..]),
            (&gpus[..], None, Side::Cpu, false, &[][..]),
            (&[][..], Some(X264), Side::Any, false, &[X264][..]),
            (&[][..], Some(X264), Side::Gpu, false, &[][..]),
            // (An output set to the CPU has the CPU's as its own.)
            (&[X264][..], Some(X264), Side::Any, false, &[X264][..]),
        ] {
            assert_eq!(
                to_try(gpus, cpu, side, cpu_first),
                want,
                "{side:?} {cpu_first}"
            );
        }
    }

    /// 10 bits: the codec asked for where it has them, then HEVC; never H.264.
    #[test]
    fn ten_bits_fall_back_to_hevc() {
        assert_eq!(ten_bit_codecs(Codec::H264), [Codec::Hevc]);
        assert_eq!(ten_bit_codecs(Codec::Hevc), [Codec::Hevc]);
        assert_eq!(ten_bit_codecs(Codec::Av1), [Codec::Av1, Codec::Hevc]);
    }
}

#[cfg(test)]
mod ten_bit_tests {
    use super::*;

    /// A test picture of `w` × `h`, chroma rows for 4:2:2 or 4:2:0.
    fn picture((w, h): (usize, usize), ch: usize) -> Vec<Plane16> {
        let mut seed = 11u32;
        let mut plane = |w: usize, h: usize| Plane16 {
            width: w,
            height: h,
            data: (0..w * h)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 17;
                    seed ^= seed << 5;
                    seed as u16
                })
                .collect(),
        };
        let cw = w.div_ceil(2);
        vec![plane(w, h), plane(cw, ch), plane(cw, ch)]
    }

    /// The planar 10-bit picture (SVT-AV1's) holds the ten bits of the P010 one, at odd
    /// sizes and from 4:2:2 or 4:2:0.
    #[test]
    fn ten_bits_planar_are_p010s() {
        for (size, ch) in [
            ((64usize, 36usize), 36usize),
            ((64, 36), 18),
            ((63, 35), 35),
            ((63, 35), 18),
        ] {
            let (w, h) = size;
            let src = picture(size, ch);
            assert_eq!(check_planes16(&src, size).unwrap(), ch);
            let p010 = ffi::Frame::p010(w, h).unwrap();
            let format = ff::AVPixelFormat::AV_PIX_FMT_YUV420P10LE;
            let planar = ffi::Frame::alloc(w, h, format).unwrap();
            p216_to_p010(&src, ch, &p010, size);
            p216_to_i420p10(&src, ch, &planar, size);
            let row = |f: &ffi::Frame, k: usize, r: usize, n: usize| -> Vec<u16> {
                let (p, stride) = f.plane(k);
                // SAFETY: n samples of row r of plane k, all inside the frame.
                unsafe { std::slice::from_raw_parts(p.add(r * stride) as *const u16, n) }.to_vec()
            };
            let ten = |v: &[u16]| -> Vec<u16> { v.iter().map(|v| v >> 6).collect() };
            for r in 0..h {
                assert_eq!(row(&planar, 0, r, w), ten(&row(&p010, 0, r, w)));
            }
            let cw = w.div_ceil(2);
            for r in 0..h.div_ceil(2) {
                let both = ten(&row(&p010, 1, r, 2 * cw));
                for k in 0..2 {
                    let one: Vec<u16> = both.iter().skip(k).step_by(2).copied().collect();
                    assert_eq!(row(&planar, 1 + k, r, cw), one, "{w}x{h} plane {k} row {r}");
                }
            }
        }
    }

    /// A picture still held by an upload is left as it is, and the next one written into another
    /// frame; a held one that is let go is written again, and no more are made.
    #[test]
    fn a_held_picture_is_left_alone_and_its_frame_used_again() {
        let mut f = ffi::Frame::p010(64, 36).unwrap();
        let mut spare = Vec::new();
        let at = |f: &ffi::Frame| f.plane(0).0 as usize;
        // SAFETY: the first sample of plane 0 of a frame of 64 × 36, alive.
        let first = |f: &ffi::Frame| unsafe { *(f.plane(0).0 as *const u16) };
        let fill = |f: &ffi::Frame, v: u16| {
            let src = [(64, 36), (32, 18), (32, 18)].map(|(width, height)| Plane16 {
                width,
                height,
                data: vec![v; width * height],
            });
            p216_to_p010(&src, 18, f, (64, 36));
        };
        f.write_anew(&mut spare).unwrap();
        fill(&f, 1000);
        let one = at(&f);
        f.write_anew(&mut spare).unwrap();
        assert_eq!((at(&f), spare.len()), (one, 0), "nobody holds it");
        let held = ffi::Frame::new().unwrap();
        // SAFETY: both frames live; `held` takes references to `f`'s buffers.
        assert!(unsafe { ff::av_frame_ref(held.0, f.0) } >= 0);
        f.write_anew(&mut spare).unwrap();
        let two = at(&f);
        assert_ne!(two, one);
        fill(&f, 2000);
        assert_eq!((first(&held), first(&f)), (1000, 2000));
        drop(held);
        let held = ffi::Frame::new().unwrap();
        // SAFETY: as above.
        assert!(unsafe { ff::av_frame_ref(held.0, f.0) } >= 0);
        f.write_anew(&mut spare).unwrap();
        assert_eq!((at(&f), spare.len()), (one, 1), "the one let go");
        assert_eq!(first(&held), 2000);
    }

    /// An encoder of 10 bits takes pictures of 16 and of 8 on the GPU, one of 8 those of 8; and
    /// every picture that isn't drawn there has its reason.
    #[cfg(all(feature = "gpu", any(target_os = "linux", windows)))]
    #[test]
    fn what_is_not_drawn_on_the_gpu_has_a_reason() {
        let why = |planar, ten, depth| FromMemory::of(planar, ten, depth, false);
        assert_eq!(why(false, true, Depth::Sixteen), None);
        assert_eq!(why(false, true, Depth::Eight), None);
        assert_eq!(why(false, false, Depth::Eight), None);
        let deeper = Some(FromMemory::Deeper);
        assert_eq!(why(false, false, Depth::Sixteen), deeper);
        for (ten, depth) in [(false, Depth::Eight), (true, Depth::Sixteen)] {
            assert_eq!(why(true, ten, depth), Some(FromMemory::Planar));
            let off = FromMemory::of(false, ten, depth, true);
            assert_eq!(off, Some(FromMemory::SwitchedOff));
        }
    }

    /// Why pictures come through memory is said once an encoder, not for each picture; one
    /// refused on the GPU isn't said to be missing there too.
    #[cfg(all(feature = "gpu", any(target_os = "linux", windows)))]
    #[test]
    fn the_reason_is_said_once_an_encoder() {
        let ff = Ffmpeg::probe();
        let Some(b) = ff.cpu_h264() else {
            idn_common::testing::skip("h264", "no H.264 encoder on the CPU here");
            return;
        };
        let mut e = open_ff_encoder(&None, b, &test_config(Codec::H264), false).unwrap();
        for k in 0..3 {
            e.refuse_on_gpu(Some(FromMemory::Planar));
            e.encode(&test_picture(), Fourcc::Shq2, k, false).unwrap();
        }
        assert_eq!(e.memory_said, [FromMemory::Planar]);
        for k in 3..6 {
            e.encode(&test_picture(), Fourcc::Shq2, k, false).unwrap();
        }
        assert_eq!(e.memory_said, [FromMemory::Planar, FromMemory::NotThere]);
    }

    /// An encoder takes pictures of the depth it was opened for and refuses the others,
    /// and still works afterwards.
    #[test]
    fn an_encoder_refuses_pictures_of_another_depth() {
        let ff = Ffmpeg::probe();
        let deep: Vec<Plane16> = test_picture().iter().map(sixteen).collect();
        if let Some(b) = ff.cpu_h264() {
            let mut e = open_encoder(&None, b, &test_config(Codec::H264)).unwrap();
            assert!(e.encode16(&deep, 0, true).is_err());
            assert!(e.encode(&test_picture(), Fourcc::Shq2, 0, true).is_ok());
            let ten = EncoderConfig {
                depth: Depth::Sixteen,
                ..test_config(Codec::H264)
            };
            assert!(open_encoder(&None, b, &ten).is_err(), "no 10-bit H.264");
        }
        let Some(&(codec, b)) = ff.ten.first() else {
            idn_common::testing::skip("gpu-encoder", "no 10-bit encoder here");
            return;
        };
        let cfg = EncoderConfig {
            depth: Depth::Sixteen,
            ..test_config(codec)
        };
        let mut e = open_encoder(&ff.device_for(b), b, &cfg).unwrap();
        assert!(e.encode(&test_picture(), Fourcc::Shq2, 0, true).is_err());
        assert!(e.encode16(&deep, 0, true).is_ok());
    }

    /// What a 10-bit video says of its colours is what the encoder was told, SDR as well as
    /// HDR, and its samples are the ones put in: read back from the video itself, for every
    /// 10-bit encoder here.
    #[test]
    fn ten_bit_video_says_its_colours() {
        let ff = Ffmpeg::probe();
        if ff.ten.is_empty() {
            idn_common::testing::skip("gpu-encoder", "no 10-bit encoder here");
            return;
        }
        let deep: Vec<Plane16> = test_picture().iter().map(sixteen).collect();
        let hdr = |transfer| ColorConfig {
            matrix: Matrix::Bt2020,
            primaries: Primaries::Bt2020,
            transfer,
            ..Default::default()
        };
        let mut read = 0;
        for &(codec, b) in &ff.ten {
            for color in [
                ColorConfig::default(),
                hdr(Transfer::Pq),
                hdr(Transfer::Hlg),
            ] {
                let cfg = EncoderConfig {
                    depth: Depth::Sixteen,
                    color,
                    ..test_config(codec)
                };
                let what = format!("{} {} {color:?}", codec.name(), b.label());
                let mut e = open_ff_encoder(&ff.device_for(b), b, &cfg, false).unwrap();
                let mut units = Vec::new();
                for i in 0..6 {
                    units.extend(e.encode16(&deep, i, i == 0).unwrap());
                }
                units.extend(e.finish().unwrap());
                assert!(!units.is_empty(), "{what}");
                // (FFmpeg's own AV1 decoder only drives a GPU's: no picture from it here.)
                let Ok(mut d) = ffi::Decoder::open(codec_id(codec), None) else {
                    continue;
                };
                let picture = units
                    .iter()
                    .zip(0..)
                    .find_map(|(u, i)| d.decode_frame(&u.data, i).ok().flatten());
                let Some((f, _)) = picture else {
                    assert_eq!(codec, Codec::Av1, "{what}: no picture");
                    continue;
                };
                let (_, space, primaries, trc) = ffi::color_words(&color);
                let d = f.description();
                assert!(
                    d.format == ff::AVPixelFormat::AV_PIX_FMT_YUV420P10LE,
                    "{what}"
                );
                assert!(
                    d.space == space && d.primaries == primaries && d.trc == trc,
                    "{what}: {d:?}"
                );
                let (y, stride) = f.plane(0);
                // SAFETY: the sample in the middle of the 256 × 144 picture's luma.
                let v = unsafe { *(y.add(72 * stride) as *const u16).add(128) };
                assert!(v.abs_diff(64 << 2) <= 8, "{what}: {v}");
                read += 1;
            }
        }
        if read == 0 {
            idn_common::testing::skip("ffmpeg", "nothing here decodes what it encodes");
        }
    }

    /// The HDR opening: a running stream keeps its codec, one that asks for H.264 gets HEVC,
    /// and without any 10-bit encoder it is an error (the caller goes on in 8 bits).
    #[test]
    fn an_hdr_output_opens_in_ten_bits() {
        let mut ff = Ffmpeg::probe();
        let open = |ff: &Ffmpeg, codec, running| {
            let cfg = test_config(codec);
            open_encoder_for_files_hdr(ff, &cfg, Transfer::Pq, false, running)
                .map(|e| e.parameters().unwrap().codec())
        };
        let hevc = !ff.works_on_gpu(Codec::Hevc, Depth::Sixteen).is_empty();
        if hevc {
            assert_eq!(open(&ff, Codec::H264, None).unwrap(), Some(Codec::Hevc));
            let on = Some(Codec::Hevc);
            assert_eq!(open(&ff, Codec::Av1, on).unwrap(), on);
        } else {
            idn_common::testing::skip("gpu-encoder", "no 10-bit HEVC encoder here");
        }
        ff.ten.clear();
        for codec in Codec::BEST_FIRST {
            assert!(open(&ff, codec, None).is_err());
        }
        assert!(!Codec::BEST_FIRST.iter().any(|&c| ff.encodes_ten_bits(c)));
    }
}
