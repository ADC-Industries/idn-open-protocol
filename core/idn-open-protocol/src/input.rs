//! Receiving: open a source by name or address and read events.
//!
//! [`Input::open`] connects in the background and delivers [`InputEvent`]s:
//!
//! - decoded pictures ([`InputEvent::Video`]), for SpeedHQ sources (NDI's normal
//!   format);
//! - H.264/HEVC access units for your own decoder ([`InputEvent::Compressed`]), for
//!   NDI|HX sources such as PTZ cameras;
//! - audio, metadata, and connection state.
//!
//! It reconnects by itself when the source restarts or the network blips.
//!
//! Frames are delivered as they arrive. Each carries the sender's timestamp and its
//! local arrival time. A renderer that takes the latest frame of each input at its own
//! output rate needs nothing more to keep several sources in step.
//!
//! ```no_run
//! use idn_open_protocol::color::AlphaMode;
//! use idn_open_protocol::input::{Codec, ConnectionState, Input, InputConfig, InputEvent};
//! use std::time::Duration;
//!
//! # fn main() -> std::io::Result<()> {
//! let mut cfg = InputConfig::new("CAM-1 (Main)");
//! cfg.rgba = Some(AlphaMode::Premultiplied); // also give me RGBA for the renderer
//! let input = Input::open(cfg)?;
//! loop {
//!     match input.recv(Duration::from_millis(100)) {
//!         Some(InputEvent::Video(v)) => {
//!             let rgba = v.rgba.as_deref(); // width * height * 4 bytes
//!             let _ = (rgba, v.picture.width, v.picture.height);
//!         }
//!         Some(InputEvent::Compressed(c)) => {
//!             // Hand c.data (Annex B) to your H.264/HEVC decoder.
//!             let _ = (c.codec == Codec::H264, c.keyframe);
//!         }
//!         Some(InputEvent::State(ConnectionState::Lost(why))) => println!("lost: {why}"),
//!         _ => {}
//!     }
//! }
//! # }
//! ```

use crate::color::{AlphaMode, ColorConfig, planes_to_rgba_into};
use crate::control::{self, parse_element};
use crate::frame::{Frame, FrameError, Limits, kind, read_frame};
use crate::hx;
use crate::quic::server::{Event as QEvent, MediaKind, Server};
use crate::shq;
use crate::transport::CONTROL_USER_TIMEOUT;
use crate::transport::receiver::{self as trx, Endpoint, Sink};
use idn_common::sync::LockOk as _;
use idn_common::waiting::{Ages, Limit, make_room};
use idn_sound::time::Trip;
use std::collections::{BTreeMap, VecDeque};
use std::io::{self, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub use crate::media::{AudioHeader, VideoHeader};
pub use crate::shq::{Format, Fourcc, Picture, Plane, Plane16};

/// Connection progress, delivered as [`InputEvent::State`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionState {
    /// Looking up the source or connecting.
    Connecting,
    /// Connected to the source at this address.
    Connected(SocketAddr),
    /// The source is unreachable or went away, with the reason. With
    /// [`InputConfig::reconnect`], retries follow and `Connected` comes again.
    Lost(String),
    /// A routing source forwarded this input to another source.
    Routed {
        /// The name of the source now received.
        name: String,
        /// Its address.
        addr: SocketAddr,
    },
}

/// Video codec of compressed video: NDI|HX (H.264, HEVC) or IDN `codec/1` (also AV1).
pub use crate::codec::Codec;

mod worker;

mod announced;
mod connect;
mod intake;
mod known;
mod lanes;
mod messages;
mod monitor;
mod multicast;
mod rings;
mod session;
mod sound;
mod state;
mod streams;
mod video;

mod config;
mod events;
mod fallback;
mod handle;
mod plumbing;
mod reopen;
mod roads;
pub use config::{InputConfig, Transport};
pub use events::{
    AudioIn, CompressedAudio, CompressedVideo, InputEvent, InputStats, PictureFigures, RingFigures,
    VideoIn,
};
use fallback::Look;
pub use fallback::{FoundBy, MdnsFallback};
pub use handle::weave_fields;
use intake::Intake;
use lanes::Lanes;
pub(crate) use plumbing::conversion_config;
use plumbing::*;
pub use plumbing::{resolve, resolve_within};
pub use reopen::{Reopen, open_kept};
pub(crate) use roads::RoadTap;
pub use roads::{RoadCounts, RoadStats};
use session::Session;
use state::{Expected, Finding, Linking, Reporting, Router, SoundState, VideoState};

/// Why a new or reconnected HX input waits (§7.1.4, §7.2).
const HX_WAIT_NEW: &str = "new connection: the sender gives no video until its next keyframe";

/// Events waiting for the application. Media is bounded; state is never dropped.
struct Queue {
    q: Mutex<Waiting>,
    ready: Condvar,
    /// Pictures and compressed frames waiting, at most ([`InputConfig::queue`]).
    cap: usize,
    /// How long a decoded picture may wait ([`InputConfig::queue_wait`]).
    wait: Duration,
    /// Sound waiting, at most ([`InputConfig::sound_queue`]).
    sound_cap: Duration,
    /// [`InputConfig::keep_media`]: only decoded pictures are dropped, past `cap` of them.
    keep: bool,
    /// (`via` in them stays empty: it is made from [`Queue::via`].)
    stats: Mutex<InputStats>,
    /// Messages counted by kind and transport.
    via: Via,
    /// An H.264/HEVC frame was dropped here: the worker must wait for a keyframe.
    hx_broken: AtomicBool,
    /// Encrypted multicast datagrams and messages refused (§E.17).
    mc_rejected: Arc<AtomicUsize>,
    /// Media messages lost on the way (UDP, multicast), as the receiving threads count them.
    media_lost: Arc<trx::MediaLost>,
    /// RGBA buffers handed back with [`Input::recycle_rgba`], for the next pictures.
    spare_rgba: Mutex<Vec<Vec<u8>>>,
    /// The source's latest request that this input identify itself (§E.29), until taken,
    /// whether a session is up to ask the source back on, and whether that session's
    /// source took `identify/1`.
    identify: Mutex<IdentifyCell>,
    /// Whether the list the source is looked up in answers ([`Input::list_answers`]).
    list: Mutex<Option<Arc<crate::discovery::Answers>>>,
    /// The session's two roads, where its source sends over two networks at once
    /// ([`InputStats::roads`]).
    roads: Mutex<Option<Arc<roads::Merge>>>,
}

/// The events of a [`Queue`], with how much sound is among them: kept as they come and go
/// (counted anew at every block, a burst of small blocks cost more the longer it was).
#[derive(Default)]
struct Waiting {
    events: VecDeque<InputEvent>,
    sound: Duration,
    ages: PictureAges,
    /// Whoever waits for the next one is to look at something else ([`Input::wake`]): for
    /// each of [`Wanted`] its own, so that one thread doesn't take what is another's too.
    woken: [bool; 3],
}

/// Which events a call waits for.
#[derive(Debug, Clone, Copy)]
enum Wanted {
    /// [`Input::recv`].
    All,
    /// [`Input::recv_sound`].
    Sound,
    /// [`Input::recv_but_sound`].
    Rest,
}

impl Wanted {
    fn has(self, e: &InputEvent) -> bool {
        match self {
            Wanted::All => true,
            Wanted::Sound => e.sound_len().is_some(),
            Wanted::Rest => e.sound_len().is_none(),
        }
    }
}

/// How old the pictures are at each stage here ([`InputStats::pictures`]).
#[derive(Default)]
struct PictureAges {
    arrived: Ages,
    ready: Ages,
    taken: Ages,
}

impl PictureAges {
    /// `v` was decoded and handed over at `now`.
    fn came(&mut self, v: &VideoIn, now: Instant) {
        let here = now.saturating_duration_since(v.received);
        self.ready.note(now, here);
        if let Some(age) = v.age() {
            self.arrived.note(now, age.saturating_sub(here));
        }
    }

    /// The program took `v` at `now`.
    fn taken(&mut self, v: &VideoIn, now: Instant) {
        if let Some(age) = v.age() {
            self.taken.note(now, age);
        }
    }
}

impl Waiting {
    fn push_back(&mut self, e: InputEvent) {
        self.sound += e.sound_len().unwrap_or_default();
        self.events.push_back(e);
    }

    #[cfg(test)]
    fn pop_front(&mut self) -> Option<InputEvent> {
        self.remove(0)
    }

    /// The oldest event, for the program at `now`.
    fn take(&mut self, now: Instant) -> Option<InputEvent> {
        self.take_of(now, Wanted::All)
    }

    /// The oldest event of those `wanted`, for the program at `now`.
    fn take_of(&mut self, now: Instant, wanted: Wanted) -> Option<InputEvent> {
        let i = self.events.iter().position(|e| wanted.has(e))?;
        let e = self.remove(i)?;
        if let InputEvent::Video(v) = &e {
            self.ages.taken(v, now);
        }
        Some(e)
    }

    /// Whether who waits for `wanted` was woken: once for each [`Input::wake`].
    fn take_woken(&mut self, wanted: Wanted) -> bool {
        std::mem::take(&mut self.woken[wanted as usize])
    }

    fn remove(&mut self, i: usize) -> Option<InputEvent> {
        let e = self.events.remove(i)?;
        self.sound = self.sound.saturating_sub(e.sound_len().unwrap_or_default());
        Some(e)
    }

    /// Everything that waits, taken.
    #[cfg(test)]
    fn take_all(&mut self) -> VecDeque<InputEvent> {
        std::mem::take(self).events
    }
}

/// (To look at; changed only through the methods above.)
impl std::ops::Deref for Waiting {
    type Target = VecDeque<InputEvent>;
    fn deref(&self) -> &VecDeque<InputEvent> {
        &self.events
    }
}

/// Messages counted by kind and transport ([`InputStats::via`]) with nothing allocated for
/// one, and its lock held for a few comparisons only: the thread that takes the sound counts
/// each message here.
#[derive(Default)]
struct Via(Mutex<[Option<Counted>; Via::KINDS]>);

/// A kind, a transport, and the messages of them so far.
type Counted = (&'static str, &'static str, usize);

impl Via {
    /// More than the kinds and transports there are.
    const KINDS: usize = 32;

    fn add(&self, what: &'static str, via: &'static str) {
        for e in self.0.lock_ok().iter_mut() {
            match e {
                Some((w, v, n)) if *w == what && *v == via => {
                    *n += 1;
                    return;
                }
                Some(_) => {}
                None => {
                    *e = Some((what, via, 1));
                    return;
                }
            }
        }
    }

    /// The counts by `"video via quic"`.
    fn named(&self) -> BTreeMap<String, usize> {
        let counted = *self.0.lock_ok();
        counted
            .iter()
            .flatten()
            .map(|(what, via, n)| (format!("{what} via {via}"), *n))
            .collect()
    }
}

/// [`Queue::identify`].
#[derive(Default)]
struct IdentifyCell {
    asked: Option<crate::ext::Identify>,
    /// A session is up: set by the connection states, cleared too by the worker when it
    /// ends a session without one (the GPU gone).
    connected: bool,
    /// The current session's source took `identify/1`: set from its `ndi_version`,
    /// cleared at every state change (each new session sends its own).
    supported: bool,
}

/// RGBA buffers kept for reuse, at most.
const SPARE_RGBA: usize = 3;

/// Metadata, Error and Log events kept unread, at most, and at most this much text: older
/// ones are dropped ([`InputStats::events_dropped`]). State events are always kept.
const OTHER_KEPT: usize = 256;
const OTHER_BYTES_KEPT: usize = 4 << 20;

impl Queue {
    /// The counters now, those kept outside [`Queue::stats`] with them.
    fn stats_now(&self) -> InputStats {
        let mut st = self.stats.lock_ok().clone();
        st.via = self.via.named();
        st.mc_rejected = self.mc_rejected.load(Ordering::Relaxed);
        (st.video_lost, st.audio_lost) = self.media_lost.get();
        let now = Instant::now();
        let q = self.q.lock_ok();
        let mut ready = q.iter().filter_map(ready_at);
        let first = ready.next();
        st.pictures = PictureFigures {
            arrived: q.ages.arrived.told(now),
            ready: q.ages.ready.told(now),
            taken: q.ages.taken.told(now),
            waiting: usize::from(first.is_some()) + ready.count(),
            oldest: first.map_or(Duration::ZERO, |t| now.saturating_duration_since(t)),
        };
        drop(q);
        let roads = self.roads.lock_ok().clone();
        st.roads = roads.map(|r| r.stats()).unwrap_or_default();
        st
    }

    fn push(&self, mut e: InputEvent) {
        if let InputEvent::State(s) = &e {
            let mut i = self.identify.lock_ok();
            i.connected = matches!(
                s,
                ConnectionState::Connected(_) | ConnectionState::Routed { .. }
            );
            // A new session or none: its source's extensions come with its ndi_version, and
            // the last one's request is no longer this one's.
            i.supported = false;
            i.asked = None;
        }
        let mut q = self.q.lock_ok();
        if let Some(len) = e.text_len() {
            let (mut n, mut bytes) = q
                .iter()
                .filter_map(InputEvent::text_len)
                .fold((0, 0), |(n, b), l| (n + 1, b + l));
            while n > 0 && (n >= OTHER_KEPT || bytes + len > OTHER_BYTES_KEPT) {
                let Some(i) = q.iter().position(|x| x.text_len().is_some()) else {
                    break;
                };
                bytes -= q.remove(i).and_then(|x| x.text_len()).unwrap_or(0);
                n -= 1;
                self.stats.lock_ok().events_dropped += 1;
            }
        }
        // Kept for a file (`keep_media`): sound and compressed media are never dropped
        // (sound dropped here put two receivers' files of one stream up to 96 ms apart,
        // lab); only decoded pictures count, the oldest dropped past `cap` of them.
        // Live, sound is bounded by its time, apart from the pictures. (By the number of
        // events, 8 blocks of 32 samples were 5 ms: any burst lost its oldest blocks
        // before the program's own buffer saw them.)
        if !self.keep
            && let Some(len) = e.sound_len()
        {
            while q.sound + len > self.sound_cap
                && let Some(i) = q.iter().position(|x| x.sound_len().is_some())
            {
                q.remove(i);
                self.stats.lock_ok().dropped += 1;
            }
        }
        if let InputEvent::Video(v) = &mut e {
            let now = Instant::now();
            v.ready = now;
            q.ages.came(v, now);
            // Decoded pictures stand alone: those that waited too long go for it.
            if !self.keep {
                let limit = Limit {
                    wait: self.wait,
                    most: usize::MAX,
                };
                let went = make_room(&mut q.events, limit, now, ready_at, |_| None) as usize;
                if went > 0 {
                    let mut st = self.stats.lock_ok();
                    st.dropped += went;
                    st.video_dropped += went;
                }
            }
        }
        let counted: fn(&InputEvent) -> bool = if self.keep {
            |x| matches!(x, InputEvent::Video(_))
        } else {
            |x| matches!(x, InputEvent::Video(_) | InputEvent::Compressed(_))
        };
        if counted(&e)
            && q.iter().filter(|x| counted(x)).count() >= self.cap
            && let Some(i) = q.iter().position(counted)
        {
            let dropped = q.remove(i).unwrap();
            let mut n = 1;
            let video = matches!(dropped, InputEvent::Video(_) | InputEvent::Compressed(_));
            if matches!(dropped, InputEvent::Compressed(_)) {
                // The non-keyframes up to the next queued keyframe can't be decoded
                // without it: drop them too. Frames from a queued keyframe on are whole.
                let key = q
                    .iter()
                    .position(|x| matches!(x, InputEvent::Compressed(c) if c.keyframe));
                let cut = key.unwrap_or(q.len());
                let before = q.len();
                let mut i = 0;
                q.events.retain(|x| {
                    let keep = i >= cut || !matches!(x, InputEvent::Compressed(c) if !c.keyframe);
                    i += 1;
                    keep
                });
                n += before - q.len();
                // With no keyframe left, the frames still to come can't be decoded
                // either (nor the incoming one, unless it is a keyframe): the worker holds
                // back until one, so the decoder never sees a broken sequence. A queued
                // or incoming keyframe keeps the sequence whole, and holding back then
                // would discard good frames.
                if key.is_none() && !matches!(&e, InputEvent::Compressed(c) if c.keyframe) {
                    if matches!(e, InputEvent::Compressed(_)) {
                        n += 1;
                        e = InputEvent::Log(
                            "dropped an H.264/HEVC frame: waiting for a keyframe".into(),
                        );
                    }
                    self.hx_broken.store(true, Ordering::Relaxed);
                }
            }
            let mut st = self.stats.lock_ok();
            st.dropped += n;
            if video {
                st.video_dropped += n;
            }
        }
        q.push_back(e);
        // (All: one thread may wait for sound and another for the rest.)
        self.ready.notify_all();
    }
}

/// When a decoded picture was handed over; `None` for any other event.
fn ready_at(e: &InputEvent) -> Option<Instant> {
    match e {
        InputEvent::Video(v) => Some(v.ready),
        _ => None,
    }
}

/// The picture rates an input may ask for: one picture in 2 to 600 (`x_idn_every`,
/// §E.16.2).
pub(crate) const PICTURE_EVERY: std::ops::RangeInclusive<u32> = 2..=600;

pub(crate) enum Command {
    Tally(bool, bool),
    Metadata(String),
    LowBandwidth(bool),
    MaxSize(Option<(u32, u32)>),
    PictureEvery(Option<u32>),
    ParallelDecode(bool),
    Coefficients(bool),
    AudioChannels(Option<Vec<u16>>),
    SyncSound(Option<crate::sync::SyncSound>),
    /// Ask the source to identify itself (§E.29).
    Identify(crate::ext::Identify),
    /// The program sending the source has ended ([`Input::source_ended`]).
    SourceEnded,
    #[cfg(feature = "gpu")]
    GpuOff,
}

/// A source being received. Dropping it disconnects.
///
/// All methods are cheap and non-blocking, except [`recv`](Input::recv), which waits
/// up to its timeout.
pub struct Input {
    queue: Arc<Queue>,
    cmd: Sender<Command>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    /// Listed in the IDN Node's panel while it lives, when encryption comes from the Node.
    _node: Option<crate::node::Registration>,
}

// ---------------------------------------------------------------------------------------

enum Incoming {
    Tcp(u32, io::Result<Option<Frame>>),
    Quic(QEvent),
    /// A media message, with the session it came in under ([`Intake::media_epoch`]):
    /// those queued for a session that ended are dropped.
    Media(MediaKind, &'static str, Result<Frame, FrameError>, u64),
    /// A link connected in the background to the sender of a TCP session (§E.11.3).
    Upgrade(SocketAddr, Box<io::Result<crate::link::LinkClient>>),
    /// A second road to the source, connected in the background, for the session whose
    /// roads have this number ([`roads::Roads`]).
    Road(u64, Box<io::Result<roads::NewRoad>>),
    /// Result of a background name resolution, or why the source wasn't found.
    Resolved(Result<Found, String>),
    /// A picture decoded on the side is ready ([`Ahead`]).
    Decoded,
    /// A look for the routing source that left (§1.8): where it answers, if it does.
    RouterLook(Option<SocketAddr>),
    /// A picture (`false`) or block of sound (`true`) in the source's ring, by its number
    /// (§E.26), from the watcher of the rings taken `epoch`-th (a watcher of rings since
    /// let go may still pass on what it was woken for: ignored).
    Machine(u64, bool, u64),
    /// What the source's port said on TCP: the control connection it was asked for, and what
    /// the link had heard by then.
    AtPort(u32, u64, session::AtPort),
    /// The source as it is announced now, while it is silent or lost.
    Announced(announced::Announced),
}

/// The rings of a source on this machine (§E.26), and their watcher (stopped when this
/// goes).
struct MachineIn {
    /// The control page's name and the generation: the same from no other source, or
    /// this one restarted (generations count alike from 1).
    control: String,
    generation: String,
    epoch: u64,
    /// The picture ring imported as a GPU buffer, tried once; before `pic`, so
    /// it goes first (the ring's memory must outlive it).
    #[cfg(feature = "gpu")]
    host: Option<Option<wgpu::Buffer>>,
    pic: Option<crate::machine::Ring>,
    sound: Option<crate::machine::Ring>,
    /// Where pictures and sound left the connection (`x_idn_machine_from`): items before,
    /// or before it is told, came over the connection and are passed over here.
    from: (Option<u64>, Option<u64>),
    /// The newest numbers the watcher passed on.
    seen: (u64, u64),
    /// The rings' first sound, held until the connection's last block is in.
    held: Option<HeldSound>,
    /// A picture was gone from its slot: those that wait are passed over, up to the newest.
    behind: bool,
    /// When the copy of the picture being taken began.
    copying: Option<Instant>,
    stop: Arc<AtomicBool>,
    /// The source's GPU ring, imported (§E.27), with the control page its stamps are in.
    #[cfg(feature = "gpu")]
    gpu: Option<(crate::gpu::GpuSlots, crate::machine::Control)>,
}

/// Blocks of the sound ring held at the hand-over (§E.26): the source's last block on the
/// connection comes another way than the word that the sound moved, and may come after it.
/// (Handed over at once, the rings' first blocks were ahead of it.)
struct HeldSound {
    /// That last block's timecode.
    after: i64,
    /// Not held past this ([`RING_SOUND_WAIT`]): it may have been lost.
    until: Instant,
    /// The numbers of the blocks held, in order.
    blocks: Vec<u64>,
}

/// How long the rings' first sound waits for the connection's last block, at most: well
/// within what the ring holds (43 ms of the shortest usual blocks, in the smallest one).
const RING_SOUND_WAIT: Duration = Duration::from_millis(20);

/// How often a routing source that left is looked for again (§1.8).
const ROUTER_LOOK: Duration = Duration::from_secs(2);

/// A routing source that drops the connection again this soon after being followed
/// closes its connections itself: it isn't followed again.
const ROUTER_STEADY: Duration = Duration::from_secs(10);

/// How often a running TCP session may try to move to the link (§E.11.3).
const UPGRADE_INTERVAL: Duration = Duration::from_secs(30);

/// How often a link's silence is looked at.
const LINK_LOOK: Duration = Duration::from_millis(100);

/// How often a silent source is sent something on the link itself. More than once: what is
/// new leaves at once, where QUIC waits longer and longer before it sends the old again, so
/// a link that was cut for a moment is heard soon after.
const LINK_SAY: Duration = Duration::from_millis(500);

/// How long a source that lives has to acknowledge that, before its port is asked: three of
/// the link's round trips, held between these two.
const LINK_ANSWER: Duration = Duration::from_millis(300);
const LINK_ANSWER_MOST: Duration = Duration::from_secs(3);

/// How long after the start of a link session the source's port is asked once whether it
/// answers TCP at all: only then does a refusal say something later.
const LINK_PORT_CHECK: Duration = Duration::from_secs(1);

/// How often a silent source's port is asked.
const LINK_ASK: Duration = Duration::from_secs(1);

/// How long its port has to take the connection (a closed port takes about 2 s to be told on
/// Windows, which tries it three times).
const LINK_ASK_TIMEOUT: Duration = Duration::from_secs(3);

/// After a link attempt to an address failed while TCP to it worked, how long TCP is
/// used straight away (§E.11.3).
const LINK_FAILURE_MEMORY: Duration = Duration::from_secs(600);
/// A session that ends within this time without delivering media was refused: senders
/// hold a refused connection about 2 s before closing it (§E.8.5).
const REFUSAL_WINDOW: Duration = Duration::from_secs(3);

/// After a session's multicast groups could not be joined (the session ends: the sender
/// sends its media there only), how long the next sessions ask for unicast instead.
const MULTICAST_FAILED_PAUSE: Duration = Duration::from_secs(60);

/// How long after joining a session's multicast groups something must have come from them: the
/// source may send them on a network this machine isn't on, or a switch may hold them back.
/// With nothing until then the join counts as failed.
const MULTICAST_SILENT: Duration = Duration::from_secs(5);

/// A picture that comes another way than the last is dropped where its time stamp is up to this
/// much older, or the same: it was overtaken. Further back, the sender's clock was set back.
/// For this long at most: with nothing newer that way until then, the sender's stamps stand
/// still or are of no use, and its pictures are taken.
const OVERTAKEN: Duration = Duration::from_secs(2);

/// How long the worker waits at most, held frames going out meanwhile, before it looks again
/// whether what it waits for is done ([`Worker::meanwhile`]).
const MEANWHILE: Duration = Duration::from_secs(1);

/// One way of connecting to a sender, in the race of `connect_control`.
enum Attempt {
    Link(io::Result<crate::link::LinkClient>),
    Tcp(io::Result<TcpStream>),
}

/// Video messages waiting for the worker, at most: more are dropped on arrival (counted
/// as [`InputStats::late`], those of a ring on this machine as [`RingFigures::gone`]). Only
/// reached when decoding can't keep up and late pictures
/// aren't skipped ([`InputConfig::skip_late`] off); about 2.5 s at 25 fps.
const MAX_VIDEO_WAITING: usize = 64;
/// Sound messages waiting, at most (about 2.7 s of a sender's 32-sample blocks): more are
/// dropped on arrival (unbounded, a worker held up kept every block).
const MAX_AUDIO_WAITING: usize = 4096;

/// The worker's inbox, counting the video messages waiting in it: when a newer picture
/// is already queued, decoding the older one would only add latency (this machine is too
/// busy), so it is skipped. Drop frames, never stall.
#[derive(Clone)]
struct Inbox {
    /// Each with the moment it was handed in: how long it waits here counts to a picture's
    /// age, and a block of sound says it ([`AudioIn::read`]).
    tx: Sender<(Instant, Incoming)>,
    video_waiting: Arc<AtomicUsize>,
    audio_waiting: Arc<AtomicUsize>,
    /// A video message was dropped on arrival: the reference picture is stale (§E.15.4).
    video_lost: Arc<AtomicBool>,
    queue: Arc<Queue>,
}

/// Pictures decoded at most this many at once ([`InputConfig::parallel_decode`]).
const AHEAD: usize = 2;

/// SpeedHQ pictures decoding on threads of their own, two at once
/// ([`InputConfig::parallel_decode`]); handed over in arrival order.
struct Ahead {
    /// Jobs for the two decoding threads, started with the first picture.
    lanes: Option<Sender<Box<dyn FnOnce() + Send>>>,
    results: (Sender<Numbered>, Receiver<Numbered>),
    /// Dispatched pictures, oldest first, and those of them already done.
    in_flight: VecDeque<(u64, AheadPicture)>,
    done: std::collections::BTreeMap<u64, AheadDone>,
    seq: u64,
}

/// A decoded picture with its place in arrival order.
type Numbered = (u64, AheadDone);

/// What the worker keeps of a picture while it decodes.
struct AheadPicture {
    vh: VideoHeader,
    color: crate::ext::ColorInfo,
    rgb: ColorConfig,
    via: &'static str,
    received: Instant,
    bytes: usize,
    b0: Option<u8>,
    /// The session it came in (`media_epoch`): one of an ended session isn't handed over.
    epoch: u64,
}

/// A decoded picture: `Err(())` where the decoder or the RGBA conversion panicked.
struct AheadDone {
    picture: Result<Result<Picture, shq::DecodeError>, ()>,
    rgba: Option<Result<Vec<u8>, ()>>,
    secs: f64,
    /// CPU time of the decode, every thread's ([`VideoIn::decode_cpu`]).
    cpu: Duration,
}

/// An interlaced frame's first field, decoded, waiting for its second.
struct FirstField {
    vh: VideoHeader,
    picture: Picture,
    /// CPU time of its decode ([`VideoIn::decode_cpu`]).
    cpu: Duration,
}

/// Spare sound buffers an input keeps at most: a few blocks of a source with many
/// channels (the rest are freed; a block is 96 to 4800 samples a channel).
const SOUND_POOL_KEEP: usize = 256;

struct Worker {
    cfg: InputConfig,
    queue: Arc<Queue>,
    stop: Arc<AtomicBool>,
    tx: Inbox,
    rx: Lanes,
    /// When the message being handled was handed in ([`Worker::next_message`]), for a
    /// picture's age.
    came: Option<Instant>,
    /// The same, until it is said of its sound ([`AudioIn::read`]).
    read: Option<Instant>,
    /// What belongs to the session, and to its source ([`Worker::replace_session`]).
    session: Session,
    /// The endpoints media comes in on.
    intake: Intake,
    video: VideoState,
    sound: SoundState,
    linking: Linking,
    finding: Finding,
    router: Router,
    /// Frame-accurate presentation (§E.14), when on.
    sync: Option<crate::sync::Receiver>,
    report: Reporting,
    /// The control connections, by number: the session's (`active`) and, on a routed
    /// session, the routing source's (`routing`).
    conns: BTreeMap<u32, TcpStream>,
    next_conn: u32,
    active: u32,
    routing: Option<u32>,
    /// Set when a routed connection failed: the next `handle` reports the source lost.
    pending_lost: Option<String>,
    /// The tally last set by the application, sent again on every new session.
    tally: (bool, bool),
    full_name: String,
    /// When `secure.require` was last looked at for an unencrypted session.
    require_checked: Instant,
    /// Site enrolment seen; a new enrolment re-opens a session not yet using it.
    site_seen_enrolled: bool,
    /// Rings taken so far (each set's watcher tagged with its number).
    machine_epoch: u64,
    /// When joining a session's multicast groups last failed: sessions until
    /// [`MULTICAST_FAILED_PAUSE`] after don't ask for multicast.
    mc_failed: Option<Instant>,
    /// What is thought of groups nothing came from.
    mc_doubt: multicast::Doubt,
}

// Inputs are shared between threads by applications.
const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Input>();
};

#[cfg(test)]
mod tests;
