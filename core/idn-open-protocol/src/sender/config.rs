//! The public shapes: a frame given to a sender, its settings, and its totals and status.

use super::*;

/// One uncompressed picture plus its audio, shared by all receivers.
pub struct MediaFrame {
    /// Closed captions to carry with this picture: A/53 `cc_data` (the encoder of a
    /// stream or recording puts them in the video; [`crate::cea608`]). Empty: none.
    pub captions: Vec<u8>,
    pub fourcc: Fourcc,
    pub width: usize,
    pub height: usize,
    /// In 8 bits. Shared, so a repeated picture costs no copy; those of a picture above 8
    /// bits ([`precise`](Self::precise)) are made when somebody first takes them.
    pub planes: crate::picture::Planes8,
    /// The picture's colours; `None`: the sender's own. Set as it is sent: from then on what
    /// receivers are told of it (the range and alpha are always the sender's).
    pub color: Option<crate::color::ColorConfig>,
    pub frame_rate: (u32, u32),
    /// Planar float audio for this frame (may be empty).
    /// Shared: a block handed on (a tap, a receiver's queue) costs no copy.
    pub audio: Vec<crate::samples::Samples>,
    pub sample_rate: u32,
    pub timecode: i64,
    pub timestamp: i64,
    /// Per-frame metadata XML, if any.
    pub metadata: Option<String>,
    /// Where `audio` lies on the sample timeline, if known: sent to receivers that take
    /// it (`audio-account/1`).
    pub account: Option<idn_sound::time::Account>,
    /// Send as two fields (even lines, then odd lines) instead of one progressive frame.
    pub interlaced: bool,
    /// Pre-encoded NDI|HX video (chapter 7): (FourCC, keyframe, compressed packet). When
    /// set, `planes` is ignored.
    pub hx_video: Option<([u8; 4], bool, Vec<u8>)>,
    /// Pre-encoded AAC audio (§7.2): (compressed packet, samples per channel, channels).
    /// When set, `audio` is ignored.
    pub hx_audio: Option<(Vec<u8>, u32, u32)>,
    /// Frames with the same id have identical pictures: their encoded payload is reused
    /// (static slides re-sent at the frame rate cost almost nothing). `None` = unique.
    pub content_id: Option<u64>,
    /// The picture above 8 bits (P216 convention), coded with high precision for
    /// full-quality, progressive, new-format receivers (§3.9.5, §E.7).
    pub precise: Option<Arc<Vec<crate::shq::Plane16>>>,
    /// The picture on the GPU instead (§E.27), for this process's inputs that take it
    /// there ([`Output::send_planes_gpu_only`](crate::api::Output::send_planes_gpu_only)):
    /// then `planes` have their sizes and no samples, and receivers elsewhere get no picture.
    #[cfg(feature = "gpu")]
    pub gpu: Option<crate::gpu::GpuPicture>,
    /// When the sender was handed it: how long it has waited in a receiver's queue goes by
    /// this. Set as it is sent; `None` until then.
    pub handed: Option<Instant>,
}

impl MediaFrame {
    /// A picture whose planes have their sizes and no samples: on the GPU only (§E.27).
    /// It goes to receivers that take it there, and nowhere else.
    pub fn samples_missing(&self) -> bool {
        self.hx_video.is_none() && !self.planes.is_empty() && !self.planes.has_samples()
    }
}

/// No picture and no sound (a starting point for `..Default::default()`).
impl Default for MediaFrame {
    fn default() -> Self {
        MediaFrame {
            captions: Vec::new(),
            fourcc: Fourcc::Shq2,
            width: 0,
            height: 0,
            planes: Default::default(),
            color: None,
            frame_rate: (30, 1),
            audio: Vec::new(),
            sample_rate: 48_000,
            timecode: 0,
            timestamp: 0,
            metadata: None,
            account: None,
            interlaced: false,
            hx_video: None,
            hx_audio: None,
            content_id: None,
            precise: None,
            #[cfg(feature = "gpu")]
            gpu: None,
            handed: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SenderConfig {
    /// Full NDI name, `HOST (name)`.
    pub name: String,
    pub quality: u8,
    /// `ndi_capabilities` attributes to announce, if any.
    pub capabilities: Vec<(String, String)>,
    /// Offer multicast to receivers that accept it (§6.4; off by default in NDI).
    pub multicast: bool,
    /// The source is NDI|HX: announce `q_change_slow` as kind 3 (§7.1.2).
    pub hx: bool,
    /// Target video bit rate per receiver in Mbit/s; Q adapts each frame (never above
    /// `quality`, never below 50). `None` = fixed `quality`.
    pub target_mbps: Option<f64>,
    /// Colour description announced to receivers with color/1 active (§E.7).
    pub color: crate::ext::ColorInfo,
    /// Encryption with receivers that share the site passphrase (secure/1, §E.8).
    pub secure: Option<crate::secure::SecureConfig>,
    /// The IDN link (`link/1`, §E.11): IDN receivers connect over one encrypted QUIC
    /// connection on UDP at this sender's port. `None`: off.
    pub link: Option<crate::link::LinkConfig>,
    /// One stream per video frame on links (`frames/1`, §E.13), for receivers that ask.
    pub frame_streams: bool,
    /// Quality follows each IDN receiver (`adapt/1`, §E.16.1), never below this floor.
    /// `None`: fixed quality.
    pub adapt_floor: Option<u8>,
    /// Messages lost on the way to an IDN receiver lower its quality (`adapt/1`), and slow
    /// file transfers with its device, only above this share of a second's pictures or
    /// sound messages, in % ([`LOSS_PCT`] by default). One alone never does.
    pub loss_pct: f64,
    /// Changed regions only (`regions/1`, §E.15), for receivers that ask.
    pub regions: bool,
    /// Who gets the multicast stream, signatures and key changes (`mcast/1`, §E.17),
    /// when `multicast` is on.
    pub mc: crate::mcast::McConfig,
    /// Compressed video for IDN receivers that want it (`codec/1`, §E.18).
    pub codec: Option<crate::codec::CodecOutput>,
    /// A routing source (§1.8): no media of its own; receivers are sent to the source
    /// this names, and to the next one when it changes. See [`crate::api::Router`].
    pub route: Option<Arc<Route>>,
    /// Announce `identify/1` (§E.29): the program handles receivers' requests. Off: not
    /// announced, never active, requests ignored.
    pub identify: bool,
    /// The networks to send over at once (`roads/1`), on links: receivers that take part
    /// are told this machine's addresses on them.
    pub networks: crate::roads::Networks,
}

/// Everything a sender has sent, to all receivers together, since it started
/// (NDI's `*-sent` monitor counters, §8.3.6.1).
#[derive(Debug, Default)]
pub struct SendTotals {
    /// Video messages sent.
    pub video_frames: std::sync::atomic::AtomicU64,
    /// Video bytes sent.
    pub video_bytes: std::sync::atomic::AtomicU64,
    /// Audio messages sent.
    pub audio_frames: std::sync::atomic::AtomicU64,
    /// Audio bytes sent.
    pub audio_bytes: std::sync::atomic::AtomicU64,
    /// Blocks of sound a receiver didn't get, counted once for each such receiver.
    pub audio_dropped: std::sync::atomic::AtomicU64,
    /// Metadata messages sent (kind 3, counted once per receiver).
    pub metadata_frames: std::sync::atomic::AtomicU64,
    /// Metadata bytes sent.
    pub metadata_bytes: std::sync::atomic::AtomicU64,
    /// Frames skipped for receivers that have left since (those still here count their
    /// own, [`ClientShared::skipped`](super::ClientShared::skipped)).
    pub skipped_for_gone: std::sync::atomic::AtomicU64,
    /// Of those, while the receiver took its pictures from this machine's shared memory.
    pub skipped_for_gone_memory: std::sync::atomic::AtomicU64,
    /// Of those, while it took them on the GPU.
    pub skipped_for_gone_gpu: std::sync::atomic::AtomicU64,
}

/// Pictures skipped for receivers that were behind, by how they took their pictures then.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SkippedBy {
    /// Over a connection (or not taking pictures any way yet).
    pub connection: u64,
    /// From this machine's shared memory (§E.26).
    pub memory: u64,
    /// GPU to GPU on this machine (§E.27).
    pub gpu: u64,
}

/// A sender's state for monitoring (§E.5.1), from [`Sender::status`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SenderStatus {
    /// Receivers in an accepted session.
    pub receivers: usize,
    /// Of those, encrypted.
    pub encrypted: usize,
    /// Frames skipped for receivers that were behind, summed, since the sender started
    /// (receivers that have left included: it never falls when one goes).
    pub skipped: u64,
    /// [`skipped`](Self::skipped) by how the receivers took their pictures.
    pub skipped_by: SkippedBy,
    /// The pictures waiting for all receivers now, and how long since the oldest was handed
    /// to the sender; `dropped` is [`skipped`](Self::skipped).
    pub waited: idn_common::waiting::Waited,
    /// Some receiver has this source on program / on preview.
    pub on_program: bool,
    /// See `on_program`.
    pub on_preview: bool,
    /// Totals since the sender started: video frames, video bytes, audio frames, audio bytes.
    pub sent: (u64, u64, u64, u64),
    /// Metadata messages and bytes sent since the sender started.
    pub metadata_sent: (u64, u64),
    /// Each receiver: name, current encode quality (its own: rate control and `adapt/1`),
    /// frames skipped and audio messages dropped for it.
    pub per_receiver: Vec<(String, u8, u64, u64)>,
    /// Blocks of sound that receivers didn't get since the sender started, counted for each
    /// receiver: left out because it was behind, or because this machine can't send them all in
    /// time, or not sent by an error. (Receivers that have left included.)
    pub sound_dropped: u64,
    /// How many threads send the sound now: one, and more while that has too much to do.
    pub sound_threads: usize,
    /// Turns of the sound's threads that took longer than the block they carried plays, since
    /// the sender started. A turn is from taking a block until every receiver's way has it
    /// (time a thread didn't get to run included; however many threads were late with a block,
    /// it counts once). One now and then is caught up; a number that keeps growing means the
    /// sound can't keep up here.
    pub sound_late_turns: u64,
    /// The longest turn of the sound's threads since the sender started.
    pub sound_worst_turn: Duration,
    /// For each receiver in [`per_receiver`](Self::per_receiver), in the same order: the
    /// quality the multicast stream it takes is encoded at (§6.4), which is what it gets;
    /// `None` when it isn't on the multicast stream.
    pub per_receiver_group_q: Vec<Option<u8>>,
    /// Receivers on this machine taking the pictures from the ring (§E.26).
    pub machine_readers: usize,
    /// Of those, the ones taking them GPU to GPU (§E.27).
    pub gpu_readers: usize,
    /// Of [`machine_readers`](Self::machine_readers), the ones taking a smaller picture,
    /// from that size's rings.
    pub small_readers: usize,
    /// SpeedHQ pictures encoded since the start (still while only receivers on this
    /// machine watch).
    pub shq_encodes: u64,
    /// Compressed-video encoders running now (H.264/HEVC/AV1, `codec/1`), and access
    /// units they encoded since the start.
    pub codec_encoders: usize,
    pub codec_encoded: u64,
}
