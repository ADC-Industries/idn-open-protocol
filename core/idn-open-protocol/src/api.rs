//! Sending: named outputs that other devices see as sources.
//!
//! Create one [`Publisher`] per process, then one [`Output`] per source you want to
//! offer: program, lower third, stage display and so on. Feed each output frames with
//! [`Output::send`], which never blocks. If you send faster than the output can encode,
//! the newest frame wins and older ones are dropped ([`OutputStats::replaced`]).
//! Re-sending an identical frame (a static slide) costs almost nothing, because the
//! previous encoding is reused.
//!
//! Each output appears on the network as `HOST (name)` (see [`Output::name`]) and
//! serves any number of receivers, NDI or IDN.
//!
//! ```no_run
//! use idn_open_protocol::api::{Publisher, PublisherConfig, Output, OutputConfig, VideoFrame};
//! use idn_open_protocol::color::AlphaMode;
//! let publisher = Publisher::new(PublisherConfig::default())?;
//! let program = Output::new(&publisher, OutputConfig::new("Program"))?;
//! let rgba = vec![0u8; 1920 * 1080 * 4];
//! program.send(VideoFrame::rgba(1920, 1080, rgba.into(), AlphaMode::Opaque))?;
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

use crate::color::{AlphaMode, ColorConfig, rgba_to_planes};
use crate::discovery::responder::{HostInfo, Listing, Published, Responder};
use crate::sender::{MediaFrame, Sender, SenderConfig};
use crate::shq::{Fourcc, Plane};
use idn_common::sync::LockOk as _;
use std::fmt;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread::JoinHandle;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

mod pipeline;
mod router;
use pipeline::*;

mod output_audio;
mod output_gpu;

mod clock;
mod config;
mod frames;
mod output_send;
mod output_start;
pub use crate::samples::{SamplePool, Samples};
use clock::*;
pub use clock::{timestamp_ago, timestamp_at, timestamp_now};
pub use config::{OutputConfig, PublisherConfig};
use frames::*;
pub use frames::{
    AudioBlock, Listener, OutputStats, Pixels, PlanarFrame, ReceiverMessage, SendError,
    TappedFrame, VideoFrame,
};
pub use output_audio::AudioOptions;

struct PublisherInner {
    /// The machine name the IDN Node sets, used in `HOST (name)` instead of the host name.
    display_host: Option<String>,
    host: HostInfo,
    responder: Option<Responder>,
    /// The listing port without mDNS (the responder serves it otherwise).
    listing: Option<Listing>,
    server: Option<SocketAddr>,
    groups: Vec<String>,
    secure: Option<crate::secure::SecureConfig>,
    monitoring: bool,
    link: Option<crate::link::LinkConfig>,
    unlisted: bool,
    local_only: bool,
}

/// Announces this process's outputs. Create one and pass it to every [`Output::new`].
///
/// Cheap to clone; all clones share the same announcement. Outputs keep it alive.
#[derive(Clone)]
pub struct Publisher(Arc<PublisherInner>);

/// Keeps an [`Output::tap`] running; drop it to stop.
pub struct Tap {
    sender: Arc<Sender>,
    id: u64,
}

impl Drop for Tap {
    fn drop(&mut self) {
        self.sender.untap(self.id);
    }
}

struct Shared {
    /// The next frame for the worker, with when it was handed over and how many of its
    /// audio samples (per channel) came from frames it replaced.
    slot: Mutex<Option<(VideoFrame, Instant, usize)>>,
    ready: Condvar,
    stop: AtomicBool,
    submitted: AtomicU64,
    replaced: AtomicU64,
    repeated: AtomicU64,
    /// Size of the latest frame, for monitoring.
    size: Mutex<(usize, usize)>,
    /// The layout the latest picture went out in (SHQ2, SHQ7, SHQ0 for P016, a
    /// `send_planes` frame's own), for monitoring; `None` before the first.
    layout: Mutex<Option<Fourcc>>,
    /// The timecode following the last audio sent with [`Output::send_audio`].
    audio_timecode: Mutex<Option<AudioClock>>,
    /// The output's clock: video and audio timecodes both read it (see [`OutputClock`],
    /// [`clock_tc`]).
    clock: OutputClock,
    /// Alpha and frame rate, changeable while running.
    format: Mutex<LiveFormat>,
    /// Closed captions for the next picture ([`Output::caption_next`]).
    captions: Mutex<Option<Vec<u8>>>,
    /// The planes last handed over ready made ([`Output::send_planes`]), known again when
    /// they come again.
    sent_planes: Mutex<Option<SentPlanes>>,
    /// Pictures larger than inputs take by default were said ([`Output::send`]).
    said_large: AtomicBool,
    /// New pictures not made while nothing took them.
    rested: AtomicU64,
}

/// Ready planes as last sent, and their content id: the same ones sent again (a still
/// picture) keep it, so they aren't encoded again. Held weakly: whoever owns them takes
/// their memory back as before, and planes gone are never taken for new ones.
struct SentPlanes {
    planes: Weak<Vec<Plane>>,
    /// The 16-bit planes sent beside them, if any.
    precise: Option<Weak<Vec<crate::shq::Plane16>>>,
    layout: Fourcc,
    size: (usize, usize),
    id: u64,
}

impl SentPlanes {
    /// Whether `f`, with `precise` beside it, is the picture sent then.
    fn is(&self, f: &PlanarFrame, precise: Option<&Arc<Vec<crate::shq::Plane16>>>) -> bool {
        fn same<T>(a: &Weak<T>, b: &Arc<T>) -> bool {
            a.upgrade().is_some_and(|a| Arc::ptr_eq(&a, b))
        }
        let same_precise = match (&self.precise, precise) {
            (None, None) => true,
            (Some(a), Some(b)) => same(a, b),
            _ => false,
        };
        (self.layout, self.size) == (f.layout, (f.width, f.height))
            && same_precise
            && same(&self.planes, &f.planes)
    }
}

/// The settings of an output that can change without receivers reconnecting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LiveFormat {
    alpha: bool,
    frame_rate: (u32, u32),
    /// Its planes are two woven fields ([`Output::set_interlaced`]).
    interlaced: bool,
}

impl LiveFormat {
    fn fourcc(self) -> Fourcc {
        if self.alpha {
            Fourcc::Shq7
        } else {
            Fourcc::Shq2
        }
    }

    /// One frame in 100 ns units, rounded.
    fn frame_dur(self) -> u64 {
        let (n, d) = self.frame_rate;
        (10_000_000u64 * d as u64 + n as u64 / 2) / n.max(1) as u64
    }
}

/// A named source on the network.
///
/// [`send`](Output::send) never blocks. Dropping the output withdraws it: receivers are
/// told, and it disappears from source lists at once. Use [`close`](Output::close) to
/// say why, e.g. for a restart.
pub struct Output {
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
    sender: Arc<Sender>,
    /// Its settings, as started.
    cfg: OutputConfig,
    /// A routing source ([`Router`]).
    routing: bool,
    /// Who it is as started, and since [`Output::take_site`].
    first: Identity,
    later: std::sync::OnceLock<Identity>,
    /// How it is announced (`None` only while it starts), and what is held while that
    /// changes: the announcement's own lock is only held for a moment, as programs ask for
    /// it with their state.
    presence: Mutex<Option<Presence>>,
    changing: Mutex<()>,
    /// The sound channels told to the Node (0: none yet), and the labels to tell with them
    /// (the routing matrix, idn-routing.md §A.3).
    node_channels: std::sync::atomic::AtomicU32,
    audio_labels: Mutex<Vec<String>>,
    /// Its pictures' colour, as configured ([`OutputConfig::color_info`]) or changed since
    /// ([`Output::set_color`]): what a recorder of its tap tags its files with (an HDR
    /// program's BT.2100).
    color: Mutex<crate::ext::ColorInfo>,
}

/// Who an output is: its full name, and its place in the IDN Node's panel.
struct Identity {
    full_name: String,
    /// Listed in the IDN Node's panel while it lives, when encryption comes from the Node.
    node: Option<crate::node::Registration>,
    /// Its levels for the Node's routing matrix, while one watches (node/meters.rs).
    meter: Option<Arc<crate::node::meters::Meter>>,
}

/// How an output is announced, on its publisher.
struct Presence {
    publisher: Publisher,
    /// What discovery announces for it, and whether it is announced now (with its
    /// Discovery Server registration while it is).
    published: Published,
    listed: Option<Option<crate::discovery::ds::SourceRegistration>>,
    /// Live status on the Discovery Server's monitoring channel, and its updater (those
    /// from before [`Output::take_site`] too: they end with the output).
    advertiser: Option<crate::discovery::ds::Advertiser>,
    status: Vec<JoinHandle<()>>,
}

/// The longest full name (`HOST (name)`) an output can have, in bytes: one DNS label
/// (§5.1.2). Longer names would be published cut short, under a name that doesn't match.
pub const MAX_FULL_NAME: usize = 63;

/// The previous RGBA frame and its planes: the next one, if the same, reuses them.
struct LastFrame {
    rgba: Arc<[u8]>,
    width: usize,
    height: usize,
    stride: usize,
    alpha: AlphaMode,
    layout: Fourcc,
    /// BGRA rather than RGBA.
    bgr: bool,
    planes: Arc<Vec<Plane>>,
}

/// The previous 16-bit frame and its planes, as [`LastFrame`].
struct Last16 {
    data: Arc<[u16]>,
    width: usize,
    height: usize,
    layout: Fourcc,
    planes: Arc<Vec<Plane>>,
    precise: Arc<Vec<crate::shq::Plane16>>,
}

/// The timeline of audio sent on its own: `base` plus `samples` at `rate`.
#[derive(Debug, Clone, Copy)]
struct AudioClock {
    base: i64,
    samples: u64,
    rate: u32,
}

/// What the output worker keeps from one frame to the next.
#[derive(Default)]
struct WorkerState {
    /// The next timecode if frames keep coming at the frame rate (see `clock_tc`).
    expected: Option<i64>,
    content_id: u64,
    /// The last frame sent, in the one or the other as its pixels were.
    last: Option<LastFrame>,
    last16: Option<Last16>,
    /// The size and layout of the last picture made planar.
    made: Option<(usize, usize, Fourcc)>,
}

/// Marks the output stopped if the worker thread ends by a panic, so that `send` reports
/// [`SendError::Closed`] instead of accepting frames nobody will send.
struct StopOnPanic<'a>(&'a Shared);

impl Drop for StopOnPanic<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.stop.store(true, Ordering::Relaxed);
        }
    }
}

// Outputs and publishers are shared between threads by applications.
const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Output>();
    assert_send_sync::<Publisher>();
};

/// A router: a source with no media of its own whose receivers are sent to another
/// source, and follow it to the next one when the router is switched, without being
/// told anything themselves (a routing source, §1.8). IDN inputs and NDI receivers follow
/// it, so a screen showing "LOBBY (Feed)" shows whatever the feed is switched to.
///
/// ```no_run
/// # use idn_open_protocol::api::{Publisher, PublisherConfig, Router};
/// let publisher = Publisher::new(PublisherConfig::default())?;
/// let feed = Router::new(&publisher, "Feed")?;
/// feed.route(Some("BOOTH (Program)"));
/// # Ok::<(), std::io::Error>(())
/// ```
pub struct Router {
    output: Output,
    route: Arc<crate::sender::Route>,
    wanted: Arc<Mutex<Option<String>>>,
    stop: Arc<AtomicBool>,
    finder: Option<JoinHandle<()>>,
}

impl Drop for Router {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.finder.take() {
            // Woken from its wait, not polled for up to half a second.
            t.thread().unpark();
            let _ = t.join();
        }
    }
}

/// A machine's routers as one setting ([`RoutersSetting`], idn-node.md §N.29): each
/// [`apply`](RouterSet::apply) starts the routers new to it, switches the ones whose
/// source changed and ends the ones no longer in it. The IDN Node runs its routers with
/// one; `idn router` too.
///
/// Switching a router never restarts it, so its receivers move without reconnecting
/// (§1.8); a router that ends leaves its receivers where they were. One that can't start
/// (its name taken, no port) is tried again at later calls, after a wait that grows to a
/// minute. What it does goes to the library's log ([`crate::log`]) or where
/// [`log_to`](RouterSet::log_to) sends it.
///
/// ```no_run
/// # use idn_open_protocol::api::{Publisher, PublisherConfig, RouterSet};
/// let publisher = Publisher::new(PublisherConfig::default())?;
/// let mut routers = RouterSet::new(&publisher);
/// // (router, the source its receivers get; empty: nowhere yet)
/// let mut want = vec![
///     ("Lobby".to_owned(), "BOOTH (Program)".to_owned()),
///     ("Stage".to_owned(), String::new()),
/// ];
/// routers.apply(&want);
/// want[1].1 = "BOOTH (Slides)".to_owned();
/// routers.apply(&want);
/// # Ok::<(), std::io::Error>(())
/// ```
pub struct RouterSet {
    publisher: Publisher,
    /// By lower-case name: the router, the source it was last switched to, and its name
    /// as set.
    running: std::collections::BTreeMap<String, (Router, String, String)>,
    /// Routers that couldn't start, by lower-case name.
    failed: std::collections::BTreeMap<String, RouterFailed>,
    /// Where its messages go ([`RouterSet::log_to`]; the library's log by default).
    say: Box<dyn Fn(&str) + Send>,
}

/// A router of a [`RouterSet`] that couldn't start: when it is tried again, the waits,
/// its name as set, and why.
struct RouterFailed {
    retry: Instant,
    waits: idn_common::backoff::Backoff,
    name: String,
    error: String,
}

/// How one router of a [`RouterSet`] is doing ([`RouterSet::states`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouterState {
    /// Running: its full name on the network (`HOST (name)`) and its TCP port.
    Running {
        /// `HOST (name)`.
        full_name: String,
        /// Its TCP port.
        port: u16,
    },
    /// It couldn't start: why, and when it is tried again (at the first
    /// [`apply`](RouterSet::apply) from then).
    Failed {
        /// Why it couldn't start.
        error: String,
        /// When it is tried again.
        retry: Instant,
    },
}

#[cfg(test)]
mod tests;
