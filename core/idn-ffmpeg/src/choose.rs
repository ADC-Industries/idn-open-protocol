//! Which encoders work on this machine and which one an output uses: the probe (each
//! candidate opened and fed a picture, in the preferred order; the rest kept as
//! alternatives, measured against it in the background: [`EncoderTrial`]), which take 10
//! bits, the device each opens on, an output's encoders as the processor and format say
//! (§N.13), and the CPU's H.264 for links and browsers.

use super::*;
use crate::encode::{
    FOR_FILES, cpu_encoder, encodes_ten, open_encoder, set_to_cpu, test_config, test_picture,
};
use idn_common::sync::LockOk as _;
use idn_open_protocol::picture::Depth;
use std::sync::Mutex;

mod measure;
pub use measure::EncoderTrial;

/// The GPU encoders in the order they are preferred: those that take pictures on the GPU
/// as they are (VA-API, NVENC through CUDA), then Vulkan Video, then the others.
const GPU_ORDER: [Backend; 6] = [
    Backend::Vaapi,
    Backend::NvencCuda,
    Backend::Nvenc,
    Backend::Vulkan,
    Backend::Amf,
    Backend::Qsv,
];

impl Ffmpeg {
    /// Finds what this machine encodes in hardware and decodes, on [`DEFAULT_DEVICE`]
    /// (or `IDN_VAAPI_DEVICE`) and NVENC. Takes a fraction of a second: each candidate
    /// encoder is opened and fed a picture.
    pub fn probe() -> Self {
        let path = idn_common::switches::value("IDN_VAAPI_DEVICE")
            .unwrap_or_else(|| DEFAULT_DEVICE.into());
        Self::probe_device(Some(&path))
    }

    /// As [`probe`](Self::probe), but only what this machine decodes: no encoder is looked
    /// for and none is there afterwards. For a program that only plays, and starts sooner
    /// so. `software`, or this machine's setting: it decodes in software alone, and no
    /// graphics device is touched. `opens` is called just before one is.
    pub fn probe_decoders(software: bool, opens: impl FnOnce()) -> Self {
        let set = || {
            DecoderChoice::env().or_else(|| {
                let machine = idn_open_protocol::node::video::machine();
                machine.decoding.map(Into::into)
            })
        };
        if software || set() == Some(DecoderChoice::Software) {
            let mut ff = Self::probe_with(None, false, false);
            ff.decode = Some(DecoderChoice::Software);
            return ff;
        }
        let path = idn_common::switches::value("IDN_VAAPI_DEVICE")
            .unwrap_or_else(|| DEFAULT_DEVICE.into());
        opens();
        Self::probe_with(Some(&path), false, true)
    }

    /// As [`probe`](Self::probe), with this VA-API render node (`None`: NVENC, AMF and
    /// Quick Sync only).
    pub fn probe_device(vaapi: Option<&str>) -> Self {
        Self::probe_with(vaapi, true, true)
    }

    /// `encode`: the encoders looked for too; `gpu_decode`: a GPU's decoder too.
    fn probe_with(vaapi: Option<&str>, encode: bool, gpu_decode: bool) -> Self {
        ffi::quiet();
        let device = vaapi.and_then(|p| ffi::vaapi_device(p).ok()).map(Arc::new);
        let vaapi_path = device.as_ref().and(vaapi).map(str::to_owned);
        // FFmpeg's Vulkan and CUDA devices (Linux): Vulkan Video, and NVENC fed CUDA
        // frames. The Vulkan device on the GPU wgpu would choose (by its name).
        #[cfg(target_os = "linux")]
        let facts = (encode && !idn_common::switches::off("IDN_VULKAN_ENCODE")).then(gpu_facts);
        #[cfg(target_os = "linux")]
        let gpu = facts
            .as_ref()
            .map(|f| f.as_ref().map(|(name, _)| name.clone()));
        #[cfg(target_os = "linux")]
        let (vulkan, cuda) = (
            gpu.as_ref()
                .and_then(|g| ffi::vulkan_device(g.as_deref()).ok().map(Arc::new)),
            encode
                .then(|| ffi::cuda_device().ok().map(Arc::new))
                .flatten(),
        );
        #[cfg(not(target_os = "linux"))]
        let (vulkan, cuda): (Option<Arc<ffi::BufferRef>>, Option<Arc<ffi::BufferRef>>) =
            (None, None);
        let dev_for = |b: Backend| match b {
            Backend::Vaapi => device.clone(),
            Backend::Vulkan => vulkan.clone(),
            Backend::NvencCuda => cuda.clone(),
            _ => None,
        };
        // Each codec's GPU encoders, the preferred first ([`GPU_ORDER`]); `IDN_GPU_ENCODER`
        // (vaapi, nvenc, nvenc-cuda, vulkan, amf, qsv) first of all.
        let mut order = GPU_ORDER.to_vec();
        if let Some(first) = backend_set() {
            order.retain(|b| *b != first);
            order.insert(0, first);
        }
        let mut encoders = Vec::new();
        let mut gpu_alternatives = Vec::new();
        let mut ten = Vec::new();
        let codecs = [Codec::H264, Codec::Hevc, Codec::Av1];
        for c in codecs.into_iter().filter(|_| encode) {
            for &b in &order {
                let dev = dev_for(b);
                if matches!(b, Backend::Vaapi | Backend::Vulkan | Backend::NvencCuda)
                    && dev.is_none()
                {
                    continue;
                }
                let works = open_encoder(&dev, b, &test_config(c))
                    .and_then(|mut e| e.encode(&test_picture(), Fourcc::Shq2, 0, true))
                    .is_ok_and(|out| !out.is_empty());
                if works {
                    if encoders.iter().any(|e: &(Codec, Backend)| e.0 == c) {
                        gpu_alternatives.push((c, b));
                    } else {
                        encoders.push((c, b));
                    }
                    if encodes_ten(&dev, b, c) {
                        ten.push((c, b));
                    }
                }
            }
        }
        // NVDEC on the encoders' CUDA device where there is one: a second CUDA context
        // costs every program its own share of the GPU's memory.
        let hw_decode = device
            .as_deref()
            .map(ffi::HwDecode::vaapi)
            .or_else(|| cuda.as_deref().map(ffi::HwDecode::cuda_on))
            .or_else(|| gpu_decode.then(ffi::HwDecode::cuda)?.ok())
            .or_else(|| gpu_decode.then(ffi::HwDecode::d3d11va)?.ok())
            .map(Arc::new);
        let decoders = decoder_order(
            |c| ffi::Decoder::open(codec_id(c), None).is_ok(),
            av1_in_software(),
            hw_decode.is_some(),
        );
        // The CPU's encoders: H.264 for links and browser viewing without a GPU one, and
        // each codec for outputs set to the CPU.
        // (Up to four pictures: an encoder with a frame in flight gives the first later.)
        // Kvazaar and SVT-AV1 print their banners straight to stderr (not through
        // FFmpeg's log), dozens of lines at every program's start: not while probing.
        let works = |b: Backend, c: Codec| {
            stderr_quiet(|| {
                open_encoder(&None, b, &test_config(c)).is_ok_and(|mut e| {
                    (0..4).any(|i| {
                        e.encode(&test_picture(), Fourcc::Shq2, i, i == 0)
                            .is_ok_and(|out| !out.is_empty())
                    })
                })
            })
        };
        let cpu = [Backend::OpenH264, Backend::X264]
            .into_iter()
            .find(|&b| encode && works(b, Codec::H264));
        let mut cpu_encoders: Vec<(Codec, Backend)> =
            cpu.map(|b| (Codec::H264, b)).into_iter().collect();
        for (c, b) in [
            (Codec::Hevc, Backend::Kvazaar),
            (Codec::Av1, Backend::SvtAv1),
        ] {
            if encode && works(b, c) {
                cpu_encoders.push((c, b));
                if stderr_quiet(|| encodes_ten(&None, b, c)) {
                    ten.push((c, b));
                }
            }
        }
        // What the encoders' trials are remembered for, where there are any to try.
        #[cfg(target_os = "linux")]
        let facts = facts.flatten();
        #[cfg(not(target_os = "linux"))]
        let facts: Option<(String, String)> = None;
        let driver = (!gpu_alternatives.is_empty())
            .then(|| facts.or_else(gpu_facts))
            .flatten()
            .map(|(_, driver)| Arc::from(driver));
        // The probe's Vulkan and CUDA devices kept only for an encoder chosen on them; for
        // an alternative only, made again if it is used; else none. Each held memory,
        // threads and a share of the GPU for the program's life (a CUDA context: hundreds
        // of MB of the card's memory). NVDEC keeps its own reference to the CUDA device.
        #[cfg(target_os = "linux")]
        let (vulkan, cuda) = {
            (
                LazyDevice::after_probe(
                    vulkan,
                    Backend::Vulkan,
                    &encoders,
                    &gpu_alternatives,
                    move || {
                        let g = gpu.as_ref()?;
                        ffi::vulkan_device(g.as_deref()).ok().map(Arc::new)
                    },
                ),
                LazyDevice::after_probe(
                    cuda,
                    Backend::NvencCuda,
                    &encoders,
                    &gpu_alternatives,
                    || ffi::cuda_device().ok().map(Arc::new),
                ),
            )
        };
        #[cfg(not(target_os = "linux"))]
        let (vulkan, cuda) = (LazyDevice::none(), LazyDevice::none());
        Ffmpeg {
            hw_decode,
            picture_rate: None,
            device,
            vaapi_path,
            encoders,
            gpu_alternatives,
            ten,
            trial: EncoderTrial::from_env(),
            driver,
            vulkan,
            cuda,
            cpu,
            cpu_encoders,
            // A machine set to the GPU (§N.13) never encodes files or streams on the CPU.
            cpu_fallback: idn_open_protocol::node::video::machine().processor
                != Some(idn_open_protocol::node::video::Processor::Gpu),
            decoders,
            decode: DecoderChoice::env(),
        }
    }

    /// A VA-API device of its own for an encoder. Mesa's VA-API driver takes one lock per
    /// device for every call, and a GPU decoder holds it while it waits for its picture:
    /// on the shared device a program and three ISOs encoded at 4–10 pictures/s next to
    /// four file players decoding on the GPU, and at 30 on their own devices. The shared
    /// device if a new one won't open.
    pub(crate) fn encode_device(&self) -> Option<Arc<ffi::BufferRef>> {
        self.vaapi_path
            .as_deref()
            .and_then(|p| ffi::vaapi_device(p).ok().map(Arc::new))
            .or_else(|| self.device.clone())
    }

    /// The hardware that encodes each codec.
    pub fn encoders(&self) -> &[(Codec, Backend)] {
        &self.encoders
    }

    /// The other GPU encoders that work here (each codec's, after the one used).
    pub fn gpu_alternatives(&self) -> &[(Codec, Backend)] {
        &self.gpu_alternatives
    }

    /// The encoders that take 10-bit pictures here ([`Depth::Sixteen`]): each codec's on the
    /// GPU, as they are preferred, then the CPU's.
    pub fn ten_bit_encoders(&self) -> &[(Codec, Backend)] {
        &self.ten
    }

    /// How a codec's GPU encoders are measured against each other where several work
    /// ([`EncoderTrial`]); `None`: not at all, the usual one first. By default as
    /// [`EncoderTrial::default`] says, or not with `IDN_ENCODER_TRIAL=0` or an encoder
    /// named by `IDN_GPU_ENCODER`.
    pub fn set_encoder_trial(&mut self, trial: Option<EncoderTrial>) {
        self.trial = trial;
    }

    /// The encoders of `c` chosen here that take pictures of `depth`: the one used, then the
    /// others that work, in the usual order. None where there is no first one (no GPU
    /// encoder, or another codec forced).
    pub(crate) fn works_on_gpu(&self, c: Codec, depth: Depth) -> Vec<Backend> {
        let Some(&(_, first)) = self.encoders.iter().find(|e| e.0 == c) else {
            return Vec::new();
        };
        let mut all = vec![first];
        for &(_, b) in self.gpu_alternatives.iter().filter(|e| e.0 == c) {
            if !all.contains(&b) {
                all.push(b);
            }
        }
        if depth == Depth::Sixteen {
            all.retain(|&b| self.ten.contains(&(c, b)));
        }
        all
    }

    /// As [`works_on_gpu`](Self::works_on_gpu) for an output of `cfg`, in the order to try
    /// them: as measured, where they were.
    pub(crate) fn gpu_encoders(&self, cfg: &EncoderConfig) -> Vec<Backend> {
        measure::order(self, cfg, self.works_on_gpu(cfg.codec, cfg.depth))
    }

    /// A GPU encoder was opened for `cfg`: where others work too and weren't measured at
    /// this size yet, they are, in the background, for the next one.
    pub(crate) fn try_encoders_later(&self, cfg: &EncoderConfig) {
        measure::later(self, cfg);
    }

    /// The codec a file or stream output is best encoded in here, of those its receiver takes
    /// (`theirs`), for pictures of `depth`: the best the GPU encodes
    /// ([`Codec::BEST_FIRST`]), else the lightest the CPU does; the CPU's first on a machine
    /// set to it (§N.13). `None`: none of them.
    pub fn best_codec(&self, theirs: &[Codec], depth: Depth) -> Option<Codec> {
        let gpu = Codec::BEST_FIRST
            .into_iter()
            .find(|c| theirs.contains(c) && !self.works_on_gpu(*c, depth).is_empty());
        let cpu = [Codec::H264, Codec::Hevc, Codec::Av1]
            .into_iter()
            .find(|c| theirs.contains(c) && cpu_encoder(self, (*c, depth), FOR_FILES).is_some());
        if set_to_cpu() {
            cpu.or(gpu)
        } else {
            gpu.or(cpu)
        }
    }

    /// The device an encoder of `b` opens on: VA-API's (one of its own), FFmpeg's
    /// Vulkan or CUDA device; none for the others.
    pub(crate) fn device_for(&self, b: Backend) -> Option<Arc<ffi::BufferRef>> {
        match b {
            Backend::Vaapi => self.encode_device(),
            Backend::Vulkan => self.vulkan.get(),
            Backend::NvencCuda => self.cuda.get(),
            _ => None,
        }
    }

    /// As [`device_for`](Self::device_for), for an encoder that is only tried: a device made
    /// for it isn't kept.
    pub(crate) fn lend_device(&self, b: Backend) -> Option<Arc<ffi::BufferRef>> {
        match b {
            Backend::Vulkan => self.vulkan.lent(),
            Backend::NvencCuda => self.cuda.lent(),
            _ => self.device_for(b),
        }
    }

    /// Notes whether an encoder opened on [`device_for`](Self::device_for)`(b)`: one that
    /// keeps failing there gets a new device.
    pub(crate) fn opened_on(&self, b: Backend, ok: bool) {
        match b {
            Backend::Vulkan => self.vulkan.opened(ok),
            Backend::NvencCuda => self.cuda.opened(ok),
            _ => {}
        }
    }

    /// The same machine's FFmpeg with `b` as `c`'s only GPU encoder (it must work here: one of
    /// [`encoders`](Self::encoders) or [`gpu_alternatives`](Self::gpu_alternatives)).
    pub fn with_encoder(&self, c: Codec, b: Backend) -> Self {
        let mut f = self.with_decoder(self.decode.unwrap_or_default());
        f.decode = self.decode;
        f.encoders.retain(|e| e.0 != c);
        f.encoders.push((c, b));
        f.gpu_alternatives.retain(|e| e.0 != c);
        f.ten.retain(|e| e.0 != c || e.1 == b || e.1.on_cpu());
        f
    }

    /// The CPU's encoder of each codec it has.
    pub fn cpu_encoders(&self) -> &[(Codec, Backend)] {
        &self.cpu_encoders
    }

    /// The same machine's FFmpeg, encoding for an output as `processor` and `format`
    /// say (§N.13): the GPU's encoders (automatic: the GPU's, or the CPU's for a format
    /// the GPU hasn't), or the CPU's; only `format`'s codec when it forces one. No
    /// encoders at all for SpeedHQ only.
    pub fn for_output(
        &self,
        processor: idn_open_protocol::node::video::Processor,
        format: idn_open_protocol::node::video::Format,
    ) -> Self {
        use idn_open_protocol::node::video::{Format, Processor};
        let mut f = self.with_decoder(self.decode.unwrap_or_default());
        f.decode = self.decode;
        let forced = format.codec();
        f.encoders = match (processor, forced) {
            (_, None) if format == Format::SpeedHq => Vec::new(),
            (Processor::Cpu, _) => self.cpu_encoders.clone(),
            (Processor::Gpu, _) => self.encoders.clone(),
            // Automatic with a format forced: the GPU's, else the CPU's.
            (Processor::Auto, Some(c)) => self
                .encoders
                .iter()
                .chain(self.cpu_encoders.iter())
                .find(|e| e.0 == c)
                .copied()
                .into_iter()
                .collect(),
            (Processor::Auto, None) => self.encoders.clone(),
        };
        // The others to try after them, and those that take 10 bits, of the same kind.
        match processor {
            _ if format == Format::SpeedHq => {
                f.gpu_alternatives.clear();
                f.ten.clear();
            }
            Processor::Cpu => {
                f.gpu_alternatives.clear();
                f.ten.retain(|e| e.1.on_cpu());
            }
            Processor::Gpu => f.ten.retain(|e| !e.1.on_cpu()),
            Processor::Auto => {}
        }
        if let Some(c) = forced {
            for l in [&mut f.encoders, &mut f.gpu_alternatives, &mut f.ten] {
                l.retain(|e| e.0 == c);
            }
        }
        // The GPU asked for: no CPU encoder in its place.
        f.cpu_fallback = processor != Processor::Gpu;
        f
    }

    /// Whether a file or stream output takes the CPU's encoder where the GPU has none.
    pub fn cpu_fallback(&self) -> bool {
        self.cpu_fallback
    }

    /// The codecs a file or stream output can be encoded in here: the GPU's, and the
    /// CPU's where it may take them ([`Ffmpeg::cpu_fallback`]).
    pub fn file_codecs(&self) -> Vec<Codec> {
        let mut c: Vec<Codec> = self.encoders.iter().map(|e| e.0).collect();
        if self.cpu_fallback {
            for e in &self.cpu_encoders {
                if !c.contains(&e.0) {
                    c.push(e.0);
                }
            }
        }
        c
    }

    /// The CPU H.264 encoder here, if any (OpenH264, else libx264).
    pub fn cpu_h264(&self) -> Option<Backend> {
        self.cpu
    }

    /// An H.264 encoder for `cfg` (site links, browser viewing, remote support, which
    /// need H.264 whatever the machine has; idn-node.md §N.13), opened as every
    /// encoder is ([`crate::encode::open_video_encoder`]): the GPU's, else the CPU's; on a
    /// machine set to the CPU (§N.13) the CPU's first. Which one it is.
    pub fn h264(&self, cfg: &EncoderConfig) -> io::Result<(Box<dyn VideoEncoder>, Backend)> {
        let cfg = EncoderConfig {
            codec: Codec::H264,
            ..cfg.clone()
        };
        let need = crate::encode::Need {
            global_header: false,
            must_have: true,
            at_leisure: false,
        };
        let (e, b, _) =
            crate::encode::open_video_encoder(self, &cfg, crate::encode::Side::Any, need)?;
        let e: Box<dyn VideoEncoder> = Box::new(e);
        Ok((e, b))
    }
}

/// An output's compressed video as the program's own choices (`own_encoding`,
/// `own_format`) and, where it made none, the machine's video settings (§N.13) say:
/// `None` for SpeedHQ only, or where nothing here encodes what was chosen. The policy
/// is fixed (the site's `codec.policy` doesn't change it) when a format is forced.
pub fn output_codec(
    ff: &Arc<Ffmpeg>,
    own_encoding: Option<idn_open_protocol::node::video::Encoding>,
    own_format: Option<idn_open_protocol::node::video::Format>,
) -> Option<idn_open_protocol::codec::CodecOutput> {
    use idn_open_protocol::codec::{CodecOutput, CodecPolicy};
    use idn_open_protocol::node::video::{Encoding, Format, Processor, machine};
    let m = machine();
    let encoding = own_encoding.or(m.encoding).unwrap_or(Encoding::Auto);
    // (`cpu`, as it was: SpeedHQ only.)
    let format = match own_format.or(m.format) {
        _ if own_encoding == Some(Encoding::Cpu) => Format::SpeedHq,
        Some(f) => f,
        None if encoding == Encoding::Cpu => Format::SpeedHq,
        None => Format::Auto,
    };
    let processor = m.processor.unwrap_or(Processor::Auto);
    let (policy, fixed) = match format {
        Format::SpeedHq => return None,
        Format::Auto => (encoding.policy()?, false),
        _ => (CodecPolicy::Force, true),
    };
    let chosen = Arc::new(ff.for_output(processor, format));
    if idn_open_protocol::codec::EncoderFactory::codecs(&*chosen).is_empty() {
        if let Some(c) = format.codec() {
            idn_open_protocol::log::log(&format!(
                "no {} encoder on the {} here: SpeedHQ instead",
                c.name(),
                if processor == Processor::Cpu {
                    "CPU"
                } else {
                    "GPU or CPU"
                }
            ));
        }
        return None;
    }
    Some(CodecOutput {
        policy,
        fixed,
        ..CodecOutput::new(chosen)
    })
}

/// The backend `IDN_GPU_ENCODER` names, if it names one.
fn backend_set() -> Option<Backend> {
    idn_common::switches::value("IDN_GPU_ENCODER").and_then(|v| backend_named(&v))
}

/// The GPU's backend called `v` ([`Backend::key`]).
fn backend_named(v: &str) -> Option<Backend> {
    GPU_ORDER.into_iter().find(|b| b.key() == v)
}

/// The codecs to decode, the one to ask a source for first in front
/// ([`Codec::BEST_FIRST`]), of those whose decoder `opens`. FFmpeg's own AV1 decoder only
/// drives a GPU's: without another (`av1_in_software`) AV1 is the last to ask for (not every
/// GPU that decodes has it), and isn't there without a GPU that decodes (`gpu`).
fn decoder_order(opens: impl Fn(Codec) -> bool, av1_in_software: bool, gpu: bool) -> Vec<Codec> {
    let mut all: Vec<Codec> = Codec::BEST_FIRST
        .into_iter()
        .filter(|&c| opens(c))
        .collect();
    if !av1_in_software && let Some(i) = all.iter().position(|&c| c == Codec::Av1) {
        all.remove(i);
        if gpu {
            all.push(Codec::Av1);
        }
    }
    all
}

/// Whether this FFmpeg decodes AV1 on the CPU: the decoder it takes is a library's
/// (`libdav1d`, `libaom-av1`), not its own.
fn av1_in_software() -> bool {
    // SAFETY: a lookup in FFmpeg's table of codecs, checked for null; a codec's name is a
    // C string that lives as long as the program.
    unsafe {
        let d = ff::avcodec_find_decoder(codec_id(Codec::Av1));
        !d.is_null()
            && std::ffi::CStr::from_ptr((*d).name)
                .to_bytes()
                .starts_with(b"lib")
    }
}

/// The GPU wgpu would choose (high performance): its name, and it with its driver and
/// FFmpeg's version, in one line (what a measurement on it holds for). On Linux the
/// Vulkan one, for FFmpeg's Vulkan device to be on the same.
#[cfg(feature = "gpu")]
fn gpu_facts() -> Option<(String, String)> {
    let a = idn_open_protocol::gpu::adapter(&idn_open_protocol::gpu::AdapterOpts {
        backends: cfg!(target_os = "linux").then_some(wgpu::Backends::VULKAN),
        ..Default::default()
    })
    .ok()?;
    let i = a.get_info();
    // SAFETY: a plain call without arguments.
    let ffmpeg = unsafe { ff::avcodec_version() } >> 16;
    let all = format!("{} {} {} ffmpeg {ffmpeg}", i.name, i.driver, i.driver_info);
    let words: Vec<&str> = all.split_whitespace().collect();
    let line = words.join(" ");
    Some((i.name, line))
}
#[cfg(not(feature = "gpu"))]
fn gpu_facts() -> Option<(String, String)> {
    None
}

/// The name of the GPU wgpu would choose.
#[cfg(target_os = "linux")]
pub(crate) fn gpu_name() -> Option<String> {
    gpu_facts().map(|(name, _)| name)
}

/// A GPU device for encoders: the probe's, kept; or made when first asked for (an
/// alternative encoder's, used only if the preferred one is set aside); or none. Made again
/// after [`REMAKE_AFTER`] encoders in a row wouldn't open on it (its driver was reset).
pub(crate) struct LazyDevice {
    kept: Mutex<Kept>,
    /// An encoder that works here uses it.
    used: bool,
    make: Box<dyn Fn() -> Option<Arc<ffi::BufferRef>> + Send + Sync>,
}

/// How many encoders in a row wouldn't open on a device before it is made again.
const REMAKE_AFTER: u32 = 3;

#[derive(Default)]
struct Kept {
    /// The device, once made (`None` in it: it couldn't be).
    device: Option<Option<Arc<ffi::BufferRef>>>,
    /// Encoders that wouldn't open on it, since one did.
    failed: u32,
}

impl LazyDevice {
    // (Used off Linux only: no VA-API device there.)
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    pub(crate) fn none() -> Arc<Self> {
        Arc::new(LazyDevice {
            kept: Mutex::default(),
            used: false,
            make: Box::new(|| None),
        })
    }

    /// After the probe: `probed` kept if an encoder chosen uses `b`, dropped and made again
    /// on demand if only an alternative does, dropped for good otherwise.
    // (Used on Linux only: the VA-API device.)
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn after_probe(
        probed: Option<Arc<ffi::BufferRef>>,
        b: Backend,
        encoders: &[(Codec, Backend)],
        alternatives: &[(Codec, Backend)],
        make: impl Fn() -> Option<Arc<ffi::BufferRef>> + Send + Sync + 'static,
    ) -> Arc<Self> {
        let chosen = encoders.iter().any(|e| e.1 == b);
        Arc::new(LazyDevice {
            kept: Mutex::new(Kept {
                device: chosen.then_some(probed),
                failed: 0,
            }),
            used: chosen || alternatives.iter().any(|e| e.1 == b),
            make: Box::new(make),
        })
    }

    pub(crate) fn get(&self) -> Option<Arc<ffi::BufferRef>> {
        if !self.used {
            return None;
        }
        let mut kept = self.kept.lock_ok();
        kept.device.get_or_insert_with(|| (self.make)()).clone()
    }

    /// The device as it is kept, or one made now and not kept: for an encoder only tried,
    /// after which the device of one that isn't used would stay for the program's life.
    fn lent(&self) -> Option<Arc<ffi::BufferRef>> {
        if !self.used {
            return None;
        }
        let kept = self.kept.lock_ok().device.clone();
        kept.unwrap_or_else(|| (self.make)())
    }

    /// Whether an encoder just opened on it. (Those open keep their own hold of a device let
    /// go of here.)
    fn opened(&self, ok: bool) {
        let mut kept = self.kept.lock_ok();
        kept.failed = if ok { 0 } else { kept.failed + 1 };
        if kept.failed >= REMAKE_AFTER {
            *kept = Kept::default();
        }
    }
}

/// Runs `f` with this process's stderr sent to /dev/null (Linux): for libraries that write
/// there themselves. Others' lines in those milliseconds are lost too, so only for the
/// probe. Elsewhere `f` as it is.
fn stderr_quiet<T>(f: impl FnOnce() -> T) -> T {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _one = ONE.lock_ok();
        let Ok(null) = std::fs::OpenOptions::new().write(true).open("/dev/null") else {
            return f();
        };
        // SAFETY: plain descriptor calls; fd 2 is put back before returning.
        let saved = unsafe { libc::dup(2) };
        // SAFETY: as above; `null` stays open for the call.
        if saved < 0 || unsafe { libc::dup2(null.as_raw_fd(), 2) } < 0 {
            if saved >= 0 {
                // SAFETY: `saved` is the descriptor dup gave above, ours to close.
                unsafe { libc::close(saved) };
            }
            return f();
        }
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
        // SAFETY: fd 2 put back from `saved`, which is then ours to close.
        unsafe {
            libc::dup2(saved, 2);
            libc::close(saved);
        }
        r.unwrap_or_else(|p| std::panic::resume_unwind(p))
    }
    #[cfg(not(target_os = "linux"))]
    f()
}

#[cfg(test)]
mod device_tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A device that encoders keep failing on is made again; one that no encoder here uses
    /// never is made.
    #[test]
    fn a_device_that_fails_is_made_again() {
        let made = Arc::new(AtomicU32::new(0));
        let device = |alternatives: &[(Codec, Backend)]| {
            let n = made.clone();
            LazyDevice::after_probe(None, Backend::Vulkan, &[], alternatives, move || {
                n.fetch_add(1, Ordering::Relaxed);
                None
            })
        };
        let count = || made.load(Ordering::Relaxed);
        let unused = device(&[]);
        assert!(unused.get().is_none());
        assert_eq!(count(), 0);
        let d = device(&[(Codec::H264, Backend::Vulkan)]);
        for (ok, n) in [
            (false, 1),
            (false, 1),
            (true, 1),
            (false, 1),
            (false, 1),
            (false, 1),
        ] {
            let _ = d.get();
            assert_eq!(count(), n);
            d.opened(ok);
        }
        let _ = d.get();
        assert_eq!(count(), 2);
    }
}

#[cfg(test)]
mod order_tests {
    use super::*;
    use crate::encode::Side;
    use idn_open_protocol::node::video::{Format, Processor};

    /// A machine with these encoders and no others, none of them opened.
    fn machine() -> Ffmpeg {
        let mut ff = Ffmpeg::probe_decoders(true, || {});
        ff.encoders = vec![(Codec::H264, Backend::Vaapi), (Codec::Hevc, Backend::Vaapi)];
        ff.gpu_alternatives = vec![
            (Codec::H264, Backend::Vulkan),
            (Codec::Hevc, Backend::Vulkan),
        ];
        ff.cpu_encoders = vec![
            (Codec::H264, Backend::OpenH264),
            (Codec::Av1, Backend::SvtAv1),
        ];
        ff.ten = vec![
            (Codec::Hevc, Backend::Vulkan),
            (Codec::Av1, Backend::SvtAv1),
        ];
        ff.cpu_fallback = true;
        ff.trial = None;
        ff
    }

    /// Each depth's encoders: all that work for 8 bits, for 10 those that do them, the CPU's
    /// after them; whether 10 bits work is answered for the encoders an output has.
    #[test]
    fn each_depth_has_its_encoders() {
        use Backend::*;
        let ff = machine();
        assert_eq!(ff.works_on_gpu(Codec::Hevc, Depth::Eight), [Vaapi, Vulkan]);
        assert_eq!(ff.works_on_gpu(Codec::Hevc, Depth::Sixteen), [Vulkan]);
        assert!(ff.works_on_gpu(Codec::H264, Depth::Sixteen).is_empty());
        assert!(ff.works_on_gpu(Codec::Av1, Depth::Eight).is_empty());
        let cpu = |c, depth| cpu_encoder(&ff, (c, depth), FOR_FILES);
        assert_eq!(cpu(Codec::H264, Depth::Eight), Some(OpenH264));
        assert_eq!(cpu(Codec::H264, Depth::Sixteen), None);
        assert_eq!(cpu(Codec::Av1, Depth::Sixteen), Some(SvtAv1));
        assert_eq!(
            cpu(Codec::Hevc, Depth::Sixteen),
            None,
            "the GPU's isn't the CPU's"
        );
        assert!(ff.encodes_ten_bits(Codec::Hevc));
        assert!(!ff.encodes_ten_bits(Codec::H264));
        assert!(!ff.encodes_ten_bits(Codec::Av1), "only the CPU's");
        // Without the first, the others aren't used either.
        let mut none = machine();
        none.encoders.clear();
        assert!(none.works_on_gpu(Codec::Hevc, Depth::Eight).is_empty());
        assert!(!none.encodes_ten_bits(Codec::Hevc));
    }

    /// An output's settings hold for the alternatives and for 10 bits as for the first
    /// encoder; one named by the program is the only one.
    #[test]
    fn an_outputs_settings_hold_for_the_alternatives() {
        use Backend::*;
        let ff = machine();
        let hevc = |f: &Ffmpeg, depth| f.works_on_gpu(Codec::Hevc, depth);
        let f = ff.for_output(Processor::Auto, Format::Auto);
        assert_eq!(hevc(&f, Depth::Eight), [Vaapi, Vulkan]);
        assert_eq!(hevc(&f, Depth::Sixteen), [Vulkan]);
        let f = ff.for_output(Processor::Gpu, Format::Auto);
        assert_eq!(f.ten, [(Codec::Hevc, Vulkan)]);
        let f = ff.for_output(Processor::Cpu, Format::Auto);
        assert!(f.gpu_alternatives.is_empty());
        assert_eq!(f.works_on_gpu(Codec::H264, Depth::Eight), [OpenH264]);
        assert!(f.encodes_ten_bits(Codec::Av1) && !f.encodes_ten_bits(Codec::Hevc));
        let f = ff.for_output(Processor::Auto, Format::SpeedHq);
        assert!(f.encoders.is_empty() && f.gpu_alternatives.is_empty() && f.ten.is_empty());
        let f = ff.with_encoder(Codec::Hevc, Vaapi);
        assert_eq!(hevc(&f, Depth::Eight), [Vaapi]);
        assert!(hevc(&f, Depth::Sixteen).is_empty());
        assert_eq!(f.works_on_gpu(Codec::H264, Depth::Eight), [Vaapi, Vulkan]);
    }

    /// The best codec both ends have: the GPU's best, else the CPU's lightest.
    #[test]
    fn the_best_codec_for_a_receiver() {
        if set_to_cpu() {
            idn_common::testing::skip("gpu-encoder", "this machine is set to the CPU");
            return;
        }
        let ff = machine();
        let all = Codec::BEST_FIRST;
        assert_eq!(ff.best_codec(&all, Depth::Eight), Some(Codec::Hevc));
        assert_eq!(ff.best_codec(&all, Depth::Sixteen), Some(Codec::Hevc));
        assert_eq!(
            ff.best_codec(&[Codec::H264], Depth::Eight),
            Some(Codec::H264)
        );
        assert_eq!(ff.best_codec(&[Codec::H264], Depth::Sixteen), None);
        assert_eq!(ff.best_codec(&[Codec::Av1], Depth::Eight), Some(Codec::Av1));
        assert_eq!(ff.best_codec(&[], Depth::Eight), None);
        let mut cpu = machine();
        cpu.encoders.clear();
        assert_eq!(cpu.best_codec(&all, Depth::Eight), Some(Codec::H264));
        assert_eq!(cpu.best_codec(&all, Depth::Sixteen), Some(Codec::Av1));
        cpu.cpu_fallback = false;
        assert_eq!(cpu.best_codec(&all, Depth::Eight), None);
    }

    /// The best codec first; AV1 last where only a GPU could decode it, and not at all
    /// without one.
    #[test]
    fn decoders_are_asked_for_the_best_first() {
        use Codec::*;
        let all = |_: Codec| true;
        assert_eq!(decoder_order(all, true, false), [Av1, Hevc, H264]);
        assert_eq!(decoder_order(all, false, true), [Hevc, H264, Av1]);
        assert_eq!(decoder_order(all, false, false), [Hevc, H264]);
        let no_hevc = |c: Codec| c != Hevc;
        assert_eq!(decoder_order(no_hevc, true, true), [Av1, H264]);
        assert_eq!(decoder_order(|c| c == H264, false, true), [H264]);
    }

    /// An encoder's name in a setting is its own, and only a GPU's.
    #[test]
    fn the_settings_names() {
        for b in GPU_ORDER {
            assert_eq!(backend_named(b.key()), Some(b));
        }
        for v in ["", "auto", "x264", "NVENC"] {
            assert_eq!(backend_named(v), None, "{v}");
        }
    }

    /// Where the usual GPU encoder doesn't open, the next one that works is taken: here one
    /// that can't open in its place (a driver that stopped working after the probe).
    #[test]
    fn the_next_encoder_opens_where_the_first_does_not() {
        let mut ff = Ffmpeg::probe();
        let Some(&(codec, works)) = ff.encoders.first() else {
            idn_common::testing::skip("gpu-encoder", "no GPU encoder here");
            return;
        };
        let broken = if works == Backend::Amf {
            Backend::Vaapi
        } else {
            Backend::Amf
        };
        ff.trial = None;
        ff.encoders = vec![(codec, broken)];
        ff.gpu_alternatives = vec![(codec, works)];
        let cfg = test_config(codec);
        let (_, b, cpu) =
            crate::encode::open_video_encoder(&ff, &cfg, Side::Gpu, FOR_FILES).unwrap();
        assert_eq!((b, cpu), (works, false));
        ff.gpu_alternatives.clear();
        assert!(crate::encode::open_video_encoder(&ff, &cfg, Side::Gpu, FOR_FILES).is_err());
    }
}
