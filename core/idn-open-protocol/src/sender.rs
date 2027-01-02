//! The sender role: accepts receivers on the control port (chapter 1), honours their
//! requests, and delivers media on the transport they advertise (chapters 2, 6) or on
//! the control connection (§1.6).

use crate::control::{self, element, parse_element};
use crate::frame::{Frame, Limits, kind, read_frame};
use crate::media::{AudioHeader, VideoHeader, fowt_encode};
use crate::quic::client::Client as QuicClient;
use crate::shq::encode::{EncodeInput, EncodeOptions, encode};
use crate::shq::{Fourcc, Plane};
use crate::transport::{tcp, udp};
use bytes::Bytes;
use idn_common::sync::{BoostMutex, LockOk as _};
use std::collections::VecDeque;
use std::io::{self, Read as _, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

mod bundle;
mod cache;
mod frames;
mod hub;
mod session;
mod small;
mod sound;
use frames::*;
use session::*;
use small::*;
use sound::*;

mod gpu;
mod start;
mod wants;

mod config;
mod dispatch;
mod quality;
mod queue;
mod receivers;
pub use config::{MediaFrame, SendTotals, SenderConfig, SenderStatus, SkippedBy};
use dispatch::*;
pub(crate) use frames::channels_picked;
pub(crate) use queue::sound_len;
use queue::{has_picture, has_sound};
use receivers::*;

/// How a receiver's session was authenticated, for what it may ask (§E.25, §E.28).
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trust {
    /// Neither: unencrypted, or with the site passphrase only.
    None,
    /// A device of this machine's site (`secure/2`).
    Site,
    /// A computer linked to this one (`pair/1`).
    Linked,
}

/// Receivers' messages arrived (any output of this process): a count, and its wake-up
/// ([`Output::wait_control`](crate::api::Output::wait_control) waits on it instead of
/// looking every few milliseconds: a game's input waited up to 10 ms).
pub(crate) static METADATA_ARRIVED: (Mutex<u64>, Condvar) = (Mutex::new(0), Condvar::new());

fn metadata_arrived() {
    *METADATA_ARRIVED.0.lock_ok() += 1;
    METADATA_ARRIVED.1.notify_all();
}

/// Encoded-payload cache key. Receivers asking for the same size (the proxy, or `adapt/1`
/// sizes) share an encode.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct CacheKey {
    /// The frame's content id.
    content: u64,
    new_format: bool,
    short_dc: bool,
    /// The coded picture size.
    size: (usize, usize),
    quality: u8,
    field_id: u32,
    /// For a region update (§E.15): the content id it updates.
    base: Option<u64>,
    /// Coded from 16 bits: the frame's 16-bit planes (a proxy receiver and a full one of a
    /// small 16-bit source ask the same size, but not the same payload), or its picture on
    /// the GPU, at any size.
    precise: bool,
}

/// What an output makes once for all its receivers, in parts that each keep their own
/// locks: the SpeedHQ payloads, the scaled pictures, the sound as sent, this machine's
/// rings (§E.26), and the application's GPU with the SpeedHQ encoder there (§E.27).
///
/// Lock order (held → may take), as the code does it:
/// - A smaller size's rings (`small`): their `making` first, held while the picture is
///   scaled and put in (the other parts' leaf locks, and that set's own `putting`,
///   `settling` and `rings`, are taken under it), a wait for the GPU's copy included.
///   `small` itself is a leaf.
/// - `MachineRings`: `putting` → `rings` and `making_sound` → `rings`, taken in them only to
///   look and to note.
///   `settling` → `rings`: `settling` is held through a wait for the GPU, `rings` taken in
///   it only to look and to note, never through the wait.
///   `rings` is held while a sound block is copied into its ring, by the thread that sends
///   the output's sound; never while a picture is, nor while a ring is made or let go.
/// - `GpuShq`: `encoder` → `hand`, `encoder` → `missed`, and `encoder` → `failed`.
///   (Rounding to 8 bits, `narrow`, is for others than the encoder, and never done in it.)
///   `encoder` is held through every encode on the GPU and through the warm-up (pipelines
///   made, a first encode): nothing on the application's frame path takes it (`GpuShq::made` reads a flag).
/// - Every other lock is a leaf: nothing is taken while it is held, and no part's lock is
///   held while another part's is taken. A value made once for many receivers (a payload,
///   a scaled picture, a sound block) is made outside its part's lock: others asking for
///   the same one wait on its `OnceLock`, not on a mutex, and the making may take the
///   other parts' locks (a payload's picture scaled first, or encoded on the GPU).
#[derive(Default)]
pub struct EncodeCache {
    /// SpeedHQ payloads, each encoded once however many receivers take it.
    shq: ShqCache,
    /// Pictures scaled to the sizes receivers asked for.
    scaled: ScaledPictures,
    /// Those sizes.
    sizes: Sizes,
    /// A frame's sound as receivers take it, and sound that came as AAC.
    sound: SoundCache,
    /// Receivers on this machine (`machine/2`, §E.26): the rings their pictures and sound
    /// go through.
    machine: MachineRings,
    /// The same for those of them that asked for a smaller picture: a set of rings for
    /// each size they take, pictures only (their sound comes from `machine`).
    small: SmallSets,
    /// The application's GPU and the SpeedHQ encoder there (`gpu/1`, §E.27); shared with
    /// the threads that warm the encoder up.
    #[cfg(feature = "gpu")]
    gpu: Arc<GpuShq>,
    /// The output's hardware encoders, when it has an encoder (`codec/1`, §E.18.3).
    codec: std::sync::OnceLock<Arc<CodecHub>>,
}

/// Encoded payloads by `CacheKey`, shared by all receivers of one sender. Small: only
/// recent content is worth keeping. An entry exists from the moment its encode starts,
/// so receivers asking for the same picture at once wait for that one encode instead of
/// each encoding it (encode CPU grew with every stage display watching the output).
#[derive(Default)]
struct ShqCache {
    entries: Mutex<Vec<(CacheKey, Encoded)>>,
    /// SpeedHQ pictures encoded (each picture once, however many receivers): stays
    /// still while only receivers on this machine watch (§E.26).
    encodes: std::sync::atomic::AtomicU64,
}

/// The smaller sizes receivers ask an output for, and when each was last asked: a scaled
/// picture and an encode each, so only so many at once ([`Sizes::given`]).
#[derive(Default)]
struct Sizes(Mutex<Vec<((u32, u32), Instant)>>);

/// Pictures scaled for receivers that asked for a size, shared between receivers of the
/// same size, by frame and size.
#[derive(Default)]
struct ScaledPictures {
    /// Scaled from the samples; shared with the encoders (`CodecHub`) too. Scaling 1080p
    /// down costs about 5 ms, and was done once per receiver.
    planes: Arc<Scaled>,
    /// Pictures on the GPU shrunk there (the proxy), and the pass that shrinks them (by
    /// its device's key).
    #[cfg(feature = "gpu")]
    gpu: PerFrame<(usize, usize), Option<crate::gpu::GpuPicture>, 8>,
    #[cfg(feature = "gpu")]
    shrink: Mutex<Option<(Option<u64>, Arc<crate::gpu::PlaneShrink>)>>,
}

/// Sound made once for every receiver that takes it the same way.
#[derive(Default)]
struct SoundCache {
    /// A frame's sound as sent, shared between receivers asking for it the same way (float
    /// or 16-bit, scrambled or not, the same channels): encoded once a block, not once per
    /// receiver, and one buffer for all of them (`None`: nothing to send). More kept than
    /// pictures: sound comes in many small blocks, and the threads that send them may be some
    /// blocks apart (one further behind than this makes them again).
    sent: PerFrame<AudioKey, Option<Bytes>, 64>,
    /// Sound that came as AAC, by content id (the latest few), for inputs that take it.
    coded: Mutex<VecDeque<(u64, Arc<crate::codec::CodedAudio>)>>,
}

/// This machine's rings (`machine/2`, §E.26): the shared memory that pictures and sound
/// go through to receivers on this machine, and the frames' numbers as sent.
#[derive(Default)]
struct MachineRings {
    /// The rings, and the last pictures put in them (once however many read them). Never
    /// held while a picture is copied: the sound's ring waits for nobody's picture.
    /// (The thread that sends the sound takes it for each block: whoever holds it is let run,
    /// and nothing slow is done under it.)
    rings: BoostMutex<MachineRing>,
    /// The sound ring a block asked for, as none there holds it or enough like it
    /// ([`sound_ring`](crate::machine::sound_ring)): a slot's bytes, times 65,536, and the
    /// slots; 0: none. It is made by a receiver's thread
    /// (`making_sound` held).
    sound_need: std::sync::atomic::AtomicU64,
    making_sound: Mutex<()>,
    /// Held while a picture is put in, one after another (taken before `rings`): a second
    /// receiver's thread that wants the same one waits for it here.
    putting: Mutex<()>,
    /// Held while a receiver's thread waits for the GPU's copies (taken before the others,
    /// never by the application's thread): another's waits for the same copies here.
    #[cfg(feature = "gpu")]
    settling: Mutex<()>,
    /// A smaller size's rings: held while a picture is scaled and put in, so each is made
    /// once; the pictures looked at so far, for the receivers' one in N (§E.16.2).
    making: Mutex<Making>,
    /// While a receiver on this machine may use the rings: pictures numbered as sent, so a
    /// receiver's thread that is behind never puts an older one in after a newer one
    /// (its pictures went backwards for the others).
    live: std::sync::atomic::AtomicBool,
    numbers: Mutex<(u64, VecDeque<Numbered>)>,
}

/// The application's GPU ([`Sender::use_gpu`], `gpu/1`, §E.27), and SpeedHQ encoded there
/// from the pictures there.
#[cfg(feature = "gpu")]
#[derive(Default)]
struct GpuShq {
    hand: Mutex<TheirGpu>,
    /// The encoder, with its device's key (made when first wanted; `Err`: it couldn't be, tried
    /// again by `failed`).
    encoder: Mutex<Option<EncoderThere>>,
    /// When it is made again after it couldn't be; `None`: it never failed.
    failed: Mutex<Option<idn_common::backoff::Retry>>,
    /// The encoder was made and works (`encoder` is `Some(Ok)`), readable without its
    /// lock.
    ok: std::sync::atomic::AtomicBool,
    /// When the GPU last couldn't encode or shrink a picture: pictures come with their
    /// samples again for a while (`Sender::samples_wanted`).
    missed: Mutex<Option<Instant>>,
    /// The GPU has encoded a picture (and the log said so): it counts as encoding from
    /// then, not from when it was made.
    said: std::sync::atomic::AtomicBool,
    /// Picture sizes the encoder was warmed for (see `GpuShq::warm_size`).
    warmed: Mutex<Vec<(usize, usize, Fourcc)>>,
    /// The pass that rounds 16-bit pictures to 8 bits (by its device's key), and the last
    /// frames' pictures so rounded: once however many take them (`GpuShq::eight`).
    narrow: Mutex<Option<(Option<u64>, Arc<crate::gpu::PlaneNarrow>)>>,
    eight: PerFrame<(), Option<crate::gpu::GpuPicture>, 4>,
}

/// The SpeedHQ encoder on a device, by the device's key.
#[cfg(feature = "gpu")]
type EncoderThere = (
    Option<u64>,
    Result<crate::shq::gpu_encode::GpuShqEncoder, ()>,
);

/// The application's GPU, when it gave it, and since when it is that one: what was made on one
/// can't be used on another.
#[cfg(feature = "gpu")]
#[derive(Default)]
struct TheirGpu {
    hand: Option<crate::gpu::GpuHandIn>,
    since: Option<Instant>,
}

/// What an output let go of with the application's GPU: its GPU ring and the picture ring that
/// went with it, and the pictures still being copied into the first.
#[cfg(feature = "gpu")]
struct LeftGpu {
    _rings: Option<OldRings>,
    copies: VecDeque<GpuCopy>,
}

/// The GPU ring and the picture ring that were there before.
#[cfg(feature = "gpu")]
type OldRings = (
    Option<Arc<crate::gpu::GpuRing>>,
    Option<Arc<crate::machine::Ring>>,
);

/// A frame as sent (a weak reference and its address, which rule out a reused address)
/// and its number.
type Numbered = (std::sync::Weak<MediaFrame>, usize, u64);

/// The rings of `MachineRings` and what was put in them.
#[derive(Default)]
struct MachineRing {
    /// The control page (the heads and the doorbell), kept while the rings change.
    control: Option<Arc<crate::machine::Control>>,
    pic: Option<Arc<crate::machine::Ring>>,
    sound: Option<Arc<crate::machine::Ring>>,
    /// Changes when a ring is replaced (receivers reopen); no two sets of rings of this
    /// program share one ([`next_generation`]).
    generation: u64,
    /// The generation `sound` came with: a receiver that took that one or a later one has it.
    sound_since: u64,
    pic_seq: u64,
    sound_seq: u64,
    /// The last blocks of sound, in a row, that were too short for the ring to hold
    /// [`SOUND_HELD`](crate::machine::SOUND_HELD) of them.
    sound_short: usize,
    /// The pictures last put in (their numbers as sent, and their place in the ring), so one
    /// several receivers take is written once, and none older than the newest. (A block of
    /// sound is put in once by the thread that sends it.)
    pictures_written: VecDeque<(u64, u64)>,
    /// Receivers that may use the rings (offered and not refused): when the last one goes,
    /// so do the rings (their memory).
    users: usize,
    /// Those of them that want pictures above 8 bits: with none, the 16-bit planes are left
    /// out of the rings.
    precise_users: usize,
    /// The last few pictures put in with their 16-bit planes (their place in the ring).
    precise_written: VecDeque<u64>,
    /// Receivers reading the rings now: those taking the pictures' samples, and those
    /// taking them on the GPU (§E.27). With none of the first, the samples are left out.
    cpu_takers: usize,
    gpu_takers: usize,
    /// Those of the second that take 16-bit slots there: a slot has 16 bits only while
    /// they all do (one that doesn't would misread it).
    gpu_takers_sixteen: usize,
    /// The GPU ring (§E.27), its last number, the pictures put in it, the last of them
    /// with 16 bits a sample (its number as sent), and whether this GPU can't share (not
    /// tried again).
    #[cfg(feature = "gpu")]
    gpu: Option<Arc<crate::gpu::GpuRing>>,
    #[cfg(feature = "gpu")]
    gpu_seq: u64,
    #[cfg(feature = "gpu")]
    gpu_written: VecDeque<InGpuRing>,
    #[cfg(feature = "gpu")]
    gpu_sixteen: u64,
    #[cfg(feature = "gpu")]
    gpu_failed: bool,
    /// Another number whenever a GPU ring goes, or the application's GPU: what was begun for
    /// the one before isn't kept for the next.
    #[cfg(feature = "gpu")]
    gpu_turn: u64,
    /// Pictures handed to the GPU for its ring and not stamped yet, oldest first
    /// (`MachineRings::settle`).
    #[cfg(feature = "gpu")]
    gpu_pending: VecDeque<GpuCopy>,
    /// Pictures put in the picture ring before their copy on the GPU was done (their
    /// numbers as sent, their place in the ring): the receivers are told once it is.
    unrung: VecDeque<(u64, u64)>,
    /// The last picture the receivers were told of.
    rung: u64,
}

/// A picture put in the GPU ring (§E.27).
#[cfg(feature = "gpu")]
#[derive(Clone, Copy, PartialEq, Debug)]
struct InGpuRing {
    /// Its number as sent.
    number: u64,
    /// Its slot, and its number in that ring.
    slot: u32,
    gseq: u64,
    /// What its samples are kept in there.
    depth: crate::picture::Depth,
    /// It came with more than 8 bits (rounded in the slot, or not).
    deep: bool,
}

/// A picture on its way into the GPU ring (§E.27).
#[cfg(feature = "gpu")]
struct GpuCopy {
    /// What it is there as.
    at: InGpuRing,
    /// The page its slot's stamp is on.
    control: Arc<crate::machine::Control>,
    /// The copy, on the GPU.
    work: crate::gpu::GpuWork,
    /// The ring, kept until the copy is done (`None` in a test).
    ring: Option<Arc<crate::gpu::GpuRing>>,
}

/// A receiver on this machine that may use the output's rings (§E.26), for as long as it
/// is held (dropped when it refuses them or goes): the rings go with the last.
struct RingUse<R: std::ops::Deref<Target = MachineRings>> {
    machine: R,
    /// It wants pictures above 8 bits.
    precise: bool,
}

/// A receiver reading the rings, counted as taking the samples or the GPU's pictures
/// (§E.27), for as long as it is held.
struct Take<R: std::ops::Deref<Target = MachineRings>> {
    machine: R,
    /// It takes the GPU's, with at most this a sample; `None`: the samples.
    gpu: Option<crate::picture::Depth>,
}

/// Where a frame's picture or sound is in the rings, for one receiver's thread.
#[derive(Clone, Copy, PartialEq, Debug)]
enum InRing {
    /// Written (now or by another receiver's thread) as this item.
    At(u64),
    /// Older than what is already there: those reading the rings had it, or are past it.
    Stale,
    /// Not in the rings (too large, no shared memory): over the connection.
    No,
}

/// How a receiver takes a frame's sound: float (`audio-f32/1`), sent plain (unscrambled),
/// the channels it asked for, with the block's account (`audio-account/1`).
type AudioKey = (bool, bool, Option<Vec<u16>>, bool);

/// Values made from a frame once per key however many receivers ask (its sound as a
/// receiver takes it, its picture scaled to a size), for the last `CAP` frames and keys.
/// A frame is known by its address and a weak reference to it, which rules out an
/// address reused by a newer frame.
struct PerFrame<K, V, const CAP: usize> {
    entries: Mutex<VecDeque<PerFrameEntry<K, V>>>,
}

/// Pictures scaled to a size, by frame and size (`ScaledPictures::planes_for`).
type Scaled = PerFrame<(usize, usize), Arc<Vec<Plane>>, 16>;

/// One frame and key, and its value once made.
struct PerFrameEntry<K, V> {
    frame: std::sync::Weak<MediaFrame>,
    addr: usize,
    key: K,
    value: Arc<std::sync::OnceLock<V>>,
}

impl<K, V, const CAP: usize> Default for PerFrame<K, V, CAP> {
    fn default() -> Self {
        PerFrame {
            entries: Mutex::new(VecDeque::new()),
        }
    }
}

/// A gateway's view of the frames a sender sends (R.12).
pub type FrameTap = Arc<dyn Fn(&Arc<MediaFrame>) + Send + Sync>;

/// What one shared encoder makes: a codec at a receiver's size and picture rate
/// (§E.18.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EncKey {
    codec: crate::codec::Codec,
    size: Option<(u32, u32)>,
    low: bool,
    /// One picture in this many (`x_idn_every`, §E.16.2): the others are dropped before
    /// the encoder, which runs at that lower rate (a proper stream, every picture in it
    /// a reference the next may use). `None`: every picture.
    every: Option<u32>,
    /// For receivers that take compressed video only (§E.18.1): the hardware's encoder,
    /// else (none for the codec, or it failed) the CPU's. Others never join these.
    only: bool,
    /// What the encoder is given: 16 bits a sample, for 10-bit video, only for receivers that
    /// decode it ([`EncKey::depth_for`]).
    depth: crate::picture::Depth,
}

/// Width, height and frame rate an encoder was opened for.
type EncShape = (usize, usize, (u32, u32));

/// One shared encoder: its input, the receivers it feeds, and keyframe requests.
struct EncSlot {
    key: EncKey,
    input: Arc<FrameQueue>,
    subscribers: Mutex<Vec<Arc<FrameQueue>>>,
    keyframe: AtomicBool,
    /// Passing pictures that came compressed straight through, not encoding: its
    /// receivers need no decoded pictures ([`Sender::needs_pictures`]).
    passing: AtomicBool,
    /// How it gets on with pictures on the GPU.
    #[cfg(feature = "gpu")]
    gpu: GpuUse,
}

/// Whether one shared encoder takes its pictures from the application's GPU (§E.27). Its
/// own, not the output's: one on the CPU, or one the GPU fails for, asks for samples while
/// the others go on without.
#[cfg(feature = "gpu")]
#[derive(Default)]
struct GpuUse {
    /// It took its last picture from there (its receivers need no samples).
    took: AtomicBool,
    /// When it last couldn't.
    missed: Mutex<Option<Instant>>,
}

/// An output's hardware encoders (`codec/1`, §E.18.3): one per [`EncKey`] in use, each
/// on its own thread, fed every picture, sending HX frames to its receivers' queues.
struct CodecHub {
    out: crate::codec::CodecOutput,
    /// The codecs the encoder has, in the order offered.
    offered: Vec<crate::codec::Codec>,
    /// The codecs encoded on the CPU, for receivers that take compressed video only.
    cpu: Vec<crate::codec::Codec>,
    slots: Mutex<Vec<Arc<EncSlot>>>,
    /// Pictures that came already compressed (the latest few).
    coded: Mutex<hub::CodedPictures>,
    /// Pictures in a row that came without a compressed form.
    plain: std::sync::atomic::AtomicUsize,
    /// Whether the source's pictures have more than 8 bits.
    deep: hub::Deep,
    /// The output's scaled pictures (`ScaledPictures::planes_for`): an encoder and a SpeedHQ
    /// receiver that want the same smaller size share one.
    scaled: Arc<Scaled>,
    /// Access units sent as they came, and encoded here.
    passed: std::sync::atomic::AtomicU64,
    encoded: std::sync::atomic::AtomicU64,
    /// The application's GPU ([`Sender::use_gpu`]): pictures there are encoded from
    /// there where the encoder takes them (`VideoEncoder::encode_gpu`, §E.27).
    #[cfg(feature = "gpu")]
    gpu: Mutex<TheirGpu>,
}

/// One cached payload, set once its encode finishes.
type Encoded = Arc<std::sync::OnceLock<Arc<Vec<u8>>>>;

/// Where a routing source (§1.8) sends its receivers: the target's full name and
/// address, with a count of changes that its sessions wait on.
#[derive(Debug, Default)]
pub struct Route {
    now: Mutex<(Option<(String, SocketAddr)>, u64)>,
    changed: Condvar,
}

/// What an output's multicast offers receivers (§6.4, §E.17.1).
struct McOffer {
    /// The `ndi_multicast_v2` announcement (with `x_idn_mc="1"` when encrypted).
    xml: String,
    mode: crate::mcast::Mode,
    /// The group key state, when encrypted.
    group: Option<Arc<crate::mcast::Group>>,
    /// What the stream has put on the wire, which its receivers are credited with.
    sent: Arc<McSent>,
    /// The SpeedHQ quality the stream's pictures are encoded at (the output's, fixed for
    /// the stream's life): what a receiver on it gets, whatever its own `q` says.
    quality: u8,
}

/// What the multicast stream has put on the wire since it started (§6.4), by stream: the
/// full picture, the proxy, the sound (as `start_multicast` numbers them). Nothing is made
/// for a receiver on the stream: each is credited from these with what went out while it
/// was on it (`group_share`).
#[derive(Default)]
struct McSent([McStreamSent; 3]);

/// One multicast stream's messages, the frames that had any, and their bytes, as sent.
#[derive(Default)]
struct McStreamSent {
    messages: std::sync::atomic::AtomicU64,
    frames: std::sync::atomic::AtomicU64,
    bytes: std::sync::atomic::AtomicU64,
}

/// A session that arrived over the IDN link (§E.11).
struct LinkSession {
    conn: crate::link::LinkConn,
    mode: crate::link::Mode,
    peer_fingerprint: String,
    peer_cert: Vec<u8>,
    keys: Arc<crate::link::KeyMemory>,
}

/// A receiver's `regions/1` state (§E.15.3): the picture it was last sent, which is the
/// one it shows.
#[derive(Default)]
struct Regions {
    sent: Option<RegionRef>,
    /// The picture of the frame being sent, which becomes `sent` once it is.
    pending: Option<RegionRef>,
    last_whole: Option<Instant>,
    /// The receiver asked for a whole frame (`<x_idn_refresh/>`, §E.15.4).
    refresh: Arc<AtomicBool>,
}

struct RegionRef {
    planes: Arc<Vec<Plane>>,
    content_id: Option<u64>,
    fourcc: Fourcc,
    size: (usize, usize),
    new_format: bool,
    whole: bool,
}

/// A receiver's size limit (`adapt/1`, §E.16.2); `None` = the full picture.
type SizeRequest = Option<(u32, u32)>;

/// A receiver's picture rate asked for later (`<x_idn_every/>`, §E.16.2); `None` = every
/// picture.
type EveryRequest = Option<u32>;

/// The picture rates a receiver may ask for: one picture in 2 to 600 (`x_idn_every`).
const EVERY_RANGE: std::ops::RangeInclusive<u32> = 2..=600;

/// The share of a second's messages, in %, that may be lost on the way to a receiver before
/// quality (`adapt/1`) and file transfers react ([`SenderConfig::loss_pct`]).
pub const LOSS_PCT: f64 = 0.5;

/// `adapt/1` (§E.16.1): quality down 4 steps on trouble (skipped or abandoned frames, at
/// the receiver a second with too many losses, HX pictures held back or late frames), up 1
/// step after 3 clean seconds; never below the floor nor above the output's quality.
struct Adapt {
    q: f64,
    max: f64,
    floor: f64,
    checked: Instant,
    clean_since: Instant,
    seen: (u64, u64, u64), // skipped, lost (seconds with too many, pictures held), v_late
}

/// Per-receiver quality control: moves Q so that video message sizes approach a target.
struct RateControl {
    q: f64,
    max: f64,
}

/// What a connected receiver asked for (§1.5).
#[derive(Debug, Clone, Default)]
struct Wants {
    video: bool,
    audio: bool,
    /// Sound in packets of at least this many ms (`x_idn_audio_ms`, §E.6: a receiver on
    /// Wi-Fi or through a tunnel).
    audio_ms: Option<u32>,
    new_format: bool,
    /// Receiver allows short DC (`shq_short_dc` with `shq_skip_block`, §3.1.1).
    short_dc: bool,
    low: bool,
    quic: Option<(u16, u32, u32)>,
    udp: Option<((u16, u32), (u16, u32))>,
    tcp: Option<(u16, u16)>,
    multicast: bool,
    /// The receiver asked for lossless float audio (audio-f32/1, §E.6).
    audio_f32: bool,
    /// The receiver takes a block's account (`audio-account/1`): both ends listed it.
    account: bool,
    /// The receiver takes the short form of UDP's packets (`udp-short/1`, §E.33): both ends
    /// listed it.
    udp_short: bool,
    /// The receiver's secure QUIC offer (secure/1, §E.8.4); sent only inside TLS.
    squic: Option<crate::squic::Offer>,
    /// The receiver asked for one stream per video frame (`frames/1`, §E.13.1).
    frames: bool,
    /// The largest picture the receiver wants (`adapt/1`, §E.16.2).
    size: Option<(u32, u32)>,
    /// One picture in this many is enough for the receiver (`adapt/1`, §E.16.2: a
    /// preview): the others aren't made for it at all.
    every: Option<u32>,
    /// The receiver wants pictures above 8 bits (`x_idn_precise`, §E.7): on this machine,
    /// the 16-bit planes through the rings.
    precise: bool,
    /// The receiver takes changed regions (`regions/1`, §E.15.1).
    regions: bool,
    /// The receiver takes encrypted multicast (`mcast/1`, §E.17.2).
    mc_encrypted: bool,
    /// The receiver decodes AAC (§E.19.2); it gets it while it gets compressed video.
    aac: bool,
    /// The source channels the receiver wants, in its order (`channels/1`, §E.21).
    channels: Option<Vec<u16>>,
    /// The codecs the receiver decodes, preferred first, and whether it prefers or only
    /// allows them (`codec/1`, §E.18.2).
    codecs: Vec<crate::codec::Codec>,
    codec_use: Option<String>,
    /// [`Depth::Sixteen`](crate::picture::Depth::Sixteen): it decodes 10-bit video in the
    /// HEVC and AV1 among them (`x_idn_codec_bits`).
    codec_depth: crate::picture::Depth,
    /// Frames unscrambled: the multicast stream (§6.4.2).
    plain: bool,
}

/// The path a receiver's pictures take. (Its sound takes the other half of it, [`SoundWay`],
/// on a thread of its own.)
enum Path {
    /// On the control connection (§1.6).
    Inline,
    /// secure/1 media over QUIC with real TLS (§E.8.4).
    Squic(Arc<crate::squic::SquicSender>),
    /// The IDN link's media streams (§E.11.5).
    Link(Arc<crate::link::LinkMedia>),
    /// QUIC (chapter 2): each picture's messages to the QUIC driver thread.
    Quic {
        tx: QuicQueue,
        failed: Arc<Mutex<Option<String>>>,
        stop: Arc<AtomicBool>,
        /// The driver skipped a picture later ones were based on: the next must be whole
        /// (changed regions, §E.15.3).
        broken: Arc<AtomicBool>,
    },
    Udp {
        sock: UdpSocket,
        video: (SocketAddr, u32),
        /// How its messages are cut.
        form: udp::Form,
    },
    /// Multi-TCP (§6.2): the pictures' two connections and the chunk sequence.
    Tcp { video: ([TcpStream; 2], u32) },
    /// The shared multicast stream carries the media (§6.4).
    Multicast,
}

/// Per-frame metadata travels in the video extension header, which receivers limit to
/// 4096 bytes (§2.4; ours treat more as a broken stream): larger metadata is left off
/// that frame, and logged once. Send long data with `send_metadata` instead.
const MAX_FRAME_METADATA: usize = 4096 - 56 - 64;

/// What a sender knows about one connected receiver.
#[derive(Default)]
pub struct ClientShared {
    /// The receiver's full name (`ndi_identify`).
    pub name: Mutex<String>,
    /// Extensions active with this receiver (§E.2).
    pub ext: Mutex<crate::ext::Active>,
    /// Frames skipped because this receiver was behind (§E.5 `v_skipped`).
    pub skipped: std::sync::atomic::AtomicU64,
    /// Of those, the ones while it took its pictures from this machine's shared memory.
    skipped_memory: std::sync::atomic::AtomicU64,
    /// Of those, the ones while it took them on the GPU.
    skipped_gpu: std::sync::atomic::AtomicU64,
    /// The quality its pictures are encoded at now (rate control, `adapt/1`): its own,
    /// also while it is on the multicast stream (which doesn't follow it; see
    /// [`group_quality`](Self::group_quality)).
    pub quality: std::sync::atomic::AtomicU8,
    /// While it takes the multicast stream (§6.4): the quality the stream's pictures are
    /// encoded at, which is what it gets; 0 while it isn't on the stream.
    pub group_quality: std::sync::atomic::AtomicU8,
    /// Blocks of sound this receiver didn't get: dropped because it was far behind, or as
    /// its path changed.
    pub audio_dropped: std::sync::atomic::AtomicU64,
    /// The receiver's latest `x_idn_stats` report (§E.5).
    pub report: Mutex<Option<crate::ext::ReceiverReport>>,
    /// Its reports (one a second) that said too many pictures were lost on the way
    /// ([`SenderConfig::loss_pct`]).
    lossy: std::sync::atomic::AtomicU64,
    /// The session with this receiver is encrypted (secure/1).
    pub encrypted: AtomicBool,
    /// The receiver's latest tally: (on program, on preview).
    pub tally: Mutex<(bool, bool)>,
    /// Receivers' requests to identify this source (`identify/1`, §E.29), with their
    /// names, until the application takes them: shared by the sender's receivers.
    identify_in: IdentifyQueue,
    /// It opened this output's rings and takes its pictures and sound from there (§E.26): the
    /// generation it said yes to; 0: none. (No lock: the sound's thread reads it.)
    machine_ok: std::sync::atomic::AtomicU64,
    /// It said it can't take the ring (another account outside the trusted group): the
    /// connection, as from afar.
    machine_refused: AtomicBool,
    /// It takes the pictures from the GPU ring (`gpu/1`, §E.27).
    machine_gpu: AtomicBool,
    /// There, it takes 16 bits a sample too (`gpu_bits`).
    machine_gpu_sixteen: AtomicBool,
    /// The same for the rings of the smaller size it asked for (§E.26): the generation it
    /// said yes to, that it takes their pictures from the GPU, and that it can't take them.
    small_ok: Mutex<Option<String>>,
    small_gpu: AtomicBool,
    small_refused: AtomicBool,
    /// How it gets the smaller pictures it asked for (a [`SmallWay`]); set by its thread.
    small_way: std::sync::atomic::AtomicU8,
    /// Its SpeedHQ can be encoded on the application's GPU, from pictures only there
    /// (the whole picture, the new format, no changed regions: §E.27); set by its thread.
    gpu_shq: AtomicBool,
    /// Its last picture went through this machine's picture ring (§E.26); set by its
    /// thread.
    ring_pictures: AtomicBool,
    /// The sender's receivers' combined tally, echoed to all of them.
    tally_hub: Arc<TallyHub>,
    /// The sender's totals, shared by all its receivers.
    totals: Arc<SendTotals>,
    /// The sender's colour description, shared by all its receivers.
    color: Arc<Mutex<crate::ext::ColorInfo>>,
    writer: Mutex<Option<Arc<Mutex<TcpStream>>>>,
    /// Its link (§E.11), when it came over one: closed with `GOING_AWAY` on departure.
    link: Mutex<Option<crate::link::LinkConn>>,
    /// The receiver turned metadata off (`ndi_enabled_streams text="false"`, §1.5).
    no_text: AtomicBool,
    /// The receiver's video comes from a shared encoder (§E.18.3), not from each picture.
    coded: AtomicBool,
    /// It wants video, and the shared encoder its video comes from (if any).
    video: AtomicBool,
    slot: Mutex<Option<Arc<EncSlot>>>,
    /// The receiver asked for streams (`ndi_enabled_streams`): a receiver, not a probe or a
    /// connection still negotiating.
    active: AtomicBool,
    /// Its `ndi_version` named no IDN extensions: an NDI receiver, which gets NDI|HX when
    /// the output sends it that (§E.18.8).
    plain_ndi: AtomicBool,
    /// Its `ndi_version` declared an SDK of 4.2 or later: it takes HEVC (§7.1.3).
    hevc_ok: AtomicBool,
    /// It takes 4:2:0 pictures as they are (`x_idn_420="1"` in `ndi_enabled_streams`,
    /// §E.16.4): a 4:2:0 source need not make 4:2:2 for it.
    takes_420: AtomicBool,
    /// It asked for pictures (`ndi_enabled_streams`), known before its first frame: for
    /// [`Sender::receivers_needing_422`] and [`Sender::pictures_taken`] only. (`video` is
    /// set with its first frame, and set sooner it starved a same-machine receiver's ring
    /// of samples.)
    asked_video: AtomicBool,
    /// Its `ndi_version` named `roads/1`: it can take this output over two networks at once.
    takes_roads: AtomicBool,
    /// The word its sessions have in common when it does (`x_idn_road`); empty: none.
    road: Mutex<String>,
}

#[derive(Clone)]
struct ClientSlot {
    tx: Arc<FrameQueue>,
    shared: Arc<ClientShared>,
}

/// One receiver's pictures waiting to be encoded and sent (never sound, which has a thread
/// and a queue of its own, [`SoundOut`]). The newest wins: with [`FrameQueue::VIDEO`]
/// pictures already waiting, the oldest one is dropped, so a receiver that is behind gets
/// current pictures at a lower rate instead of old ones late. A slow receiver or an
/// overloaded machine used to build a backlog of 16 frames, over a second of delay. NDI|HX
/// pictures aren't dropped one by one (a gap breaks the picture until the next keyframe):
/// when [`FrameQueue::MAX`] are waiting, all the queued ones go and the queue takes HX again
/// from the next keyframe.
#[derive(Default)]
struct FrameQueue {
    /// (frames, closed, waiting for an HX keyframe)
    q: Mutex<(VecDeque<Arc<MediaFrame>>, bool, bool)>,
    ready: Condvar,
    /// The receiver's thread is wanted for something else than a frame
    /// ([`FrameQueue::poke`]).
    poked: AtomicBool,
}

/// The receiving end of a [`FrameQueue`]: marks it closed when the receiver's thread ends.
struct FrameRx(Arc<FrameQueue>);

/// A running sender: listens for receivers and fans frames out to them.
pub struct Sender {
    port: u16,
    /// Its listener's thread, joined when it is dropped: the listener let go at once, so
    /// a sender started again on the same fixed port can bind it.
    accepting: Mutex<Option<std::thread::JoinHandle<()>>>,
    totals: Arc<SendTotals>,
    /// The pictures' queue for the multicast stream (it drops old ones like a receiver's).
    multicast: Option<Arc<FrameQueue>>,
    /// The sound of every receiver, and of the multicast stream: a queue and a thread of its
    /// own.
    sound: Arc<SoundOut>,
    /// The receivers on the multicast stream now: (full pictures, the proxy).
    mc_demand: Arc<BoostMutex<(usize, usize)>>,
    /// The encrypted multicast group, if any (§E.17).
    mc_group: Option<Arc<crate::mcast::Group>>,
    /// The hardware encoders, if any (§E.18.3).
    codec_hub: Option<Arc<CodecHub>>,
    /// What the output makes once for all its receivers (payloads, scaled pictures, sound,
    /// this machine's rings, the GPU's encoder), shared with their sessions.
    cache: Arc<EncodeCache>,
    /// Gateways watching what this sender sends (R.12), by id.
    taps: Mutex<Vec<(u64, FrameTap)>>,
    /// Taps that say when they want pictures ([`tap_while`](Self::tap_while)): the
    /// others always do.
    tap_wanted: Mutex<std::collections::HashMap<u64, Arc<dyn Fn() -> bool + Send + Sync>>>,
    /// Taps that take pictures but not 4:2:0 ones (this process's inputs with
    /// `accept_420` off, §E.16.4): [`Self::receivers_needing_422`] counts them.
    taps_422: Mutex<std::collections::HashSet<u64>>,
    /// Taps that take a picture whose samples are still to be read where they are
    /// ([`tap_reads_later`](Self::tap_reads_later): this process's inputs).
    taps_later: Mutex<std::collections::HashSet<u64>>,
    /// Buffers of pictures copied for taps on the GPU ([`gpu_copy`](Self::gpu_copy)).
    #[cfg(feature = "gpu")]
    gpu_copies: crate::gpu::BufferPool,
    /// The taps that take pictures on the GPU (this process's inputs given a GPU, §E.27).
    #[cfg(feature = "gpu")]
    gpu_taps: Mutex<std::collections::HashSet<u64>>,
    /// What last needed the pictures ([`Sender::needs_pictures`]), logged on change.
    needs_why: Mutex<Option<String>>,
    clients: Arc<Mutex<Vec<ClientSlot>>>,
    stop: Arc<AtomicBool>,
    /// The byes are being sent (§E.4): set before `stop`.
    departing: Arc<AtomicBool>,
    /// `ndi_color_info` for every video frame, if the source is not BT.709 SDR (§E.7).
    color_info: Mutex<Option<String>>,
    /// The colour description receivers are told as they connect, and when its bits change
    /// (`x_idn_color`, §E.7).
    color: Arc<Mutex<crate::ext::ColorInfo>>,
    /// Metadata messages received from receivers (kind 3), with the receiver's name and
    /// how its session was authenticated (a device of our site, `secure/2`; a linked
    /// computer, `pair/1`); the latest [`Sender::METADATA_KEPT`] until taken.
    pub metadata: Arc<Mutex<Vec<(String, String, Trust)>>>,
    /// Receivers' requests to identify this source (§E.29), until taken.
    identify_in: IdentifyQueue,
    /// Queue to the thread that sends requests to identify receivers (§E.29), started on
    /// first use.
    identify_out: std::sync::OnceLock<IdentifyOut>,
    /// Queue to the thread that sends application metadata, started on first use.
    metadata_out: std::sync::OnceLock<SyncSender<String>>,
    /// Departure notices on SIGINT/SIGTERM, when `shutdown::install` is in effect.
    _on_signal: crate::shutdown::Registration,
    /// The IDN link endpoint, while listening.
    link: Option<crate::link::LinkServer>,
    /// The name and the encryption it goes on with, once given ([`Sender::set_site`]).
    site: start::LaterSite,
}

/// The source's combined tally and its echo. NDI's `ndi_tally_echo` is the OR of every
/// receiver's tally, sent to every connected receiver when it changes, a receiver that
/// sets none included, and to one that connects while something is on (§1.4, measured
/// against the NDI 6.3 SDK; not an echo of its own for each receiver).
#[derive(Default)]
pub struct TallyHub {
    members: Mutex<Vec<std::sync::Weak<ClientShared>>>,
    /// The combined tally last echoed, and its change's number.
    sent: Mutex<((bool, bool), u64)>,
    /// The number of the change last written: the echo threads write in order, a
    /// change overtaken by a newer one is not written (two quick changes could otherwise
    /// arrive the wrong way round and leave every receiver on the older state).
    written: Mutex<u64>,
    /// An echo thread is writing: one at a time, taking the latest change each round (a
    /// thread per change, each waiting on the last, piled up behind a receiver that
    /// doesn't read).
    echoing: std::sync::atomic::AtomicBool,
}

/// Receiver sessions at once, in all and from one address; more are refused.
pub(crate) const MAX_SESSIONS: usize = 64;
const MAX_SESSIONS_PER_ADDRESS: usize = 16;
/// Of them, sessions without credentials on an output that has some to ask for: a quarter of
/// the places stays for the site's own receivers.
const MAX_UNPROVEN: usize = MAX_SESSIONS / 4 * 3;

/// How long a new receiver may take to send its first message.
const FIRST_MESSAGE: Duration = Duration::from_secs(10);

/// How long UDP sends may keep failing before the session ends.
const UDP_FAILING: Duration = Duration::from_secs(2);

/// Limits for what receivers send on the control connection: text only (control and
/// metadata), never media, so far below the media limits. A larger frame ends the
/// session. Up to 1 MB of XML, like [`crate::api::Output::send_metadata`] allows.
const CONTROL_LIMITS: Limits = Limits {
    max_hdr_len: 64,
    max_data_len: (1 << 20) + 1,
};

/// Receivers' identify requests kept until the application takes them (§E.29), one per
/// receiver (its newest), at most this many: the oldest are dropped.
const IDENTIFY_KEPT: usize = 16;

/// Receivers' identify requests (§E.29): (the receiver's session, its name, the request),
/// one per session, the session keyed by its [`ClientShared`]'s address (a renamed
/// receiver is still the same session).
type IdentifyQueue = Arc<Mutex<VecDeque<(usize, String, crate::ext::Identify)>>>;

/// Requests to identify receivers waiting for the thread that writes them: the
/// receivers' writers and the message.
type IdentifyOut = SyncSender<(Vec<Arc<Mutex<TcpStream>>>, String)>;

/// One picture's messages for the QUIC driver, and whether it is an HX keyframe (`None`:
/// not HX), and under changed regions whether it is a whole picture (`false`: an update
/// against the one before, §E.15.3; `None`: no regions).
struct QuicFrame {
    msgs: Vec<Vec<u8>>,
    hx_key: Option<bool>,
    regions_whole: Option<bool>,
}

/// The pictures on their way to a receiver's QUIC driver, bounded by their number. (The sound
/// goes to its stream straight from the thread that sends it.)
struct QuicQueue {
    tx: std::sync::mpsc::Sender<QuicFrame>,
    /// Pictures the driver hasn't taken yet.
    waiting: Arc<std::sync::atomic::AtomicUsize>,
}

#[cfg(test)]
mod tests;
