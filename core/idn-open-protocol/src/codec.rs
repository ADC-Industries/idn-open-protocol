//! Compressed video between IDN peers (`codec/1`, spec/extensions/idn-extensions.md
//! §E.18): H.264, HEVC or AV1, encoded in hardware, for inputs that want it (remote
//! rooms, Wi-Fi) and, by default, for pictures larger than 1080p (4K) to inputs that can
//! decode it. SpeedHQ on the CPU stays the fallback; NDI receivers always get it.
//!
//! The library has no codecs of its own. Encoders and decoders are adapters that the
//! application supplies through [`EncoderFactory`] and [`DecoderFactory`]; the project's
//! adapter (the `idn-ffmpeg` crate) uses the system's FFmpeg with VA-API (Linux), NVENC
//! (NVIDIA), AMF (AMD on Windows) or Quick Sync (Intel on Windows).
//!
//! ```no_run
//! # fn adapter() -> std::sync::Arc<dyn idn_open_protocol::codec::EncoderFactory> { unimplemented!() }
//! use idn_open_protocol::api::OutputConfig;
//! use idn_open_protocol::codec::{CodecOutput, CodecUse};
//!
//! let mut cfg = OutputConfig::new("Remote room");
//! cfg.codec = Some(CodecOutput::new(adapter())); // offers H.264/HEVC/AV1 to inputs that prefer it
//! ```

use crate::color::{ColorConfig, Primaries, Transfer};
use crate::picture::Depth;
use crate::shq::{Plane, Plane16};
use std::io;
use std::sync::Arc;
use std::time::Duration;

/// A compressed video codec.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Codec {
    /// H.264 / AVC: every GPU, every decoder.
    H264,
    /// H.265 / HEVC: about half the bit rate of H.264 for the same picture.
    Hevc,
    /// AV1: royalty-free; recent GPUs only.
    Av1,
}

impl Codec {
    /// All of them, the one that gives the best picture for its bits first: the order to
    /// choose in among those that both ends can do.
    pub const BEST_FIRST: [Codec; 3] = [Codec::Av1, Codec::Hevc, Codec::H264];

    /// The video FourCC on the wire (§7.1, §E.18.2).
    pub fn fourcc(self) -> [u8; 4] {
        match self {
            Codec::H264 => crate::hx::FOURCC_H264,
            Codec::Hevc => crate::hx::FOURCC_HEVC,
            Codec::Av1 => FOURCC_AV1,
        }
    }

    /// The codec of a video FourCC.
    pub fn from_fourcc(f: [u8; 4]) -> Option<Self> {
        [Codec::H264, Codec::Hevc, Codec::Av1]
            .into_iter()
            .find(|c| c.fourcc() == f)
    }

    /// The name used in `x_idn_codecs` / `x_idn_codec`: `h264`, `hevc` or `av1`.
    pub fn name(self) -> &'static str {
        match self {
            Codec::H264 => "h264",
            Codec::Hevc => "hevc",
            Codec::Av1 => "av1",
        }
    }

    /// The codec of a name.
    pub fn from_name(n: &str) -> Option<Self> {
        [Codec::H264, Codec::Hevc, Codec::Av1]
            .into_iter()
            .find(|c| c.name() == n)
    }
}

/// The FourCC of AV1 video messages (§E.18.2).
pub const FOURCC_AV1: [u8; 4] = *b"AV01";
/// The token a sender with an encoder lists (§E.18.2).
#[doc(hidden)]
pub const TOKEN: &str = "codec/1";
/// The longest time between keyframes (§E.18.3).
pub const KEYFRAME_INTERVAL: Duration = Duration::from_secs(2);
/// Forced keyframes to one encoder at most this often (§E.18.3).
pub const KEYFRAME_MERGE: Duration = Duration::from_millis(250);

/// A comma-separated codec list.
#[doc(hidden)]
pub fn names(list: &[Codec]) -> String {
    list.iter().map(|c| c.name()).collect::<Vec<_>>().join(",")
}

/// Parses a comma-separated codec list, skipping unknown names.
#[doc(hidden)]
pub fn parse_names(s: &str) -> Vec<Codec> {
    s.split(',')
        .filter_map(|n| Codec::from_name(n.trim()))
        .collect()
}

/// What an encoder is opened for. Fields may be added: build one with
/// `..Default::default()`.
#[derive(Debug, Clone, PartialEq)]
pub struct EncoderConfig {
    /// The codec to encode.
    pub codec: Codec,
    /// Picture width in pixels.
    pub width: usize,
    /// Picture height in pixels.
    pub height: usize,
    /// Frames per second, numerator and denominator.
    pub frame_rate: (u32, u32),
    /// Target bit rate, bits per second.
    pub bitrate: u64,
    /// The longest gap between keyframes, in frames.
    pub keyframe_interval: u32,
    /// The colours of the pictures it will be given, for the video's own description. They
    /// are not converted: say what the pictures are.
    pub color: ColorConfig,
    /// What it will be given: [`Depth::Eight`] with [`encode`](VideoEncoder::encode),
    /// [`Depth::Sixteen`] with [`encode16`](VideoEncoder::encode16). An encoder that can't
    /// take 16 bits fails to open for them.
    pub depth: Depth,
}

/// H.264 of 0 × 0 at 30 pictures a second, a keyframe every two seconds, 8 bits in BT.709 (a
/// starting point for `..Default::default()`: give it the size and the bit rate).
impl Default for EncoderConfig {
    fn default() -> Self {
        EncoderConfig {
            codec: Codec::H264,
            width: 0,
            height: 0,
            frame_rate: (30, 1),
            bitrate: 0,
            keyframe_interval: 60,
            color: ColorConfig::default(),
            depth: Depth::Eight,
        }
    }
}

/// One encoded access unit (H.264/HEVC: Annex B with start codes; AV1: a temporal unit
/// of OBUs with size fields).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Encoded {
    /// The access unit.
    pub data: Vec<u8>,
    /// Independently decodable.
    pub keyframe: bool,
    /// The parameter sets (H.264/HEVC) or sequence header (AV1). Needed on keyframes;
    /// may be empty on other frames.
    pub extra: Vec<u8>,
    /// The `pts` the picture this is of was given with, for an encoder that gives an
    /// access unit out after later pictures went in (a hardware encoder's pipeline): it
    /// goes out with that picture's time, not the newest one's. `None`: the picture just
    /// given.
    pub pts: Option<i64>,
}

/// A hardware video encoder, fed pictures in order. Low latency: no B-frames, one access
/// unit out per picture in (it may return none while it starts, and an access unit may
/// come out later than its picture: [`Encoded::pts`] says which it is).
pub trait VideoEncoder: Send {
    /// Encodes one picture: Y'CbCr planes, limited range, laid out as `layout` says
    /// (4:2:2 for SHQ2, 4:2:0 for SHQ0, 4:4:4 for SHQ4; alpha planes ignored).
    /// `force_keyframe` asks for a keyframe now.
    fn encode(
        &mut self,
        planes: &[Plane],
        layout: crate::shq::Fourcc,
        pts: i64,
        force_keyframe: bool,
    ) -> io::Result<Vec<Encoded>>;

    /// Encodes one picture above 8 bits: 16-bit Y'CbCr 4:2:2 planes (an 8-bit value v as
    /// v × 256), for an encoder opened for 10 bits (an HDR program's recording, R.24).
    /// Others refuse.
    fn encode16(
        &mut self,
        _planes: &[crate::shq::Plane16],
        _pts: i64,
        _force_keyframe: bool,
    ) -> io::Result<Vec<Encoded>> {
        Err(io::Error::other("this encoder takes 8-bit pictures"))
    }

    /// The end: the pictures the encoder still holds, encoded (one that looks ahead holds
    /// some); it takes no more after this. Those that hold none give none.
    fn finish(&mut self) -> io::Result<Vec<Encoded>> {
        Ok(Vec::new())
    }

    /// Closed captions for the next picture encoded: A/53 `cc_data`
    /// ([`crate::cea608`]), put in the video by encoders that can (H.264 and HEVC SEI);
    /// others leave them out.
    fn captions_next(&mut self, _cc: &[u8]) {}

    /// Encodes a picture on the application's GPU `hand` (§E.27), scaled on the way to the
    /// encoder's size, never coming to this memory: `None` when this encoder can't (the
    /// caller then gives it samples with [`encode`](Self::encode)).
    #[cfg(feature = "gpu")]
    fn encode_gpu(
        &mut self,
        _picture: &crate::gpu::GpuPicture,
        _hand: &crate::gpu::GpuHandIn,
        _pts: i64,
        _force_keyframe: bool,
    ) -> Option<io::Result<Vec<Encoded>>> {
        None
    }
}

/// Opens encoders (§E.18.1): hardware only.
pub trait EncoderFactory: Send + Sync {
    /// The codecs this machine encodes in hardware; empty without a usable encoder.
    fn codecs(&self) -> Vec<Codec>;
    /// Opens an encoder; an error leaves that receiver on SpeedHQ.
    fn open(&self, cfg: &EncoderConfig) -> io::Result<Box<dyn VideoEncoder>>;

    /// The codecs encoded on the CPU, for receivers that can't take SpeedHQ
    /// ([`CodecUse::Only`], §E.18.1) where the hardware has none of theirs. None by
    /// default.
    fn cpu_codecs(&self) -> Vec<Codec> {
        Vec::new()
    }

    /// Whether the encoder [`open`](Self::open) gives for `codec` takes pictures of 16 bits
    /// a sample ([`EncoderConfig::depth`]) and makes 10-bit video of them. Asked for each
    /// picture: answer from what is known, without trying. `false` by default.
    fn encodes_ten_bits(&self, codec: Codec) -> bool {
        let _ = codec;
        false
    }

    /// As [`encodes_ten_bits`](Self::encodes_ten_bits), of the encoder
    /// [`open_cpu`](Self::open_cpu) gives.
    fn cpu_encodes_ten_bits(&self, codec: Codec) -> bool {
        let _ = codec;
        false
    }

    /// Opens a CPU encoder ([`cpu_codecs`](Self::cpu_codecs)).
    fn open_cpu(&self, cfg: &EncoderConfig) -> io::Result<Box<dyn VideoEncoder>> {
        let _ = cfg;
        Err(io::Error::new(io::ErrorKind::Unsupported, "no CPU encoder"))
    }
}

/// A decoded picture: 4:2:0 Y'CbCr planes (Y, Cb, Cr), 8 bits, limited range; a picture
/// kept on the GPU ([`VideoDecoder::take_gpu`]) may be 4:2:2 (Cb and Cr every row). Fields
/// may be added: build one with `..Default::default()`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Decoded {
    /// Width in pixels.
    pub width: usize,
    /// Height in pixels.
    pub height: usize,
    /// Y (`width` × `height`), then Cb and Cr (half width, half height, rounded up).
    pub planes: Vec<Plane>,
    /// Sample range the stream declares, when it does: `Some(true)` for full range
    /// (0–255), `Some(false)` for limited (16–235). Without `x_idn_color` the input
    /// passes this on to the application (NDI|HX streams carry it in the H.264/HEVC VUI).
    pub full_range: Option<bool>,
    /// Y'CbCr matrix the stream declares, when it does: `bt_601`, `bt_709` or `bt_2020`.
    pub matrix: Option<&'static str>,
    /// The transfer function the stream declares, when it does. An input takes it where the
    /// source has no words of its own about colour (§3.10.4).
    pub transfer: Option<Transfer>,
    /// The colour primaries the stream declares, when it does; as
    /// [`transfer`](Self::transfer).
    pub primaries: Option<Primaries>,
    /// The planes in 16 bits a sample (as [`Plane16`] has them), of video above 8 bits from a
    /// decoder asked for them ([`VideoDecoder::keep_depth`]): then [`planes`](Self::planes)
    /// have their sizes and no samples, and the chroma may be 4:2:2 as the video's is. `None`:
    /// an 8-bit picture, or one on the GPU, whose description says its depth.
    pub precise: Option<Vec<Plane16>>,
    /// The `pts` of the access unit this picture came from, for a decoder that hands
    /// pictures over later than their access unit (a pipelined one); `None`: the access
    /// unit just decoded.
    pub pts: Option<i64>,
}

/// A video decoder, fed access units in order.
pub trait VideoDecoder: Send {
    /// Decodes one access unit; `None` if the decoder holds it back. A pipelined decoder
    /// may return an earlier access unit's picture ([`Decoded::pts`] says which).
    fn decode(&mut self, data: &[u8], keyframe: bool, pts: i64) -> io::Result<Option<Decoded>>;

    /// A picture that became ready since the last call, without new input (a pipelined
    /// decoder finishing earlier access units). The input asks as [`wake_by`](Self::wake_by)'s
    /// `wake` is called, or every few milliseconds of a decoder that doesn't call it.
    fn poll(&mut self) -> io::Result<Option<Decoded>> {
        Ok(None)
    }

    /// Told once, before the first access unit: `wake` is to be called, from any thread,
    /// each time a picture becomes ready for [`poll`](Self::poll), so that it is shown at
    /// once rather than at the input's next look. Returns whether the decoder does; `false`
    /// by default: it is asked every few milliseconds then. `wake` doesn't wait.
    fn wake_by(&mut self, wake: Arc<dyn Fn() + Send + Sync>) -> bool {
        let _ = wake;
        false
    }

    /// Whether pictures of video above 8 bits are to be handed over with their depth from the
    /// next access unit on (`wanted`), rather than rounded to 8 bits: in memory as
    /// [`Decoded::precise`], on the GPU ([`take_gpu`](Self::take_gpu)) in 16 bits a sample.
    /// Not asked, a decoder gives 8 bits; 8-bit video is handed over the same either way. May
    /// change at any time; a pipelined decoder's pictures on their way keep what was asked
    /// for them. Returns whether this decoder can; `false` by default.
    fn keep_depth(&mut self, wanted: bool) -> bool {
        let _ = wanted;
        false
    }

    /// What decodes its pictures now, for a status ([`VideoIn::decoder`](crate::input::VideoIn::decoder)):
    /// `cpu` (software), or the GPU's decoder (`vaapi`, `nvdec`, `d3d11va`, `d3d12va`,
    /// `gpu`), with ` (downloaded)` when its pictures are copied to memory rather than kept
    /// on the GPU. `""` (the default): not said.
    fn decoding(&self) -> &'static str {
        ""
    }

    /// Whether the GPU turned out unable to decode this video, and the decoder went on in
    /// software by itself: the input (or the site link) then opens the source's next decoder with
    /// [`DecoderFactory::open_software`]. `false` by default.
    fn gpu_refused(&self) -> bool {
        false
    }

    /// The picture just returned by [`decode`](Self::decode) or [`poll`](Self::poll), on
    /// the GPU, from a decoder opened with [`DecoderFactory::open_gpu`] that kept it there
    /// (§E.27): then that [`Decoded`]'s planes have their sizes and no samples. `None`: the
    /// planes have them. Of 16 bits a sample only where [`keep_depth`](Self::keep_depth) asked
    /// for it.
    #[cfg(feature = "gpu")]
    fn take_gpu(&mut self) -> Option<crate::gpu::GpuPicture> {
        None
    }
}

/// Opens decoders (hardware or software).
pub trait DecoderFactory: Send + Sync {
    /// The codecs this machine decodes, the one to ask a source for first in front
    /// ([`Codec::BEST_FIRST`] unless there is a reason against it): an input without a
    /// preference of its own ([`CodecInput::prefer`]) asks in this order.
    fn codecs(&self) -> Vec<Codec>;
    /// Opens a decoder for `codec`.
    fn open(&self, codec: Codec) -> io::Result<Box<dyn VideoDecoder>>;

    /// Opens a decoder for `codec` whose pictures may stay on `gpu`, the application's GPU
    /// ([`VideoDecoder::take_gpu`]), where the decoder decodes on that GPU and can hand them
    /// over there. By default, [`open`](Self::open).
    #[cfg(feature = "gpu")]
    fn open_gpu(
        &self,
        codec: Codec,
        gpu: &crate::gpu::GpuHandIn,
    ) -> io::Result<Box<dyn VideoDecoder>> {
        let _ = gpu;
        self.open(codec)
    }

    /// Opens a decoder for `codec` that doesn't use the GPU: the input (or the site link) asks for it once
    /// three keyframes in a row gave no picture (a video the GPU can't decode). By default,
    /// [`open`](Self::open).
    fn open_software(&self, codec: Codec) -> io::Result<Box<dyn VideoDecoder>> {
        self.open(codec)
    }

    /// Whether video of 10 bits in `codec` is decoded here, on the GPU or in software,
    /// whatever depth its pictures are handed over in. An input whose decoder does so for
    /// each of HEVC and AV1 it asks for tells IDN sources (`x_idn_codec_bits`); H.264 isn't
    /// asked about. `false` by default: such an input is sent 8 bits.
    fn decodes_ten_bits(&self, codec: Codec) -> bool {
        let _ = codec;
        false
    }

    /// Whether [`open_aac`](Self::open_aac) works: then the input takes AAC sound from
    /// outputs that have it (§E.19.2).
    fn decodes_aac(&self) -> bool {
        false
    }

    /// Opens an AAC decoder for this AudioSpecificConfig.
    fn open_aac(&self, config: &[u8]) -> io::Result<Box<dyn AudioDecoder>> {
        let _ = config;
        Err(io::Error::other("no AAC decoder"))
    }
}

/// Keyframes in a row a decoder may fail, with no picture out of it between them, before
/// the GPU is left for software.
const KEYFRAMES_FAILED: u32 = 3;

/// The keyframes that failed to decode since a picture last came out. One can be damaged
/// on its way here; a video the GPU can't decode (a profile it lacks) fails at every one.
/// Kept by whoever outlives the decoder ([`Decoding`]): a new decoder has failed nothing yet.
#[doc(hidden)]
#[derive(Debug, Default)]
pub struct KeyframesFailed(u32);

impl KeyframesFailed {
    /// A keyframe failed. Returns whether the GPU is given up: the third in a row.
    pub fn failed(&mut self) -> bool {
        self.0 = self.0.saturating_add(1);
        self.0 >= KEYFRAMES_FAILED
    }

    /// A picture came out: this video can be decoded.
    pub fn picture_out(&mut self) {
        self.0 = 0;
    }
}

/// The GPU's decoder doesn't take the video of the codec named `name` (`why`: its error, or
/// what the video is): the log line of every decoder that then goes to software.
#[doc(hidden)]
pub fn line_refused(name: &str, why: &dyn std::fmt::Display) -> String {
    format!("{name} decoder: the GPU can't decode this video ({why}); software from here on")
}

/// How decoding a source's compressed video went, and what a failure means for it: the
/// input's, the site link's and the file player's one rule. An error may close the decoder,
/// so this is kept beside it.
#[doc(hidden)]
#[derive(Debug, Default)]
pub struct Decoding {
    /// The codec it is about: another starts afresh.
    codec: Option<Codec>,
    /// Keyframes failed in a row.
    keyframes: KeyframesFailed,
    /// A keyframe was decoded and nothing came out since, neither picture nor error.
    keyframe_open: bool,
    /// Three failed in a row: decoded in software from then on
    /// ([`DecoderFactory::open_software`]).
    software: bool,
    /// Three failed in a row in software too: said once, until a picture comes out.
    cant: bool,
}

/// What a decoder's failure means for the video ([`Decoding::failed`]).
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failed {
    /// Perhaps one damaged picture: the next keyframe may do.
    Wait,
    /// The GPU can't decode this video: in software from now on.
    LeaveGpu,
    /// Software can't either: to be said now.
    Cant,
    /// The same again, said already.
    StillCant,
}

impl Decoding {
    /// A decoder for `codec` is opened: another codec than before starts afresh.
    pub fn about(&mut self, codec: Codec) {
        if self.codec != Some(codec) {
            *self = Decoding {
                codec: Some(codec),
                ..Default::default()
            };
        }
    }

    /// A keyframe goes to the decoder.
    pub fn keyframe(&mut self) {
        self.keyframe_open = true;
    }

    /// Whether the GPU was given up: the next decoder is software's.
    pub fn software(&self) -> bool {
        self.software
    }

    /// The decoder went on in software by itself ([`VideoDecoder::gpu_refused`]): the next
    /// one isn't tried on the GPU again.
    pub fn stay_in_software(&mut self) {
        self.software = true;
    }

    /// Whether the video is decoded in software now: the GPU given up, or `decoder` (the
    /// open one) says so.
    pub fn in_software(&self, decoder: Option<&dyn VideoDecoder>) -> bool {
        self.software || decoder.is_some_and(|d| d.decoding() == "cpu")
    }

    /// The decoder (`in_software`, or on the GPU) failed, or its picture couldn't be
    /// converted. Counted once for a keyframe with no picture out since.
    pub fn failed(&mut self, in_software: bool) -> Failed {
        let third = std::mem::take(&mut self.keyframe_open) && self.keyframes.failed();
        if self.cant {
            Failed::StillCant
        } else if !third {
            Failed::Wait
        } else if in_software {
            self.cant = true;
            Failed::Cant
        } else {
            self.software = true;
            // Software's own failures count from none.
            self.keyframes = Default::default();
            Failed::LeaveGpu
        }
    }

    /// A picture came out, converted: this video can be decoded.
    pub fn picture_out(&mut self) {
        self.cant = false;
        self.keyframe_open = false;
        self.keyframes.picture_out();
    }
}

/// A picture that is already compressed (e.g. read from a file), sent as it is to IDN
/// inputs that take its codec at full size instead of encoding it again (R.12). No
/// B-frames (decode order = presentation order), keyframes at most ~2 s apart, the
/// parameter sets in `extra` on keyframes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodedPicture {
    /// Its codec.
    pub codec: Codec,
    /// Independently decodable.
    pub keyframe: bool,
    /// The access unit (as [`Encoded::data`]).
    pub data: Vec<u8>,
    /// Parameter sets or sequence header; needed on keyframes.
    pub extra: Vec<u8>,
}

/// Sound that is already AAC (a file's), sent as it is to inputs that get compressed
/// video and decode AAC (§E.19.2), instead of float audio.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodedAudio {
    /// One raw AAC frame (no ADTS header).
    pub data: Vec<u8>,
    /// The AudioSpecificConfig.
    pub config: Vec<u8>,
    /// Samples per channel in the frame (1024 for AAC-LC).
    pub samples: u32,
    /// Channels.
    pub channels: u32,
    /// Sample rate.
    pub sample_rate: u32,
}

/// An AAC decoder: one raw frame in, planar float samples out.
pub trait AudioDecoder: Send {
    /// Decodes one frame; empty while the decoder holds it back.
    fn decode(&mut self, frame: &[u8]) -> io::Result<Vec<Vec<f32>>>;
}

/// AAC packets to sound, the one way for every program that hears a source's AAC: a decoder
/// opened for each AudioSpecificConfig. After a packet it refuses (or panics at) it is let
/// go, and another opened for the next.
#[doc(hidden)]
#[derive(Default)]
pub struct AacIn {
    open: Option<(Vec<u8>, Box<dyn AudioDecoder>)>,
}

/// Why [`AacIn::decode`] gave no sound for a packet.
#[doc(hidden)]
#[derive(Debug)]
pub enum AacError {
    /// No decoder opened for its configuration.
    Open(io::Error),
    /// The decoder refused the packet.
    Decode(io::Error),
}

impl AacIn {
    /// Whether a decoder is open for `config`.
    pub fn is_open_for(&self, config: &[u8]) -> bool {
        self.open.as_ref().is_some_and(|(c, _)| c == config)
    }

    /// One raw frame's sound, planar (empty while the decoder holds it back); `open` opens a
    /// decoder for `config` where none is.
    pub fn decode(
        &mut self,
        config: &[u8],
        frame: &[u8],
        open: impl FnOnce(&[u8]) -> io::Result<Box<dyn AudioDecoder>>,
    ) -> Result<Vec<Vec<f32>>, AacError> {
        let (config, mut decoder) = match self.open.take() {
            Some((c, d)) if c == config => (c, d),
            _ => (config.to_vec(), open(config).map_err(AacError::Open)?),
        };
        let sound =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| decoder.decode(frame)))
                .unwrap_or_else(|_| Err(io::Error::other("decoder failed (internal error)")))
                .map_err(AacError::Decode)?;
        self.open = Some((config, decoder));
        Ok(sound)
    }
}

/// Whether an output sends compressed video to inputs that only allow it (§E.18.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CodecPolicy {
    /// Compressed video to inputs that prefer it; SpeedHQ to the others.
    Offer,
    /// As `Offer`, and also to inputs that allow it when the picture they get is larger
    /// than [`LARGE_PICTURE`] (4K): the GPU encodes large pictures, SpeedHQ on the CPU is
    /// the fallback (the default).
    #[default]
    Auto,
    /// Compressed video to every input that can decode it.
    Force,
}

impl CodecPolicy {
    /// The name used in the site option `codec.policy`: `offer`, `auto` or `force`.
    pub fn name(self) -> &'static str {
        match self {
            CodecPolicy::Offer => "offer",
            CodecPolicy::Auto => "auto",
            CodecPolicy::Force => "force",
        }
    }

    /// The policy of a name.
    pub fn from_name(n: &str) -> Option<Self> {
        [CodecPolicy::Offer, CodecPolicy::Auto, CodecPolicy::Force]
            .into_iter()
            .find(|p| p.name() == n)
    }
}

/// Pictures with more pixels than this (1920 × 1080) are "large" for
/// [`CodecPolicy::Auto`].
pub const LARGE_PICTURE: usize = 1920 * 1080;

/// What an output with an encoder sends NDI receivers (§E.18.8): SpeedHQ, as NDI
/// receivers have always had from it, or NDI|HX from the GPU encoder (chapter 7), which
/// NDI receivers of SDK 5 and later decode: a fraction of the CPU and of the network for
/// 4K, with the compressed picture's quality and a little more latency.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NdiVideo {
    /// SpeedHQ from the CPU (the default).
    SpeedHq,
    /// NDI|HX H.264.
    H264,
    /// NDI|HX HEVC to receivers that take it (SDK 4.2 and later, §7.1.3), H.264 to the
    /// others.
    Hevc,
}

impl NdiVideo {
    /// `speedhq`, `h264` or `hevc`.
    pub fn name(self) -> &'static str {
        match self {
            NdiVideo::SpeedHq => "speedhq",
            NdiVideo::H264 => "h264",
            NdiVideo::Hevc => "hevc",
        }
    }

    /// The setting of a name (`speedhq`, `h264`, `hevc`).
    pub fn from_name(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "speedhq" | "shq" | "cpu" => Some(NdiVideo::SpeedHq),
            "h264" | "hx" | "hx-h264" => Some(NdiVideo::H264),
            "hevc" | "h265" | "hx-hevc" => Some(NdiVideo::Hevc),
            _ => None,
        }
    }
}

/// The codec an NDI receiver gets from `output` (§E.18.8): `None`, SpeedHQ. `hevc_ok`:
/// the receiver declared an SDK of 4.2 or later. Only H.264 and HEVC: NDI|HX has no AV1.
pub fn choose_ndi(ndi: NdiVideo, offered: &[Codec], hevc_ok: bool) -> Option<Codec> {
    match ndi {
        NdiVideo::SpeedHq => None,
        NdiVideo::Hevc if hevc_ok && offered.contains(&Codec::Hevc) => Some(Codec::Hevc),
        NdiVideo::Hevc | NdiVideo::H264 => offered.contains(&Codec::H264).then_some(Codec::H264),
    }
}

/// The running encoder an IDN receiver uses instead of its own choice (§E.18.9), so that an
/// output encodes each picture once, e.g. HEVC that is already going to NDI receivers.
/// `wanted`: the codecs the receiver decodes (it allows or prefers compressed video);
/// `running`: each running encoder at the receiver's size, by codec, with its number of
/// receivers (this one included where it is one); `current`: the codec it gets now.
/// `None` when no encoder of a codec it decodes feeds another receiver: its own choice
/// stands. Between two such encoders the one with more receivers wins, then a fixed
/// codec order, so that two receivers never swap.
pub fn join_running(
    wanted: &[Codec],
    running: &[(Codec, usize)],
    current: Option<Codec>,
) -> Option<Codec> {
    let count = |c: Codec| running.iter().find(|r| r.0 == c).map_or(0, |r| r.1);
    let others = |c: Codec| count(c).saturating_sub(usize::from(current == Some(c)));
    let rank = |c: Codec| (count(c), c as u8);
    let best = running
        .iter()
        .map(|r| r.0)
        .filter(|&c| wanted.contains(&c) && others(c) > 0)
        .max_by_key(|&c| rank(c))?;
    match current {
        Some(c) if wanted.contains(&c) && count(c) > 0 && rank(c) >= rank(best) => Some(c),
        _ => Some(best),
    }
}

/// [`CodecOutput::max_encoders`] unless set.
pub const DEFAULT_MAX_ENCODERS: usize = 6;

/// An output's compressed video (§E.18.1).
#[derive(Clone)]
pub struct CodecOutput {
    /// The encoder adapter.
    pub encoder: Arc<dyn EncoderFactory>,
    /// Offer, automatic (the default: also for large pictures) or force compressed video.
    pub policy: CodecPolicy,
    /// Bit rate for 1080p in Mbit/s, scaled by area for other sizes. Default: 8.
    pub mbps_1080p: f64,
    /// What NDI receivers get (§E.18.8); `None`: the machine's setting (the IDN Node's
    /// `video.ndi`, §N.13), else SpeedHQ.
    pub ndi: Option<NdiVideo>,
    /// The policy chosen for this output (one format forced, §N.13): the site's
    /// `codec.policy` doesn't change it.
    pub fixed: bool,
    /// Encoders at once, one for each codec, size and picture rate its receivers ask for
    /// (default [`DEFAULT_MAX_ENCODERS`]). Past it a receiver joins the running one nearest
    /// to what it asked, no larger, else gets SpeedHQ: each receiver could start one of its
    /// own.
    pub max_encoders: usize,
}

impl CodecOutput {
    /// Offers the encoder's codecs at 8 Mbit/s for 1080p, and uses them for large
    /// pictures ([`CodecPolicy::Auto`]).
    pub fn new(encoder: Arc<dyn EncoderFactory>) -> Self {
        CodecOutput {
            encoder,
            policy: CodecPolicy::Auto,
            mbps_1080p: 8.0,
            ndi: None,
            fixed: false,
            max_encoders: DEFAULT_MAX_ENCODERS,
        }
    }

    /// Bits per second for a `w` × `h` picture.
    #[doc(hidden)]
    pub fn bitrate(&self, w: usize, h: usize) -> u64 {
        bitrate_for(self.mbps_1080p, w, h, OUTPUT_FLOOR)
    }
}

impl std::fmt::Debug for CodecOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CodecOutput")
            .field("codecs", &self.encoder.codecs())
            .field("policy", &self.policy)
            .field("mbps_1080p", &self.mbps_1080p)
            .finish()
    }
}

/// Whether an input takes compressed video (§E.18.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CodecUse {
    /// Always SpeedHQ; nothing is announced (the default).
    #[default]
    Never,
    /// Can decode it, but takes SpeedHQ unless the output forces compressed video, or
    /// sends it automatically for a picture larger than 1080p ([`CodecPolicy::Auto`]).
    Allow,
    /// Wants compressed video (e.g. a remote room or Wi-Fi).
    Prefer,
    /// Takes compressed video only: SpeedHQ is beyond it (a low-power receiver with a
    /// hardware decoder, idn-display.md §D.9). Encoded on the CPU where the sender's
    /// hardware has none of its codecs.
    Only,
}

impl CodecUse {
    #[doc(hidden)]
    pub fn name(self) -> Option<&'static str> {
        match self {
            CodecUse::Never => None,
            CodecUse::Allow => Some("allow"),
            CodecUse::Prefer => Some("prefer"),
            CodecUse::Only => Some("only"),
        }
    }
}

/// An input's compressed video (§E.18.1, §E.18.4).
#[derive(Clone)]
pub struct CodecInput {
    /// The decoder adapter.
    pub decoder: Arc<dyn DecoderFactory>,
    /// Whether to ask for compressed video.
    pub use_: CodecUse,
    /// Codecs in order of preference; empty = the decoder's, in its order
    /// ([`DecoderFactory::codecs`]): the best the two ends can do.
    pub prefer: Vec<Codec>,
    /// Compressed video handed over as it comes ([`crate::input::InputEvent::Compressed`]),
    /// not decoded: for a receiver that sends it on (browser viewing passes H.264
    /// through). The decoder's codecs still say what is asked for.
    pub pass_through: bool,
}

impl CodecInput {
    /// Prefers compressed video, in the decoder's codecs.
    pub fn new(decoder: Arc<dyn DecoderFactory>, use_: CodecUse) -> Self {
        CodecInput {
            decoder,
            use_,
            prefer: Vec::new(),
            pass_through: false,
        }
    }

    /// The codecs to ask for, preferred first, that the decoder has.
    #[doc(hidden)]
    pub fn wanted(&self) -> Vec<Codec> {
        let have = self.decoder.codecs();
        if self.prefer.is_empty() {
            return have;
        }
        let order = self.prefer.iter().copied();
        order.filter(|c| have.contains(c)).collect()
    }
}

impl std::fmt::Debug for CodecInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CodecInput")
            .field("codecs", &self.decoder.codecs())
            .field("use", &self.use_)
            .field("prefer", &self.prefer)
            .field("pass_through", &self.pass_through)
            .finish()
    }
}

/// The lowest bit rate an output's compressed video gets, bits a second.
const OUTPUT_FLOOR: u64 = 500_000;

/// Bits a second for a `w` × `h` picture at `mbps_1080p` Mbit/s for 1080p, scaled by the
/// picture's area, at least `floor`: the one rule for every encoder's rate (outputs,
/// browser viewing, site links, remote support).
pub fn bitrate_for(mbps_1080p: f64, w: usize, h: usize, floor: u64) -> u64 {
    let area = (w * h) as f64 / (1920.0 * 1080.0);
    ((mbps_1080p * 1e6 * area) as u64).max(floor)
}

/// The codec a sender uses for one receiver (§E.18.2): the receiver's first codec the
/// sender encodes, if the receiver prefers compressed video, or allows it and the
/// output forces it, or is automatic and the receiver's picture (`pixels`, after any
/// size request) is large.
#[doc(hidden)]
pub fn choose(
    output: &CodecOutput,
    offered: &[Codec],
    wanted: &[Codec],
    use_: Option<&str>,
    pixels: usize,
) -> Option<Codec> {
    let go = match use_ {
        Some("prefer" | "only") => true,
        Some("allow") => match output.policy {
            CodecPolicy::Force => true,
            CodecPolicy::Auto => pixels > LARGE_PICTURE,
            CodecPolicy::Offer => false,
        },
        _ => false,
    };
    go.then(|| wanted.iter().copied().find(|c| offered.contains(c)))
        .flatten()
}

/// As [`choose`], for a receiver that takes compressed video only (`only`): the
/// hardware's codecs first, else the CPU's (`cpu`). `None`: not such a receiver, or no
/// codec in common.
#[doc(hidden)]
pub fn choose_cpu(
    offered: &[Codec],
    cpu: &[Codec],
    wanted: &[Codec],
    use_: Option<&str>,
) -> Option<Codec> {
    (use_ == Some("only"))
        .then(|| {
            wanted
                .iter()
                .copied()
                .find(|c| offered.contains(c))
                // On the CPU, H.264 first where both have it: HEVC there costs several
                // times as much.
                .or_else(|| {
                    Some(Codec::H264)
                        .filter(|c| wanted.contains(c) && cpu.contains(c))
                        .or_else(|| wanted.iter().copied().find(|c| cpu.contains(c)))
                })
        })
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Gives one sample a packet; refuses `bad`, panics at `panic`.
    struct Fussy;

    impl AudioDecoder for Fussy {
        fn decode(&mut self, frame: &[u8]) -> io::Result<Vec<Vec<f32>>> {
            match frame {
                b"bad" => Err(io::Error::other("refused")),
                b"panic" => panic!("a test's decoder"),
                _ => Ok(vec![vec![0.5]]),
            }
        }
    }

    /// A decoder is kept while it decodes; one that refused a packet or panicked, or one for
    /// another configuration, is never asked again.
    #[test]
    fn an_aac_decoder_that_failed_is_opened_again() {
        let mut opened = 0;
        let mut aac = AacIn::default();
        let mut give = |aac: &mut AacIn, config: &[u8], frame: &[u8]| {
            let r = aac.decode(config, frame, |_| {
                opened += 1;
                Ok(Box::new(Fussy))
            });
            (r, opened)
        };
        assert!(matches!(give(&mut aac, b"1", b"x"), (Ok(_), 1)));
        assert!(matches!(give(&mut aac, b"1", b"x"), (Ok(_), 1)));
        assert!(aac.is_open_for(b"1") && !aac.is_open_for(b"2"));
        assert!(matches!(
            give(&mut aac, b"1", b"bad"),
            (Err(AacError::Decode(_)), 1)
        ));
        assert!(!aac.is_open_for(b"1"));
        assert!(matches!(
            give(&mut aac, b"1", b"panic"),
            (Err(AacError::Decode(_)), 2)
        ));
        assert!(matches!(give(&mut aac, b"1", b"x"), (Ok(_), 3)));
        assert!(matches!(give(&mut aac, b"2", b"x"), (Ok(_), 4)));
        let r = aac.decode(b"3", b"x", |_| Err(io::Error::other("none here")));
        assert!(matches!(r, Err(AacError::Open(_))));
    }

    /// One damaged keyframe leaves the decoder on the GPU; a video the GPU can't decode
    /// fails at every keyframe, and the third in a row moves it to software.
    #[test]
    fn the_gpu_is_given_up_after_three_keyframes_in_a_row() {
        let mut k = KeyframesFailed::default();
        assert!(!k.failed());
        assert!(!k.failed());
        // A picture between them: the GPU decodes this video.
        k.picture_out();
        assert!(!k.failed());
        assert!(!k.failed());
        assert!(k.failed());
    }

    #[test]
    fn a_receiver_that_takes_compressed_only_gets_the_cpus_codec_where_the_gpu_has_none() {
        let w = [Codec::Hevc, Codec::H264];
        // The GPU's first, whatever the CPU has.
        assert_eq!(
            choose_cpu(&[Codec::H264], &[Codec::Hevc], &w, Some("only")),
            Some(Codec::H264)
        );
        // No GPU encoder: the CPU's, H.264 first even where HEVC is preferred.
        assert_eq!(
            choose_cpu(&[], &[Codec::H264], &w, Some("only")),
            Some(Codec::H264)
        );
        assert_eq!(
            choose_cpu(&[], &[Codec::Hevc, Codec::H264], &w, Some("only")),
            Some(Codec::H264)
        );
        assert_eq!(
            choose_cpu(&[], &[Codec::Hevc], &w, Some("only")),
            Some(Codec::Hevc)
        );
        // Nothing in common; not such a receiver.
        assert_eq!(choose_cpu(&[], &[Codec::Av1], &w, Some("only")), None);
        assert_eq!(choose_cpu(&[], &[Codec::H264], &w, Some("prefer")), None);
        assert_eq!(CodecUse::Only.name(), Some("only"));
    }

    struct NoEncoder;
    impl EncoderFactory for NoEncoder {
        fn codecs(&self) -> Vec<Codec> {
            vec![Codec::H264, Codec::Av1]
        }
        fn open(&self, _: &EncoderConfig) -> io::Result<Box<dyn VideoEncoder>> {
            Err(io::Error::other("test"))
        }
    }

    #[test]
    fn idn_receivers_join_an_encoder_that_is_running_anyway() {
        use Codec::*;
        let both = [H264, Hevc];
        // HEVC going to an NDI receiver: an IDN receiver on SpeedHQ joins it.
        assert_eq!(join_running(&both, &[(Hevc, 1)], None), Some(Hevc));
        // Nothing it decodes is running, or only for itself: its own choice stands.
        assert_eq!(join_running(&[H264], &[(Hevc, 1)], None), None);
        assert_eq!(join_running(&both, &[(Hevc, 1)], Some(Hevc)), None);
        // On its own H.264 encoder while HEVC feeds another: one encode instead of two.
        assert_eq!(
            join_running(&both, &[(H264, 1), (Hevc, 1)], Some(H264)),
            Some(Hevc)
        );
        // The other receiver on that HEVC encoder, seeing the H.264 one: it stays, so
        // the two never swap.
        assert_eq!(
            join_running(&both, &[(H264, 1), (Hevc, 1)], Some(Hevc)),
            Some(Hevc)
        );
        // More receivers win over the codec order.
        assert_eq!(
            join_running(&both, &[(H264, 3), (Hevc, 1)], Some(Hevc)),
            Some(H264)
        );
        assert_eq!(
            join_running(&both, &[(H264, 2), (Hevc, 1)], None),
            Some(H264)
        );
    }

    #[test]
    fn ndi_receivers_get_hx_when_asked() {
        let both = [Codec::H264, Codec::Hevc];
        assert_eq!(choose_ndi(NdiVideo::SpeedHq, &both, true), None);
        assert_eq!(choose_ndi(NdiVideo::H264, &both, true), Some(Codec::H264));
        assert_eq!(choose_ndi(NdiVideo::Hevc, &both, true), Some(Codec::Hevc));
        assert_eq!(
            choose_ndi(NdiVideo::Hevc, &both, false),
            Some(Codec::H264),
            "an old receiver: H.264"
        );
        assert_eq!(
            choose_ndi(NdiVideo::Hevc, &[Codec::Hevc], false),
            None,
            "nothing it takes: SpeedHQ"
        );
        assert_eq!(
            choose_ndi(NdiVideo::H264, &[Codec::Av1], true),
            None,
            "no AV1 in NDI|HX"
        );
        for n in [NdiVideo::SpeedHq, NdiVideo::H264, NdiVideo::Hevc] {
            assert_eq!(NdiVideo::from_name(n.name()), Some(n));
        }
    }

    struct Decodes(Vec<Codec>);
    impl DecoderFactory for Decodes {
        fn codecs(&self) -> Vec<Codec> {
            self.0.clone()
        }
        fn open(&self, _: Codec) -> io::Result<Box<dyn VideoDecoder>> {
            Err(io::Error::other("test"))
        }
    }

    /// Without a preference an input asks in its decoder's order, so the best codec both
    /// ends can do is sent; a preference of its own goes before that.
    #[test]
    fn the_best_codec_both_ends_can_do_by_default() {
        let input = |codecs: &[Codec]| {
            CodecInput::new(Arc::new(Decodes(codecs.to_vec())), CodecUse::Prefer)
        };
        let out = CodecOutput::new(Arc::new(NoEncoder));
        let sent = |offered: &[Codec], i: &CodecInput| {
            choose(&out, offered, &i.wanted(), i.use_.name(), 1920 * 1080)
        };
        let mut all = input(&Codec::BEST_FIRST);
        assert_eq!(all.wanted(), [Codec::Av1, Codec::Hevc, Codec::H264]);
        for (offered, want) in [
            (&[Codec::H264, Codec::Hevc, Codec::Av1][..], Codec::Av1),
            (&[Codec::H264, Codec::Hevc][..], Codec::Hevc),
            (&[Codec::H264][..], Codec::H264),
        ] {
            assert_eq!(sent(offered, &all), Some(want));
        }
        // A decoder that doesn't put AV1 first is asked in its own order.
        let late = input(&[Codec::Hevc, Codec::H264, Codec::Av1]);
        assert_eq!(sent(&Codec::BEST_FIRST, &late), Some(Codec::Hevc));
        all.prefer = vec![Codec::H264, Codec::Hevc];
        assert_eq!(all.wanted(), [Codec::H264, Codec::Hevc]);
        assert_eq!(sent(&Codec::BEST_FIRST, &all), Some(Codec::H264));
    }

    #[test]
    fn the_receivers_choice_and_the_outputs_force() {
        let mut out = CodecOutput::new(Arc::new(NoEncoder));
        let offered = out.encoder.codecs();
        let w = [Codec::Hevc, Codec::Av1, Codec::H264];
        let (hd, uhd) = (1920 * 1080, 3840 * 2160);
        assert_eq!(out.policy, CodecPolicy::Auto);
        assert_eq!(
            choose(&out, &offered, &w, Some("prefer"), hd),
            Some(Codec::Av1)
        );
        assert_eq!(choose(&out, &offered, &w, Some("allow"), hd), None);
        assert_eq!(
            choose(&out, &offered, &w, Some("allow"), uhd),
            Some(Codec::Av1)
        );
        assert_eq!(choose(&out, &offered, &w, None, uhd), None);
        assert_eq!(
            choose(&out, &offered, &[Codec::Hevc], Some("prefer"), hd),
            None
        );
        out.policy = CodecPolicy::Offer;
        assert_eq!(choose(&out, &offered, &w, Some("allow"), uhd), None);
        assert_eq!(
            choose(&out, &offered, &w, Some("prefer"), hd),
            Some(Codec::Av1)
        );
        out.policy = CodecPolicy::Force;
        assert_eq!(
            choose(&out, &offered, &w, Some("allow"), hd),
            Some(Codec::Av1)
        );
        assert_eq!(
            choose(&out, &offered, &w, None, uhd),
            None,
            "never stays never"
        );
        assert_eq!(CodecPolicy::from_name("auto"), Some(CodecPolicy::Auto));
        assert_eq!(parse_names("h264, av1,vp9"), [Codec::H264, Codec::Av1]);
        assert_eq!(names(&[Codec::Hevc, Codec::H264]), "hevc,h264");
        assert_eq!(out.bitrate(1920, 1080), 8_000_000);
        assert_eq!(out.bitrate(64, 36), 500_000);
        assert_eq!(Codec::from_fourcc(*b"AV01"), Some(Codec::Av1));
    }
}
