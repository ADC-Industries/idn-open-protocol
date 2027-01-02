//! Decoders: opening one for a codec (on the GPU where it decodes it), and pictures out
//! of FFmpeg as the library's, on the GPU or the CPU.

use super::*;
use idn_open_protocol::codec::KeyframesFailed;
#[cfg(all(feature = "gpu", any(target_os = "linux", windows)))]
use idn_open_protocol::picture::Depth;

impl Ffmpeg {
    /// A decoder for `codec`, on the GPU where asked for and it decodes the codec.
    pub(super) fn open_ff(&self, codec: Codec) -> io::Result<FfDecoder> {
        if !self.decoders.contains(&codec) {
            return Err(io::Error::other(format!("no {} decoder", codec.name())));
        }
        // The GPU first where it decodes this codec (the rule: GPU first, then kept
        // by measuring), else software; software only when set to it.
        let choice = self.decoding();
        let dec = self
            .hw_decode
            .as_deref()
            .filter(|_| choice != DecoderChoice::Software)
            .and_then(|hw| ffi::Decoder::open(codec_id(codec), Some(hw)).ok());
        let dec = match dec {
            Some(d) => d,
            None => ffi::Decoder::open(codec_id(codec), None)?,
        };
        // Automatic with the GPU's decoder open: measured against software on the stream's
        // own pictures (`idn_open_protocol::choose`); else fixed.
        let measured = choice == DecoderChoice::Auto && dec.hardware;
        idn_open_protocol::log::log(&line_opened(
            codec.name(),
            dec.hardware,
            choice,
            self.hw_decode.as_deref(),
        ));
        let candidates = if measured {
            vec![Way::Gpu, Way::Software]
        } else if dec.hardware {
            vec![Way::Gpu]
        } else {
            vec![Way::Software]
        };
        let downloads = if dec.hardware {
            Some(start_downloads(codec)?)
        } else {
            None
        };
        Ok(FfDecoder {
            dec,
            codec,
            hw: self.hw_decode.clone(),
            downloads,
            retiring: None,
            waiting: std::collections::VecDeque::new(),
            sw: ffi::Frame::new()?,
            pace: Pace::default(),
            choice: Choice::new(candidates, -GPU_MAY_COST_MORE, decoded_by(codec.name())),
            want: None,
            keyframes_failed: KeyframesFailed::default(),
            gpu_refused: false,
            thin: self.picture_rate.and_then(Thin::new),
            wake: None,
            deep: false,
            #[cfg(all(feature = "gpu", any(target_os = "linux", windows)))]
            gpu: None,
            #[cfg(all(feature = "gpu", any(target_os = "linux", windows)))]
            last_gpu: None,
            #[cfg(all(feature = "gpu", any(target_os = "linux", windows)))]
            hand_in: None,
        })
    }
}

impl DecoderFactory for Ffmpeg {
    fn codecs(&self) -> Vec<Codec> {
        self.decoders.clone()
    }

    fn open(&self, codec: Codec) -> io::Result<Box<dyn VideoDecoder>> {
        Ok(Box::new(self.open_ff(codec)?))
    }

    /// As [`open`](Self::open); a VA-API decoder's pictures then stay on `gpu` (§E.27),
    /// converted there, where its device imports them (else downloaded as before).
    #[cfg(feature = "gpu")]
    fn open_gpu(
        &self,
        codec: Codec,
        gpu: &idn_open_protocol::gpu::GpuHandIn,
    ) -> io::Result<Box<dyn VideoDecoder>> {
        #[cfg(target_os = "linux")]
        {
            let mut d = self.open_ff(codec)?;
            let vaapi = self
                .hw_decode
                .as_deref()
                .is_some_and(|h| h.name == "VA-API");
            if vaapi {
                d.hand_in = Some(gpu.clone());
            }
            if d.dec.hardware && vaapi {
                match va_gpu::VaToGpu::new(gpu) {
                    Ok(g) => {
                        // Converted on the GPU, on the decoding thread: no downloads.
                        d.downloads = None;
                        d.gpu = Some(ToGpu::Va(g));
                        idn_open_protocol::log::log(&format!(
                            "{} decoder: pictures kept on the GPU",
                            codec.name()
                        ));
                    }
                    Err(e) => idn_open_protocol::log::log(&format!(
                        "{} decoder: {e}; downloaded",
                        codec.name()
                    )),
                }
            }
            Ok(Box::new(d))
        }
        // Windows: Direct3D 12 decoding on the application's own device, when it is on
        // Direct3D 12 (the switcher, displays and OBS are); else as before.
        #[cfg(windows)]
        {
            let hw = d3d12_gpu::device_of(gpu).and_then(|dev| match ffi::HwDecode::d3d12_on(dev) {
                Ok(h) => Some(Arc::new(h)),
                Err(e) => {
                    idn_open_protocol::log::log(&format!(
                        "{} decoder: {e}; pictures downloaded",
                        codec.name()
                    ));
                    None
                }
            });
            let Some(hw) = hw else {
                return DecoderFactory::open(self, codec);
            };
            let on_d3d12 = Ffmpeg {
                hw_decode: Some(hw),
                ..self.with_decoder(self.decoding())
            };
            let mut d = on_d3d12.open_ff(codec)?;
            d.hand_in = Some(gpu.clone());
            if d.dec.hardware {
                match d3d12_gpu::D3d12ToGpu::new(gpu) {
                    Ok(g) => {
                        d.downloads = None;
                        d.gpu = Some(ToGpu::D3d12(g));
                        idn_open_protocol::log::log(&format!(
                            "{} decoder: pictures kept on the GPU (Direct3D 12)",
                            codec.name()
                        ));
                    }
                    Err(e) => idn_open_protocol::log::log(&format!(
                        "{} decoder: {e}; downloaded",
                        codec.name()
                    )),
                }
            }
            Ok(Box::new(d))
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        {
            let _ = gpu;
            DecoderFactory::open(self, codec)
        }
    }

    fn open_software(&self, codec: Codec) -> io::Result<Box<dyn VideoDecoder>> {
        Ok(Box::new(
            self.with_decoder(DecoderChoice::Software).open_ff(codec)?,
        ))
    }

    /// In software, whatever the GPU does: a video its decoder doesn't take goes there by
    /// itself.
    fn decodes_ten_bits(&self, codec: Codec) -> bool {
        self.decoders.contains(&codec)
            && match ten_bits(codec) {
                TenBits::Software => true,
                TenBits::Gpu => {
                    self.hw_decode.is_some() && self.decoding() != DecoderChoice::Software
                }
                TenBits::No => false,
            }
    }

    fn decodes_aac(&self) -> bool {
        // SAFETY: a lookup in FFmpeg's codec table; only the pointer's nullness is used.
        unsafe { !ff::avcodec_find_decoder(ff::AVCodecID::AV_CODEC_ID_AAC).is_null() }
    }

    fn open_aac(&self, config: &[u8]) -> io::Result<Box<dyn AudioDecoder>> {
        open_aac(config)
    }
}

/// Where this FFmpeg's decoder for a codec decodes video of 10 bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TenBits {
    /// In software, and on a GPU that can.
    Software,
    /// On a GPU alone: it has no software of its own.
    Gpu,
    No,
}

/// [`TenBits`] of the decoder FFmpeg names `name`.
fn ten_bits_of(name: Option<&str>) -> TenBits {
    match name {
        Some("h264" | "hevc" | "libdav1d" | "libaom-av1" | "libgav1") => TenBits::Software,
        // (AV1's main profile has 10 bits: a GPU that decodes it takes them.)
        Some("av1") => TenBits::Gpu,
        _ => TenBits::No,
    }
}

/// [`TenBits`] of the decoder opened for `codec`, looked up once.
fn ten_bits(codec: Codec) -> TenBits {
    static KNOWN: std::sync::OnceLock<[TenBits; 3]> = std::sync::OnceLock::new();
    let [h264, hevc, av1] = *KNOWN.get_or_init(|| {
        [Codec::H264, Codec::Hevc, Codec::Av1].map(|c| ten_bits_of(ffi::decoder_name(codec_id(c))))
    });
    match codec {
        Codec::H264 => h264,
        Codec::Hevc => hevc,
        Codec::Av1 => av1,
    }
}

/// FFmpeg's AAC decoder for an AudioSpecificConfig.
pub(crate) fn open_aac(config: &[u8]) -> io::Result<Box<dyn AudioDecoder>> {
    Ok(Box::new(FfAac(ffi::AudioDec::open(
        ff::AVCodecID::AV_CODEC_ID_AAC,
        config,
    )?)))
}

/// FFmpeg's AAC decoder (§E.19.2).
pub(super) struct FfAac(ffi::AudioDec);

impl AudioDecoder for FfAac {
    fn decode(&mut self, frame: &[u8]) -> io::Result<Vec<Vec<f32>>> {
        self.0.decode(frame)
    }
}

/// A decoder's way (the network decoders' and the file player's): the GPU's decoder or
/// software, chosen by measuring (`idn_open_protocol::choose`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Way {
    Gpu,
    Software,
}

impl std::fmt::Display for Way {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Way::Gpu => "the GPU",
            Way::Software => "software",
        })
    }
}

impl idn_open_protocol::choose::Candidate for Way {
    const CPU: Self = Way::Software;
}

use idn_open_protocol::choose::Choice;

/// The share of software's CPU the GPU's decoder may cost more and still be kept (GPU
/// first; its pictures also leave the CPU free of the decode's threads). The network
/// decoders' and the file player's.
pub(crate) const GPU_MAY_COST_MORE: f64 = 0.10;

/// The measured choice's log line start for the codec FFmpeg names `name` (`h264`,
/// `vp9`): `h264 decoded by`.
pub(crate) fn decoded_by(name: &str) -> &'static str {
    match name {
        "h264" => "h264 decoded by",
        "hevc" => "hevc decoded by",
        "av1" => "av1 decoded by",
        "vp9" => "vp9 decoded by",
        "vp8" => "vp8 decoded by",
        "mpeg2video" => "mpeg2video decoded by",
        "mpeg4" => "mpeg4 decoded by",
        "vc1" => "vc1 decoded by",
        _ => "video decoded by",
    }
}

// The decoders' log lines, the same for the network decoders and the file player (which
// puts `player: ` before them). `name` is the codec's (`h264`).

/// A decoder opened: where it decodes, and whether that is measured.
pub(crate) fn line_opened(
    name: &str,
    hardware: bool,
    choice: DecoderChoice,
    hw: Option<&ffi::HwDecode>,
) -> String {
    let how = match (hardware, choice, hw) {
        (true, DecoderChoice::Auto, Some(hw)) => {
            format!("GPU ({}) first, measured against software", hw.name)
        }
        (true, _, Some(hw)) => format!("GPU ({})", hw.name),
        (false, DecoderChoice::Software, _) => "software".to_owned(),
        (false, _, Some(hw)) => format!("software (the GPU's ({}) didn't open)", hw.name),
        (false, _, None) => "software (no GPU decoder found)".to_owned(),
        (true, _, None) => "GPU".to_owned(),
    };
    format!("{name} decoder: {how}")
}

/// The measured choice moved to `to` (on the GPU decoder named `hw`), from a keyframe.
pub(crate) fn line_moved(name: &str, to: Way, hw: Option<&str>) -> String {
    match (to, hw) {
        (Way::Gpu, Some(hw)) => format!("{name} decoder: GPU ({hw}) from this keyframe on"),
        (Way::Gpu, None) => format!("{name} decoder: GPU from this keyframe on"),
        (Way::Software, _) => format!("{name} decoder: software from this keyframe on"),
    }
}

pub(crate) use idn_open_protocol::codec::line_refused;

pub(super) struct FfDecoder {
    pub(super) dec: ffi::Decoder,
    pub(super) codec: Codec,
    /// The GPU decoder, for moving to the GPU: kept open as long as the decoder, or until
    /// the GPU can't decode this video.
    pub(super) hw: Option<Arc<ffi::HwDecode>>,
    /// The time between access units.
    pub(super) pace: Pace,
    /// [`DecoderChoice::Auto`] with a GPU decoder: the GPU first, measured against
    /// software; else one way, fixed.
    pub(super) choice: Choice<Way>,
    /// The way the choice moved to, taken at the next keyframe (a decoder needs one to
    /// start).
    pub(super) want: Option<Way>,
    /// The keyframes the GPU's decoder failed in a row, for a caller that keeps the decoder
    /// after an error. An input and the site link open a new one: they count them themselves
    /// and ask for [`DecoderFactory::open_software`].
    keyframes_failed: KeyframesFailed,
    /// The GPU can't decode this video: software for good
    /// ([`VideoDecoder::gpu_refused`]).
    gpu_refused: bool,
    /// For GPU decoding: downloads and conversions on helper threads.
    pub(super) downloads: Option<NetDownloads>,
    /// The GPU's downloads after a move to software, until the pictures still with them
    /// are handed over (they came before the switch's keyframe; dropped, the move showed
    /// a skip).
    pub(super) retiring: Option<NetDownloads>,
    /// Pictures decoded in software while `retiring` still had pictures: handed over
    /// after those, in order.
    pub(super) waiting: std::collections::VecDeque<Decoded>,
    /// Scratch frame for downloads on this thread (software decoding has none).
    pub(super) sw: ffi::Frame,
    /// With [`Ffmpeg::with_picture_rate`]: the pictures handed over.
    pub(super) thin: Option<Thin>,
    /// Told when a download is done ([`VideoDecoder::wake_by`]).
    wake: Option<Wake>,
    /// Pictures above 8 bits keep their depth ([`VideoDecoder::keep_depth`]).
    deep: bool,
    /// Opened with the application's GPU ([`DecoderFactory::open_gpu`]): VA-API pictures
    /// kept there (§E.27), and the last one for [`VideoDecoder::take_gpu`].
    #[cfg(all(feature = "gpu", any(target_os = "linux", windows)))]
    pub(super) gpu: Option<ToGpu>,
    #[cfg(all(feature = "gpu", any(target_os = "linux", windows)))]
    pub(super) last_gpu: Option<idn_open_protocol::gpu::GpuPicture>,
    /// The application's GPU, kept for a move to VA-API under Auto: pictures then stay
    /// there too, not downloaded.
    #[cfg(all(feature = "gpu", any(target_os = "linux", windows)))]
    pub(super) hand_in: Option<idn_open_protocol::gpu::GpuHandIn>,
}

impl FfDecoder {
    /// Download helpers for this decoder, which wake whoever waits for its pictures.
    fn new_downloads(&self) -> io::Result<NetDownloads> {
        let d = start_downloads(self.codec)?;
        if let Some(wake) = &self.wake {
            d.wake_by(wake.clone());
        }
        Ok(d)
    }

    /// From now (a keyframe) on, `way`'s decoder.
    fn switch_to(&mut self, way: Way) -> io::Result<()> {
        if (way == Way::Gpu) == self.dec.hardware {
            return Ok(());
        }
        match way {
            Way::Gpu => {
                let Some((gpu, name)) = self.hw.as_deref().and_then(|hw| {
                    ffi::Decoder::open(codec_id(self.codec), Some(hw))
                        .ok()
                        .map(|d| (d, hw.name))
                }) else {
                    // It won't open again: software for good.
                    self.choice.gpu_failed();
                    return Ok(());
                };
                self.dec = gpu;
                self.keyframes_failed = KeyframesFailed::default();
                // Handed the application's GPU: converted there, as `open_gpu` does.
                #[cfg(all(feature = "gpu", any(target_os = "linux", windows)))]
                if let Some(h) = &self.hand_in {
                    self.gpu = ToGpu::for_decoder(name, h);
                }
                #[cfg(all(feature = "gpu", any(target_os = "linux", windows)))]
                let on_gpu = self.gpu.is_some();
                #[cfg(not(all(feature = "gpu", any(target_os = "linux", windows))))]
                let on_gpu = false;
                if !on_gpu {
                    self.downloads = Some(self.new_downloads()?);
                }
                idn_open_protocol::log::log(&line_moved(self.codec.name(), way, Some(name)));
            }
            Way::Software => {
                self.dec = ffi::Decoder::open(codec_id(self.codec), None)?;
                self.retire_downloads();
                self.let_surfaces_go();
                idn_open_protocol::log::log(&line_moved(self.codec.name(), way, None));
            }
        }
        Ok(())
    }

    /// The GPU can't decode this video (`why`): said, and software from here on, nothing
    /// measured any more.
    fn refused(&mut self, why: &dyn std::fmt::Display) {
        idn_open_protocol::log::log(&line_refused(self.codec.name(), why));
        self.dec.stay_in_software();
        self.retire_downloads();
        self.choice.gpu_failed();
        self.want = None;
        self.gpu_refused = true;
        self.let_surfaces_go();
        // Not taken again: the GPU's decoder is let go with it.
        self.hw = None;
    }

    /// Off the GPU: the decoder's surfaces imported there, and the pool they are from, let
    /// go (made again on a move back). They stayed in the GPU's memory while software
    /// decoded.
    fn let_surfaces_go(&mut self) {
        #[cfg(all(feature = "gpu", any(target_os = "linux", windows)))]
        {
            self.gpu = None;
        }
    }

    /// Off the GPU: its downloads kept until the pictures still with them are handed
    /// over ([`handed`](Self::handed)).
    fn retire_downloads(&mut self) {
        if let Some(d) = self.downloads.take()
            && !d.is_empty()
        {
            self.retiring = Some(d);
        }
    }

    /// The picture to hand over now, `new` the one just decoded in software: first the
    /// pictures the GPU's downloads still had at a move to software (waited for: a few,
    /// each a download long), then those decoded since, in order.
    fn handed(&mut self, new: Option<Decoded>) -> io::Result<Option<Decoded>> {
        if let Some(d) = new {
            self.waiting.push_back(d);
        }
        while let Some(old) = self.retiring.as_mut() {
            match old.next(true).map(|d| d.result) {
                Some(Ok(d)) => {
                    if old.is_empty() {
                        self.retiring = None;
                    }
                    return Ok(Some(d));
                }
                // One that failed is left out (the input waits for nothing on it).
                Some(Err(e)) => idn_open_protocol::log::log(&format!(
                    "{} decoder: a picture from the GPU: {e}",
                    self.codec.name()
                )),
                None => self.retiring = None,
            }
        }
        Ok(self.waiting.pop_front())
    }

    /// One access unit done: `size` the picture's (none came out), `secs` its time
    /// through the decoder (and its share of the downloads), `c0` the process's CPU
    /// before it (while measuring). Handed to the measured choice.
    fn measure(
        &mut self,
        size: Option<(usize, usize)>,
        secs: f64,
        c0: Option<std::time::Duration>,
    ) {
        let period = self.pace.interval;
        let Some((w, h)) = size.filter(|_| period > 0.0) else {
            return;
        };
        let way = if self.dec.hardware {
            Way::Gpu
        } else {
            Way::Software
        };
        let cpu = c0
            .map(|c| idn_open_protocol::process_cpu_time().saturating_sub(c))
            .unwrap_or_default();
        let step = self.choice.picture(
            (self.codec.fourcc(), w as u32, h as u32),
            way,
            cpu,
            (way == Way::Gpu).then_some(secs),
            (secs * 1e3) as f32,
            period,
        );
        if let Some(line) = step.log {
            idn_open_protocol::log::log(&line);
        }
        if let Some(w) = step.switch {
            self.want = Some(w);
        }
    }
}

impl VideoDecoder for FfDecoder {
    fn decode(&mut self, data: &[u8], keyframe: bool, pts: i64) -> io::Result<Option<Decoded>> {
        if let Some(t) = &mut self.thin {
            t.arrived(pts);
        }
        self.pace.arrived();
        // The measured choice moved: the other decoder from this keyframe on.
        if keyframe && let Some(w) = self.want.take() {
            self.switch_to(w)?;
        }
        let t0 = std::time::Instant::now();
        // The CPU a picture costs, while a way is being measured: the process's (FFmpeg's
        // decoding threads aren't the library's).
        let c0 = self
            .choice
            .trying()
            .then(idn_open_protocol::process_cpu_time);
        let frame = match self.dec.decode_frame(data, pts) {
            Ok(f) => {
                if f.is_some() {
                    self.keyframes_failed.picture_out();
                }
                f
            }
            // The GPU refused several keyframes in a row (a profile it lacks): software
            // from here on. An error on one keyframe, or on another frame, is a damaged or
            // unreferenced picture, not a reason to leave the GPU (a 4K stream joined
            // mid-way ended up decoded in software at 20 fps); the input waits for the next
            // keyframe.
            Err(e) if self.dec.hardware && keyframe && self.keyframes_failed.failed() => {
                let software = ffi::Decoder::open(codec_id(self.codec), None)?;
                self.refused(&e);
                self.dec = software;
                // The same keyframe again, in software: otherwise nothing shows until the
                // next one (seconds away on many cameras).
                self.dec.decode_frame(data, pts)?
            }
            Err(e) => return Err(e),
        };
        // Opened on the GPU, but FFmpeg decodes this video in software, with no error (H.264
        // High 10 on most GPUs). It was reported as the GPU's, and software measured against
        // software: which of the two won was chance.
        if let Some(what) = frame.as_ref().and_then(|(f, _)| self.dec.left_gpu(f)) {
            self.refused(&what);
        }
        // A picture not wanted: decoded (the next ones refer to it), nothing more.
        let frame = frame.filter(|(_, t)| self.thin.as_mut().is_none_or(|th| th.keep(*t)));
        let size = frame.as_ref().map(|(f, _)| f.size());
        let deep = self.deep;
        // Kept on the application's GPU (§E.27): converted there, here, and handed over
        // with the planes' sizes only. Should that fail, downloaded from then on.
        #[cfg(all(feature = "gpu", any(target_os = "linux", windows)))]
        if self.dec.hardware
            && let Some(g) = self.gpu.as_mut()
            && let Some((f, pts)) = &frame
        {
            let most = if deep { Depth::Sixteen } else { Depth::Eight };
            match g.picture(f, most) {
                Ok(pic) => {
                    let (w, h) = (pic.planes[0].width as usize, pic.planes[0].height as usize);
                    let (full_range, matrix) = colour_of(f);
                    // (4:2:0 or 4:2:2, as decoded.)
                    let d = Decoded {
                        width: w,
                        height: h,
                        planes: crate::gpu_planes::plane_sizes(&pic),
                        full_range,
                        matrix,
                        ..Default::default()
                    };
                    let d = finished(d, f, *pts);
                    self.last_gpu = Some(pic.with_color(colours(&d)));
                    self.measure(size, t0.elapsed().as_secs_f64(), c0);
                    return Ok(Some(d));
                }
                Err(e) => {
                    idn_open_protocol::log::log(&format!(
                        "{} decoder: {e}; downloaded from here on",
                        self.codec.name()
                    ));
                    self.gpu = None;
                    self.downloads = Some(self.new_downloads()?);
                }
            }
        }
        let Some(dl) = self.downloads.as_mut().filter(|_| self.dec.hardware) else {
            // In system memory already: converted here.
            let r = match frame {
                Some((f, pts)) => ffi::picture_of(&f, &self.sw, |p| from_ffmpeg_at(p, deep))?
                    .map(|d| Some(finished(d, &f, pts))),
                None => Ok(None),
            };
            self.measure(size, t0.elapsed().as_secs_f64(), c0);
            return self.handed(r?);
        };
        let secs = t0.elapsed().as_secs_f64();
        dl.add_decode(secs);
        if let Some((f, pts)) = frame {
            dl.submit(pts, f, deep)?;
        }
        dl.log_timing();
        // Hand over the oldest finished picture; decoding waits only when the helpers
        // are all busy (each picture then lags at most that many behind).
        let full = dl.len() > dl.depth();
        let next = dl.next(full).map(|d| d.result).transpose();
        // A picture's share of the helpers' time (they work on several at once).
        let helpers = dl.share();
        self.measure(size, secs + helpers, c0);
        next
    }

    fn poll(&mut self) -> io::Result<Option<Decoded>> {
        if self.retiring.is_some() || !self.waiting.is_empty() {
            return self.handed(None);
        }
        match self.downloads.as_mut() {
            Some(dl) => dl.next(false).map(|d| d.result).transpose(),
            None => Ok(None),
        }
    }

    /// Pictures become ready without new input in the downloads only: their helpers call
    /// `wake`. (Decoded in software, or kept on the GPU, each comes out of
    /// [`decode`](Self::decode).)
    fn wake_by(&mut self, wake: Wake) -> bool {
        if let Some(d) = &self.downloads {
            d.wake_by(wake.clone());
        }
        self.wake = Some(wake);
        true
    }

    fn keep_depth(&mut self, wanted: bool) -> bool {
        self.deep = wanted;
        true
    }

    #[cfg(feature = "gpu")]
    fn take_gpu(&mut self) -> Option<idn_open_protocol::gpu::GpuPicture> {
        #[cfg(any(target_os = "linux", windows))]
        {
            self.last_gpu.take()
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        {
            None
        }
    }

    fn decoding(&self) -> &'static str {
        #[cfg(all(feature = "gpu", any(target_os = "linux", windows)))]
        let kept = self.gpu.is_some();
        #[cfg(not(all(feature = "gpu", any(target_os = "linux", windows))))]
        let kept = false;
        decoding_of(self.dec.hardware, self.hw.as_deref().map(|h| h.name), kept)
    }

    fn gpu_refused(&self) -> bool {
        self.gpu_refused
    }
}

/// What decodes, for a status ([`VideoDecoder::decoding`]): the GPU's decoder named `hw`
/// (`HwDecode::name`) when `hardware`, its pictures kept on the application's GPU
/// (`kept`) or downloaded to memory; else software, `cpu`.
pub(crate) fn decoding_of(hardware: bool, hw: Option<&str>, kept: bool) -> &'static str {
    if !hardware {
        return "cpu";
    }
    match (hw.unwrap_or(""), kept) {
        ("VA-API", true) => "vaapi",
        ("VA-API", false) => "vaapi (downloaded)",
        ("NVDEC", true) => "nvdec",
        ("NVDEC", false) => "nvdec (downloaded)",
        ("D3D11VA", true) => "d3d11va",
        ("D3D11VA", false) => "d3d11va (downloaded)",
        ("D3D12VA", true) => "d3d12va",
        ("D3D12VA", false) => "d3d12va (downloaded)",
        (_, true) => "gpu",
        (_, false) => "gpu (downloaded)",
    }
}

/// A decoder's pictures moved onto the application's GPU: VA-API's surfaces (Linux),
/// Direct3D 12's (Windows).
#[cfg(all(feature = "gpu", any(target_os = "linux", windows)))]
pub(super) enum ToGpu {
    #[cfg(target_os = "linux")]
    Va(va_gpu::VaToGpu),
    #[cfg(windows)]
    D3d12(d3d12_gpu::D3d12ToGpu),
}

#[cfg(all(feature = "gpu", any(target_os = "linux", windows)))]
impl ToGpu {
    /// For the GPU decoder named `name` (`HwDecode::name`), on `hand`'s device, if it can.
    pub(super) fn for_decoder(
        name: &str,
        hand: &idn_open_protocol::gpu::GpuHandIn,
    ) -> Option<ToGpu> {
        match name {
            #[cfg(target_os = "linux")]
            "VA-API" => va_gpu::VaToGpu::new(hand).ok().map(ToGpu::Va),
            #[cfg(windows)]
            "D3D12VA" => d3d12_gpu::D3d12ToGpu::new(hand).ok().map(ToGpu::D3d12),
            _ => {
                let _ = hand;
                None
            }
        }
    }

    /// `f` on the application's GPU; one above 8 bits in samples of `most`. (Windows refuses
    /// those: they go through memory.)
    pub(super) fn picture(
        &mut self,
        f: &ffi::Frame,
        most: Depth,
    ) -> io::Result<idn_open_protocol::gpu::GpuPicture> {
        match self {
            #[cfg(target_os = "linux")]
            ToGpu::Va(g) => g.picture_at(f, most),
            #[cfg(windows)]
            ToGpu::D3d12(g) => {
                let _ = most;
                g.picture(f)
            }
        }
    }
}

#[cfg(all(feature = "gpu", any(target_os = "linux", windows)))]
pub(super) fn colour_of(f: &ffi::Frame) -> (Option<bool>, Option<&'static str>) {
    // SAFETY: plain fields of a live frame.
    let (range, space, format) = unsafe {
        (
            (*f.0).color_range as i32,
            (*f.0).colorspace as i32,
            ffi::pix_fmt((*f.0).format),
        )
    };
    ffi::ycbcr_colour(range, space, format)
}

/// The colours a decoded picture says it has, BT.709 in limited range where it says nothing.
pub(crate) fn colours(d: &Decoded) -> idn_open_protocol::color::ColorConfig {
    use idn_open_protocol::color::{ColorConfig, Matrix};
    let usual = ColorConfig::default();
    ColorConfig {
        matrix: d.matrix.and_then(Matrix::from_name).unwrap_or(usual.matrix),
        limited: d.full_range != Some(true),
        transfer: d.transfer.unwrap_or(usual.transfer),
        primaries: d.primaries.unwrap_or(usual.primaries),
        ..usual
    }
}

/// `d`, made of the frame `f`, as the picture of time `pts`, with the transfer and primaries
/// the frame says.
fn finished(d: Decoded, f: &ffi::Frame, pts: i64) -> Decoded {
    let said = f.description();
    let (transfer, primaries) = ffi::light_of(said.trc, said.primaries);
    Decoded {
        transfer,
        primaries,
        pts: Some(pts),
        ..d
    }
}

/// Interleaved pairs (`src`: a b a b …) into `a` and `b`. 16 pairs a step with SSE2
/// (byte by byte, the split was a third of a 4K picture's CPU).
pub(crate) fn split_pairs(src: &[u8], a: &mut [u8], b: &mut [u8]) {
    let n = a.len().min(b.len()).min(src.len() / 2);
    let mut i = 0;
    #[cfg(target_arch = "x86_64")]
    // SAFETY: SSE2 is part of x86-64; every load and store is in bounds (i + 16 ≤ n).
    unsafe {
        use std::arch::x86_64::*;
        let low = _mm_set1_epi16(0x00ff);
        while i + 16 <= n {
            let s = src.as_ptr().add(2 * i) as *const __m128i;
            let (x, y) = (_mm_loadu_si128(s), _mm_loadu_si128(s.add(1)));
            let ea = _mm_packus_epi16(_mm_and_si128(x, low), _mm_and_si128(y, low));
            let eb = _mm_packus_epi16(_mm_srli_epi16(x, 8), _mm_srli_epi16(y, 8));
            _mm_storeu_si128(a.as_mut_ptr().add(i) as *mut __m128i, ea);
            _mm_storeu_si128(b.as_mut_ptr().add(i) as *mut __m128i, eb);
            i += 16;
        }
    }
    for k in i..n {
        a[k] = src[2 * k];
        b[k] = src[2 * k + 1];
    }
}

/// A network decoder's GPU downloads: keyed by the picture's pts, each made a
/// [`Decoded`] by [`from_ffmpeg_at`], which each job says the depth for.
pub(super) type NetDownloads = Downloads<bool, Decoded>;

/// The download helpers of a network decoder of `codec` ([`download_depth`] of them):
/// each picture read from the GPU (mapped where the driver offers it) and converted,
/// the two timed apart for the log.
pub(super) fn start_downloads(codec: Codec) -> io::Result<NetDownloads> {
    let what = format!("{} decoder (GPU)", codec.name());
    Downloads::start(codec.name(), what, download_depth(), || {
        let sw = ffi::Frame::new()?;
        Ok(move |frame: ffi::Frame, pts: i64, deep: bool| {
            let mut t = Timing::default();
            let t0 = std::time::Instant::now();
            let r = ffi::picture_of(&frame, &sw, |p| {
                t.download = t0.elapsed().as_secs_f64();
                let t1 = std::time::Instant::now();
                let d = from_ffmpeg_at(p, deep);
                t.convert = t1.elapsed().as_secs_f64();
                d
            })
            .and_then(|d| d)
            .map(|d| finished(d, &frame, pts));
            drop(frame); // the surface goes back to the decoder's pool
            (r, t)
        })
    })
}

/// A decoded picture as the library's: its planes by [`ffi::planes_of`] (8 bits, 4:2:0),
/// its range and matrix by [`ffi::ycbcr_colour`].
pub(super) fn from_ffmpeg(p: ffi::Picture) -> io::Result<Decoded> {
    let planes = ffi::planes_of(&p)?;
    let (full_range, matrix) = ffi::ycbcr_colour(p.color_range, p.colorspace, p.format);
    Ok(Decoded {
        width: p.width,
        height: p.height,
        planes: planes.into(),
        full_range,
        matrix,
        pts: None,
        ..Default::default()
    })
}

/// As [`from_ffmpeg`]; with `deep`, a picture above 8 bits in 16 bits a sample instead
/// ([`ffi::planes16_of`]): [`Decoded::precise`], `planes` having their sizes alone.
pub(super) fn from_ffmpeg_at(p: ffi::Picture, deep: bool) -> io::Result<Decoded> {
    if !deep {
        return from_ffmpeg(p);
    }
    let Some((layout, planes)) = ffi::planes16_of(&p)? else {
        return from_ffmpeg(p);
    };
    let (full_range, matrix) = ffi::ycbcr_colour(p.color_range, p.colorspace, p.format);
    Ok(Decoded {
        width: p.width,
        height: p.height,
        planes: idn_open_protocol::picture::sizes_only(&layout.plane_sizes(p.width, p.height)),
        full_range,
        matrix,
        precise: Some(planes.into()),
        ..Default::default()
    })
}

#[cfg(test)]
mod ten_bit_tests;

#[cfg(test)]
mod decoding_tests {
    use super::{decoding_of, line_refused};

    #[test]
    fn a_refused_video_is_named() {
        assert_eq!(
            line_refused("h264", &"High 10, yuv420p10le"),
            "h264 decoder: the GPU can't decode this video (High 10, yuv420p10le); \
             software from here on"
        );
    }

    /// An input's status says what really decodes (lab: `cpu` while VA-API decoded and
    /// the picture was downloaded).
    #[test]
    fn what_decodes_is_said_as_it_is() {
        assert_eq!(decoding_of(false, None, false), "cpu");
        // Software after the GPU's decoder refused a stream: still software.
        assert_eq!(decoding_of(false, Some("VA-API"), false), "cpu");
        assert_eq!(
            decoding_of(true, Some("VA-API"), false),
            "vaapi (downloaded)"
        );
        assert_eq!(decoding_of(true, Some("VA-API"), true), "vaapi");
        assert_eq!(decoding_of(true, Some("D3D12VA"), true), "d3d12va");
        assert_eq!(
            decoding_of(true, Some("NVDEC"), false),
            "nvdec (downloaded)"
        );
        assert_eq!(decoding_of(true, None, false), "gpu (downloaded)");
    }
}
