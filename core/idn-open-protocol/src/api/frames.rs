//! What goes in and out of an output: frames, tapped frames, sound blocks, errors,
//! receivers' messages and statistics.

use super::*;

/// A Y'CbCr picture for [`Output::send_planes`].
#[derive(Debug, Clone)]
pub struct PlanarFrame {
    /// The plane layout: [`Fourcc::Shq2`] (4:2:2), `Shq0` (4:2:0) or `Shq4` (4:4:4).
    pub layout: Fourcc,
    /// Width in pixels, as [`VideoFrame::width`].
    pub width: usize,
    /// Height in pixels.
    pub height: usize,
    /// Y, Cb, Cr: 8 bits, limited range (Y 16–235, Cb/Cr 16–240), BT.709.
    pub planes: Arc<Vec<crate::shq::Plane>>,
    /// As [`VideoFrame::timestamp`].
    pub timestamp: Option<i64>,
    /// As [`VideoFrame::timecode`].
    pub timecode: Option<i64>,
    /// Audio to send with this picture.
    pub audio: Option<AudioBlock>,
    /// The same picture, already compressed (from a file), for IDN inputs that take its
    /// codec (`codec/1`); needs [`OutputConfig::codec`] offering that codec.
    pub coded: Option<crate::codec::CodedPicture>,
}

/// A picture (or an audio block alone: no planes) as an output sent it, for
/// [`Output::tap`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct TappedFrame {
    /// The plane layout (SHQ2 4:2:2, SHQ7 4:2:2 with alpha, SHQ0, SHQ4).
    pub layout: Fourcc,
    /// Width in pixels (0 for audio alone).
    pub width: usize,
    /// Height in pixels.
    pub height: usize,
    /// Y, Cb, Cr (and alpha): 8 bits, limited range. Empty for audio alone.
    pub planes: Arc<Vec<crate::shq::Plane>>,
    /// The output's frame rate.
    pub frame_rate: (u32, u32),
    /// Timecode, 100 ns units.
    pub timecode: i64,
    /// Timestamp, 100 ns since the Unix epoch: the one the frame was sent with, by default (and
    /// for a switcher's program) read anew for every frame from site time while the machine's
    /// site clock is usable, else from the system's clock. So it follows a step of the clock it
    /// is read from: one of the system's clock at once without a Node, within about a second
    /// where the Node gives this machine's own clock, and not at all on the site's PTP clock,
    /// whose own steps it follows. For a time that goes on across a step of over 50 ms, take
    /// `timecode` (by default the output's own clock, [`Output::timecode_now`]).
    pub timestamp: i64,
    /// Planar float audio sent with it (may be empty); shared with the output's
    /// receivers, not a copy.
    pub audio: Vec<Samples>,
    /// Audio sample rate.
    pub sample_rate: u32,
    /// Where the first sample of `audio` lies on the sample timeline, when it is known: as
    /// it was given to the output ([`AudioOptions::account`]), or with
    /// [`with_account`](Self::with_account). A recorder then places the sound by its number
    /// and not by `timestamp`.
    pub account: Option<idn_sound::time::Account>,
    /// Closed captions carried with the picture: A/53 `cc_data`
    /// ([`Output::caption_next`], [`crate::cea608`]); empty: none.
    pub captions: Vec<u8>,
    /// The picture on the application's GPU too, for a tap made with
    /// [`Output::tap_gpu_while`] (§E.27): then `planes` may have their sizes and no
    /// samples. The tap's own copy.
    #[cfg(feature = "gpu")]
    pub gpu: Option<crate::gpu::GpuPicture>,
    /// The picture above 8 bits, when the output sent one ([`Pixels::P216`],
    /// [`Pixels::P016`] or [`Output::send_planes_precise`]: HDR or 10-bit): 16-bit Y, Cb,
    /// Cr (4:2:2, or 4:2:0 with `layout` SHQ0; an 8-bit value v as v × 256), beside
    /// `planes`. What a recorder of an HDR program encodes in 10 bits
    /// (`Output::color_info` says its transfer).
    pub precise: Option<Arc<Vec<crate::shq::Plane16>>>,
}

impl TappedFrame {
    /// A picture built outside an output, for whatever takes tapped frames (a recorder such
    /// as `idn-ffmpeg`'s gateway): e.g. a switcher input recorded on its own. Planes are
    /// 8-bit limited-range Y'CbCr in `layout` (SHQ2 4:2:2, SHQ7 with alpha, SHQ0, SHQ4).
    /// No sound; add it with [`with_audio`](Self::with_audio).
    pub fn picture(
        layout: Fourcc,
        width: usize,
        height: usize,
        planes: Arc<Vec<crate::shq::Plane>>,
        frame_rate: (u32, u32),
        timecode: i64,
        timestamp: i64,
    ) -> TappedFrame {
        TappedFrame {
            layout,
            width,
            height,
            planes,
            frame_rate,
            timecode,
            timestamp,
            audio: Vec::new(),
            sample_rate: 48_000,
            account: None,
            captions: Vec::new(),
            #[cfg(feature = "gpu")]
            gpu: None,
            precise: None,
        }
    }

    /// Sound alone (no picture), as an output sends its sound apart from its pictures:
    /// planar float, one `Vec` per channel.
    pub fn sound<S: Into<Samples>>(
        audio: Vec<S>,
        sample_rate: u32,
        frame_rate: (u32, u32),
        timecode: i64,
        timestamp: i64,
    ) -> TappedFrame {
        TappedFrame::picture(
            Fourcc::Shq2,
            0,
            0,
            Arc::new(Vec::new()),
            frame_rate,
            timecode,
            timestamp,
        )
        .with_audio(audio, sample_rate)
    }

    /// The same frame with sound: planar float, one buffer per channel (`Vec<f32>`s,
    /// wrapped without a copy, or [`Samples`] already shared).
    pub fn with_audio<S: Into<Samples>>(mut self, audio: Vec<S>, sample_rate: u32) -> TappedFrame {
        self.audio = audio.into_iter().map(Into::into).collect();
        self.sample_rate = sample_rate;
        self
    }

    /// The same frame, its sound's place on the sample timeline said (`None`: not known).
    ///
    /// The number is of the moment the pictures' `timestamp` counts too: sound whose first
    /// sample's number is that of a picture's timestamp is recorded at that picture. Where
    /// pictures are stamped later than they were taken (a program's, with the moment it was
    /// composed), the sound's number has to be moved by as much. What the account says was
    /// added to the sound since is not looked at.
    pub fn with_account(mut self, account: Option<idn_sound::time::Account>) -> TappedFrame {
        self.account = account;
        self
    }
}

/// Audio: planar 32-bit float, nominally −1.0..1.0.
///
/// Either attach it to video frames ([`VideoFrame::audio`], about one frame's duration
/// with each, e.g. 1601 or 1602 samples per channel at 48 kHz and 29.97 fps), or send it
/// on its own with [`Output::send_audio`], in blocks of any length, e.g. from an audio
/// callback.
///
/// Timing of attached audio: the block's **first sample** gets the frame's timecode, so
/// attach the samples that start with that picture. Samples that belong to an earlier
/// picture, attached to a later frame, come out late by the difference (a frame's worth
/// of queued audio on the next frame is about 33 ms late at 30 fps). Audio from a frame
/// that was replaced before sending keeps its own time. When audio and video come from
/// separate clocks or queues, prefer [`Output::send_audio`] with the media timecode.
///
/// The default is empty (no channels, rate 0): what `std::mem::take` leaves of a block
/// whose channels went on to be sent.
#[derive(Debug, Clone, Default)]
pub struct AudioBlock {
    /// Samples per second, e.g. 48000.
    pub sample_rate: u32,
    /// One buffer per channel, all the same length. Up to 256 channels. Shared
    /// ([`Samples`]): a block cloned or sent to several outputs copies no sound.
    pub channels: Vec<Samples>,
}

impl AudioBlock {
    /// A block from one buffer per channel (wrapped, not copied).
    pub fn new(sample_rate: u32, channels: Vec<Vec<f32>>) -> Self {
        AudioBlock {
            sample_rate,
            channels: Samples::share(channels),
        }
    }

    /// A block of channels already shared (a [`SamplePool`](crate::samples::SamplePool)'s,
    /// or another block's).
    pub fn shared(sample_rate: u32, channels: Vec<Samples>) -> Self {
        AudioBlock {
            sample_rate,
            channels,
        }
    }
}

/// A frame to send: its size, its time, sound to go with it, and its [`Pixels`]: RGBA
/// (the usual case) or 16-bit Y'CbCr, 4:2:2 ([`Pixels::P216`]) or 4:2:0
/// ([`Pixels::P016`]).
///
/// Build one with [`VideoFrame::rgba`], [`bgra`](VideoFrame::bgra),
/// [`p216`](VideoFrame::p216) or [`p016`](VideoFrame::p016), or with
/// [`VideoFrame::new`] and the [`Pixels`] spelled out (padded rows, say).
///
/// Pixel buffers are `Arc`s, so sending the same buffer again (a static slide) copies
/// nothing and is detected as a repeat.
#[derive(Debug, Clone)]
pub struct VideoFrame {
    /// Width in pixels, 1–8192. IDN inputs take pictures up to 4K (4096 × 2160 pixels,
    /// either way round) and refuse larger ones, unless their
    /// [`InputConfig::max_picture`](crate::input::InputConfig::max_picture) says more; a
    /// SpeedHQ or compressed picture over 8192 × 4320 pixels may be refused by any decoder.
    pub width: usize,
    /// Height in pixels, 1–8192.
    pub height: usize,
    /// The picture, in one of the layouts an output takes.
    pub pixels: Pixels,
    /// When the frame was made, in 100 ns units since the Unix epoch. Receivers get it
    /// unchanged and can use it to line up sources. `None`: the time of `send`.
    pub timestamp: Option<i64>,
    /// The frame's timecode in 100 ns units, on your own media timeline (use the same
    /// timeline for [`Output::send_audio`]). `None` (the usual case): the output's clock
    /// (see [`Output::timecode_now`]), which `send_audio` also uses by default.
    pub timecode: Option<i64>,
    /// Audio to send with this frame, if any.
    pub audio: Option<AudioBlock>,
}

/// A [`VideoFrame`]'s picture: one of the layouts an output takes.
#[derive(Debug, Clone)]
pub enum Pixels {
    /// 8 bits per channel, four bytes a pixel: R, G, B, A (B, G, R, A with `bgr`),
    /// sRGB-encoded (as rendered).
    Rgba {
        /// The pixels, row after row.
        data: Arc<[u8]>,
        /// Bytes from one row to the next, at least `4 * width`.
        stride: usize,
        /// How the colour relates to its alpha: [`AlphaMode::Opaque`] (alpha ignored),
        /// `Straight` or `Premultiplied` (as most GPU renderers produce).
        alpha: AlphaMode,
        /// The pixels are B, G, R, A in that order rather than R, G, B, A (a screen's
        /// BGRx, as most desktops give it): converted as they are, with no reordered copy.
        bgr: bool,
    },
    /// 16-bit Y'CbCr 4:2:2 in the P216 layout: first `width * height` Y samples, then
    /// `height` rows of `width` interleaved Cb, Cr samples. Limited range; an 8-bit value
    /// `v` is `v << 8`. Width must be even. For 10-bit and HDR sources such as capture
    /// cards: coded with extra precision, so smooth gradients keep about 11 bits.
    /// Describe the source with [`OutputConfig::color_info`].
    P216(Arc<[u16]>),
    /// 16-bit Y'CbCr 4:2:0 in the P016 layout: first `width * height` Y samples, then
    /// `ceil(height / 2)` rows of `width` interleaved Cb, Cr samples (each chroma row
    /// serves two picture rows). Otherwise as [`Pixels::P216`]; sent as SpeedHQ 4:2:0
    /// (SHQ0).
    P016(Arc<[u16]>),
}

impl VideoFrame {
    /// A frame of `pixels`, with no time of its own (the output's clock) and no sound.
    pub fn new(width: usize, height: usize, pixels: Pixels) -> Self {
        VideoFrame {
            width,
            height,
            pixels,
            timestamp: None,
            timecode: None,
            audio: None,
        }
    }

    /// An RGBA frame with rows packed tightly (`stride = 4 * width`).
    pub fn rgba(width: usize, height: usize, rgba: Arc<[u8]>, alpha: AlphaMode) -> Self {
        let pixels = Pixels::Rgba {
            data: rgba,
            stride: width * 4,
            alpha,
            bgr: false,
        };
        VideoFrame::new(width, height, pixels)
    }

    /// A BGRA frame (a screen's BGRx: alpha ignored with [`AlphaMode::Opaque`]) with rows
    /// packed tightly; for padded rows, build the [`Pixels::Rgba`] with its `stride` and
    /// `bgr` set. The same as [`VideoFrame::rgba`] but for the byte order: the output
    /// converts it as it is, without a reordered copy first.
    pub fn bgra(width: usize, height: usize, bgra: Arc<[u8]>, alpha: AlphaMode) -> Self {
        let pixels = Pixels::Rgba {
            data: bgra,
            stride: width * 4,
            alpha,
            bgr: true,
        };
        VideoFrame::new(width, height, pixels)
    }

    /// A 16-bit Y'CbCr 4:2:2 frame ([`Pixels::P216`] has the layout), for 10-bit and HDR
    /// sources such as capture cards.
    pub fn p216(width: usize, height: usize, data: Arc<[u16]>) -> Self {
        VideoFrame::new(width, height, Pixels::P216(data))
    }

    /// A 16-bit Y'CbCr 4:2:0 frame ([`Pixels::P016`] has the layout): as
    /// [`VideoFrame::p216`], with half the chroma rows (an HDR program composed in 4:2:0,
    /// idn-switcher.md §S.2a).
    pub fn p016(width: usize, height: usize, data: Arc<[u16]>) -> Self {
        VideoFrame::new(width, height, Pixels::P016(data))
    }
}

/// Y, Cb, Cr planes from a P216 buffer (`chroma_rows` = `h`) or a P016 one (4:2:0:
/// `ceil(h / 2)` chroma rows): Y as it is, then each row's interleaved Cb, Cr pairs.
pub(super) fn planes16(
    d: &[u16],
    w: usize,
    h: usize,
    chroma_rows: usize,
) -> Vec<crate::shq::Plane16> {
    let y = crate::shq::Plane16 {
        width: w,
        height: h,
        data: d[..w * h].to_vec(),
    };
    let c = &d[w * h..w * h + w * chroma_rows];
    // Both chroma planes in one pass over the pairs.
    let (mut cb, mut cr) = (
        Vec::with_capacity(c.len() / 2),
        Vec::with_capacity(c.len() / 2),
    );
    for pair in c.as_chunks::<2>().0 {
        cb.push(pair[0]);
        cr.push(pair[1]);
    }
    let plane = |data| crate::shq::Plane16 {
        width: w / 2,
        height: chroma_rows,
        data,
    };
    vec![y, plane(cb), plane(cr)]
}

/// Why [`Output::send`] or [`Output::send_audio`] refused a frame.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SendError {
    /// The frame's size, stride or buffer length are inconsistent.
    BadFrame(String),
    /// The audio's channels, length or sample rate are unusable.
    BadAudio(String),
    /// The metadata isn't sendable, or too many messages are waiting.
    BadMetadata(String),
    /// The output has stopped (it is being dropped or closed).
    Closed,
}

impl fmt::Display for SendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SendError::BadFrame(m) => write!(f, "bad frame: {m}"),
            SendError::BadAudio(m) => write!(f, "bad audio: {m}"),
            SendError::BadMetadata(m) => write!(f, "bad metadata: {m}"),
            SendError::Closed => write!(f, "output closed"),
        }
    }
}

impl std::error::Error for SendError {}

/// A metadata message a receiver sent to an output ([`Output::recv_messages`]).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ReceiverMessage {
    /// The receiver's name, as it gave it.
    pub receiver: String,
    /// The message (XML).
    pub xml: String,
    /// Whether it came over a session authenticated as a device of this machine's site
    /// (`secure/2`).
    pub site: bool,
    /// Whether it came from a computer linked to this one (`pair/1`, §E.28).
    pub linked: bool,
}

/// Counters since the output was created, for monitoring.
///
/// Returned by [`Output::stats`]; you never build one. Marked `#[non_exhaustive]` so new
/// counters can be added without breaking you — match with a trailing `..`, and read the
/// fields you use rather than destructuring the whole struct.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct OutputStats {
    /// Frames passed to `send`.
    pub submitted: u64,
    /// Frames replaced in the mailbox before the worker took them (the host was faster
    /// than the output could process).
    pub replaced: u64,
    /// Frames sent that were identical to the previous one (encoding reused).
    pub repeated: u64,
    /// New pictures left unconverted because nothing took them: no receiver that asked for
    /// pictures, no tap that wants some ([`Output::picture_rests`]).
    pub rested: u64,
    /// Encrypted multicast (`mcast/1`): group key changes so far.
    pub mc_key_changes: u64,
    /// Encrypted multicast: receivers on it now.
    pub mc_receivers: usize,
    /// Encrypted multicast: messages re-sent to receivers that lost them.
    pub mc_resent: u64,
    /// Compressed video (`codec/1`): pictures encoded on the GPU so far.
    pub codec_encoded: u64,
    /// Compressed video: pictures sent as they came (a file's own, [`PlanarFrame::coded`]).
    pub codec_passed: u64,
    /// Receivers on this machine taking the pictures from shared memory (§E.26).
    pub machine_readers: usize,
    /// Of those, the ones taking them GPU to GPU (§E.27); while all do, the pictures'
    /// samples aren't copied into shared memory.
    pub gpu_readers: usize,
    /// SpeedHQ pictures encoded since the start: still while only receivers on this
    /// machine watch.
    pub shq_encodes: u64,
    /// Compressed-video encoders running now (`codec/1`).
    pub codec_encoders: usize,
}

/// A receiver listening to an output, from [`Output::listeners`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Listener {
    /// The receiver's name as it gave it (`HOST (name)` for IDN receivers).
    pub name: String,
    /// What it is (§A.16), a
    /// [`ReceiverKind::name`](crate::node::routing::ReceiverKind::name) value: `program`,
    /// `sound_card`, `asio_driver`, `network_device`, `desk`, `switcher`; `other` when it
    /// doesn't say (NDI receivers, an IDN receiver before its first report).
    pub kind: String,
    /// How media reaches it, as its report says (`squic`, `quic`, `tcp`, `udp`,
    /// `multicast`, `inline`, `link`); empty before its first report and for NDI
    /// receivers.
    pub transport: String,
}
