//! The feed received and played: an IDN input asking for H.264/HEVC (§E.18.2), its
//! access units to the hardware decoder at their moments (`sync/1` on a wall, §E.14), its
//! sound to the output, and the screen's state and figures kept as it goes. A new feed is
//! received beside the old one, which stays on the screen until the new one's first
//! picture (idn-display.md §D.8.2). A device in its site by the link alone receives
//! the feed off-site instead, from the Site Manager's gateway ([`crate::offsite`]).

use crate::keepup::{self, DecoderLoad, KeepUp, KeepUpSettings, Memory};
use crate::offsite::{Offsite, Watch};
use crate::screen::{AppEvent, Screen};
use crate::sound;
use idn_common::sync::LockOk as _;
use idn_display_proto::proto::{
    DecodeLimit, DecodeLimitStats, FromChild, PictureLimit, State, Stats, Status, SyncStats,
    ToChild,
};
use idn_link::punch::DIRECT_WAIT;
use idn_open_protocol::codec::{Codec, CodecInput, CodecUse, DecoderFactory, VideoDecoder};
use idn_open_protocol::input::{
    AudioIn, CompressedVideo, ConnectionState, Input, InputConfig, InputEvent, InputStats,
};
use idn_open_protocol::secure::SecureConfig;
use idn_open_protocol::sync::{SyncConfig, SyncDelay};
use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Where decoded pictures go: the hardware decoder on the app's Surface.
pub trait VideoOut: Send {
    /// One access unit, in order from a keyframe. `Ok(Some(size))` once a picture of this
    /// size is on its way to the screen.
    fn frame(&mut self, v: CompressedVideo) -> io::Result<()>;
    /// Pictures the decoder finished since the last call: released to the screen at their
    /// moments. Called often while a feed plays. The size of the last one (as received)
    /// and the turn it is shown with (clockwise degrees), if any.
    fn poll(&mut self) -> Option<((u32, u32), u16)>;
    /// The turn pictures are shown with from now on (clockwise: 0, 90, 180 or 270), from
    /// the feed's next keyframe.
    fn rotate(&mut self, degrees: u16);
    /// The decoder closed (a new feed's first keyframe opens it again).
    fn reset(&mut self);
    /// Whether there is a Surface to draw on: none while the app is in the background,
    /// when every picture is let go.
    fn has_surface(&self) -> bool {
        true
    }
    /// Whether the decoder has gone silent: given pictures for seconds with a Surface to
    /// show them on, and none came out. It is closed then (said once), and opened again at
    /// the next keyframe.
    fn silent(&mut self) -> bool {
        false
    }
    /// Pictures put on the screen, dropped (late; not those let go with no Surface),
    /// failed to decode.
    fn counts(&self) -> (u64, u64, u64);
    /// How the decoder keeps up: pictures dropped as late, its input overflowing, access
    /// units waiting for it.
    fn load(&self) -> DecoderLoad {
        DecoderLoad::default()
    }
    /// The name of the decoder last opened (`c2.vendor.hevc.decoder`), once one was.
    fn decoder_name(&self) -> Option<String> {
        None
    }
}

/// Where the feed's sound goes: the device's output.
pub trait AudioOut: Send {
    /// One block, interleaved stereo at `rate`, to be heard at `at_ns` on the monotonic
    /// clock (`None`: as soon as it can).
    fn block(&mut self, stereo: &[f32], rate: u32, at_ns: Option<i64>);
    /// No more sound for now (the feed stopped or changed).
    fn stop(&mut self);
}

/// The codecs this device decodes in hardware, as the app found them (MediaCodecList)
/// or the library probed them. The input asks for them; nothing is decoded here: the
/// access units are handed over as they come.
struct Codecs(Vec<Codec>);

impl DecoderFactory for Codecs {
    fn codecs(&self) -> Vec<Codec> {
        self.0.clone()
    }

    fn open(&self, _codec: Codec) -> io::Result<Box<dyn VideoDecoder>> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "decoded by MediaCodec, not in the input",
        ))
    }
}

/// What the player was started with.
#[derive(Clone)]
pub struct PlayerConfig {
    /// This receiver's name as sources see it (`DEVICE (Display)`).
    pub receiver_name: String,
    /// The codecs to ask for, preferred first.
    pub codecs: Vec<Codec>,
    /// The site's Discovery Server, if known.
    pub discovery_server: Option<String>,
    /// Encryption and site trust, once the device is in a site.
    pub secure: Option<idn_open_protocol::secure::SecureConfig>,
    /// The folders the fallback's files are found in.
    pub folders: Vec<PathBuf>,
    /// The screen's size in pixels.
    pub surface: (u32, u32),
    /// The library's own folder: where each decoder got to is kept there (`decode.json`).
    pub state_dir: Option<PathBuf>,
    /// The system build (Android's `Build.FINGERPRINT`): an update forgets the steps.
    pub fingerprint: String,
    /// The app's decode limit (the screen's `decode_limit`, when the site sets one, wins).
    pub decode_limit: DecodeLimit,
    /// How keeping up is judged.
    pub keepup: KeepUpSettings,
}

/// Messages from the player to whoever runs the screen: the screen protocol's
/// (`status` each second and on a change, `thumbnail` answers) and the app's events.
// (A handful at a time, between two threads: a box per message would cost more.)
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum Out {
    Screen(FromChild),
    App(AppEvent),
}

// (One at a time, from the app.)
#[allow(clippy::large_enum_variant)]
enum Cmd {
    Child(ToChild),
    Surface((u32, u32)),
    Secure(Option<idn_open_protocol::secure::SecureConfig>),
    Offsite(Option<Arc<Offsite>>),
    ResetDecodeLimit,
    Stop,
}

/// A running player: send it the screen protocol's messages, take its output.
pub struct Player {
    tx: Sender<Cmd>,
    out: Arc<(Mutex<VecDeque<Out>>, Condvar)>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

/// A playing feed with no picture this long counts as gone (the fallback's `after_s`
/// then runs).
const PICTURE_GAP: Duration = Duration::from_secs(3);
/// SpeedHQ only this long (no compressed picture) before the screen says why it shows
/// nothing: the sender's first pictures may be SpeedHQ while its encoder starts.
const SPEEDHQ_GRACE: Duration = Duration::from_secs(3);
/// Why nothing shows then.
const ONLY_SPEEDHQ: &str = "the source sends no H.264 or HEVC this device can show";

/// A compressed picture's time to the screen on this device: a synced access unit goes
/// to the decoder this long before its moment (the Android decoder's lead), and the
/// wall's sync counts the same in its need (`SyncConfig::with_decode_allowance`, §D.9.2).
/// One value for both: they must be equal for the wall to stay in step.
pub const DECODE_AHEAD: Duration = Duration::from_millis(100);

/// At most this many messages waiting for the app: older statuses go first.
const MAX_OUT: usize = 256;
/// How often the screen's status is sent while nothing changes.
const STATUS_EVERY: Duration = Duration::from_secs(1);
/// How long a new feed may take to give its first picture before the old one is let go
/// anyway (the fallback then follows as for a lost feed).
const SWITCH_WAIT: Duration = Duration::from_secs(10);
/// How often the feed's path (the LAN or the link) is looked at again.
const PATH_EVERY: Duration = Duration::from_secs(1);
/// A source whose direct path failed isn't tried that way again for this long.
const DIRECT_AGAIN: Duration = Duration::from_secs(300);

impl Player {
    pub fn start(cfg: PlayerConfig, video: Box<dyn VideoOut>, audio: Box<dyn AudioOut>) -> Player {
        let (tx, rx) = std::sync::mpsc::channel();
        let out = Arc::new((Mutex::new(VecDeque::new()), Condvar::new()));
        let o = out.clone();
        let thread = std::thread::Builder::new()
            .name("idn-player".into())
            .spawn(move || Run::new(cfg, video, audio, o).run(rx))
            .expect("thread");
        Player {
            tx,
            out,
            thread: Mutex::new(Some(thread)),
        }
    }

    /// A screen-protocol message (feed, settings, identify, thumbnail, test pattern).
    pub fn send(&self, m: ToChild) {
        let _ = self.tx.send(Cmd::Child(m));
    }

    /// The Surface's size changed.
    pub fn surface(&self, size: (u32, u32)) {
        let _ = self.tx.send(Cmd::Surface(size));
    }

    /// Encryption and site trust for the feed from now on (the device joined or left a
    /// site): the feed is received again with them.
    pub fn secure(&self, s: Option<idn_open_protocol::secure::SecureConfig>) {
        let _ = self.tx.send(Cmd::Secure(s));
    }

    /// Off-site viewing on the device's link: used for the feed while the device is in
    /// its site by the link alone (no membership on this network).
    pub fn offsite(&self, o: Option<Arc<Offsite>>) {
        let _ = self.tx.send(Cmd::Offsite(o));
    }

    /// Forgets the steps down the device took (`auto`): the sender is asked for the
    /// screen's size again, and the device is judged again from there.
    pub fn reset_decode_limit(&self) {
        let _ = self.tx.send(Cmd::ResetDecodeLimit);
    }

    /// Stops the feed and the player's thread (also on drop); waits for it.
    pub fn stop(&self) {
        let _ = self.tx.send(Cmd::Stop);
        idn_common::worker::join_taken(&self.thread);
    }

    /// The next message, waiting at most `timeout`.
    pub fn next(&self, timeout: Duration) -> Option<Out> {
        let (q, cv) = &*self.out;
        let mut g = q.lock_ok();
        if g.is_empty() {
            g = cv
                .wait_timeout(g, timeout)
                .map(|r| r.0)
                .unwrap_or_else(|e| e.into_inner().0);
        }
        g.pop_front()
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Where a feed comes from: the site's network, the link (off-site: the site's copy), or
/// a direct path to the source (off-site, `link/1` end to end over a punched hole).
enum Feed {
    Lan(Input),
    Link(Watch),
    /// (The source's own address at its site.)
    Direct(Input, SocketAddr),
}

impl Feed {
    fn try_recv(&self) -> Option<InputEvent> {
        match self {
            Feed::Lan(i) | Feed::Direct(i, _) => i.try_recv(),
            Feed::Link(w) => w.try_recv(),
        }
    }

    fn stats(&self) -> InputStats {
        match self {
            Feed::Lan(i) | Feed::Direct(i, _) => i.stats(),
            Feed::Link(w) => w.stats(),
        }
    }

    /// The source channels asked for (over the link every channel comes: picked here).
    fn set_audio_channels(&self, pick: Vec<u16>) {
        if let Feed::Lan(i) | Feed::Direct(i, _) = self {
            i.set_audio_channels(Some(pick));
        }
    }

    /// Its sender asked for a keyframe.
    fn ask_keyframe(&self) {
        match self {
            Feed::Lan(i) | Feed::Direct(i, _) => {
                i.send_metadata(r#"<ndi_video request_keyframe="true"/>"#);
            }
            Feed::Link(w) => w.ask_keyframe(),
        }
    }

    /// Off-site: the site's copy or a direct path.
    fn is_link(&self) -> bool {
        matches!(self, Feed::Link(_) | Feed::Direct(..))
    }

    /// The sender can be asked for a size and a picture rate: an input's always (an IDN
    /// source takes it up), the site's copy where its gateway answers that and the source
    /// doesn't cross as it came.
    fn asks(&self) -> bool {
        match self {
            Feed::Link(w) => w.asks(),
            Feed::Lan(_) | Feed::Direct(..) => true,
        }
    }
}

/// What a feed's sender is asked for: the largest picture, one picture in N.
type Ask = (Option<(u32, u32)>, Option<u32>);

/// Feeds numbered as they are opened: the keeping-up judge starts again with another.
static FEED_IDS: AtomicU64 = AtomicU64::new(1);

/// A direct path being tried beside the site's copy.
struct Trial {
    rx: Rx,
    /// The source's own address at its site.
    to: SocketAddr,
    /// Its session came up (a loss after this is the path's; before, attempts while the
    /// hole is being punched).
    connected: bool,
    /// Since when it has sent only SpeedHQ.
    speedhq_since: Option<Instant>,
}

/// One feed being received.
struct Rx {
    feed: Feed,
    source: String,
    /// Its first picture came.
    shown: bool,
    started: Instant,
    id: u64,
    /// What its sender is asked for now.
    asked: Ask,
    /// The source's picture rate, as it said while every picture was asked for.
    src_fps: Option<f64>,
    /// While it is reached beside the feed shown: why its pictures don't come, as last
    /// said, and since when it has sent only SpeedHQ.
    trouble: Option<String>,
    speedhq_since: Option<Instant>,
}

impl Rx {
    fn new(feed: Feed, source: String, asked: Ask, started: Instant) -> Rx {
        Rx {
            feed,
            source,
            shown: false,
            started,
            id: FEED_IDS.fetch_add(1, Ordering::Relaxed),
            asked,
            src_fps: None,
            trouble: None,
            speedhq_since: None,
        }
    }

    /// Notes what an event of a feed still being reached says about why its pictures don't
    /// come: the reason, when it is a new one.
    fn note(&mut self, e: &InputEvent, now: Instant) -> Option<&str> {
        let why = match e {
            InputEvent::State(ConnectionState::Lost(why)) | InputEvent::Error(why) => why.as_str(),
            // (It came after all; what follows is said anew.)
            InputEvent::State(ConnectionState::Connected(_) | ConnectionState::Routed { .. }) => {
                self.trouble = None;
                return None;
            }
            InputEvent::Video(_) => {
                let since = *self.speedhq_since.get_or_insert(now);
                if now.duration_since(since) < SPEEDHQ_GRACE {
                    return None;
                }
                ONLY_SPEEDHQ
            }
            _ => return None,
        };
        if self.trouble.as_deref() == Some(why) {
            return None;
        }
        self.trouble = Some(why.to_owned());
        self.trouble.as_deref()
    }

    /// Its sender asked for `want` from now on, what changed of it (an IDN sender changes
    /// without reconnecting, `adapt/1`).
    fn ask(&mut self, want: Ask) {
        if want == self.asked {
            return;
        }
        match &self.feed {
            Feed::Lan(i) | Feed::Direct(i, _) => {
                if want.0 != self.asked.0 {
                    i.set_max_size(want.0);
                }
                if want.1 != self.asked.1 {
                    i.set_picture_every(want.1);
                }
            }
            Feed::Link(w) => w.ask(want.0, want.1),
        }
        self.asked = want;
    }
}

/// Whether two settings are of one site membership, or both of none. (Another membership
/// of the same site is another: left and joined again at once, or its Site Manager at a new
/// address, the feed went on with one that was closed.)
fn same_site(a: Option<&SecureConfig>, b: Option<&SecureConfig>) -> bool {
    let site = |s: Option<&SecureConfig>| s.and_then(|s| s.site.clone());
    match (site(a), site(b)) {
        (Some(a), Some(b)) => Arc::ptr_eq(&a, &b),
        (None, None) => true,
        _ => false,
    }
}

struct Run {
    cfg: PlayerConfig,
    video: Box<dyn VideoOut>,
    audio: Box<dyn AudioOut>,
    out: Arc<(Mutex<VecDeque<Out>>, Condvar)>,
    screen: Screen,
    /// The feed on the screen, and a new one being reached beside it.
    rx: Option<Rx>,
    next: Option<Rx>,
    /// Off-site, a direct path being tried beside the site's copy (its source's address):
    /// its first keyframe takes the screen.
    trial: Option<Trial>,
    /// Sources whose direct path failed, and when.
    direct_failed: HashMap<SocketAddr, Instant>,
    /// The last opened failed: tried again after a while.
    retry_at: Option<Instant>,
    last_status: Option<(Instant, Status)>,
    stats: Stats,
    /// Pictures received, and the bytes for the bit rate, over the last second.
    window: VecDeque<(Instant, usize)>,
    stereo: Vec<f32>,
    stop: Arc<AtomicBool>,
    /// When the feed's last compressed picture came (the watchdog's).
    last_picture: Option<Instant>,
    /// Since when the source has sent SpeedHQ with no compressed picture.
    speedhq_since: Option<Instant>,
    /// Off-site viewing, and when the feed's path was last looked at.
    offsite: Option<Arc<Offsite>>,
    path_at: Option<Instant>,
    /// Whether the device keeps up (`auto`): the judge, the feed it watches, where each
    /// decoder got to, and the step in force for this one (since when).
    keepup: KeepUp,
    watched: u64,
    memory: Memory,
    learned: Option<(PictureLimit, u64)>,
    /// The last step is reached: said once.
    at_last_step: bool,
    /// The limit last reported, why, and since when.
    limit_said: Option<(Option<PictureLimit>, &'static str, u64)>,
    /// The codec of the feed's pictures, and compressed pictures received.
    codec: Option<Codec>,
    coded_in: u64,
}

impl Run {
    fn new(
        cfg: PlayerConfig,
        video: Box<dyn VideoOut>,
        audio: Box<dyn AudioOut>,
        out: Arc<(Mutex<VecDeque<Out>>, Condvar)>,
    ) -> Run {
        let screen = Screen::new(cfg.surface, cfg.folders.clone());
        let mut memory = match &cfg.state_dir {
            Some(d) => Memory::load(&d.join("decode.json"), &cfg.fingerprint),
            None => Memory::default(),
        };
        // Not `auto`: the steps go (`auto` again later starts from the screen's size).
        if cfg.decode_limit != DecodeLimit::Auto
            && let Err(e) = memory.clear()
        {
            idn_open_protocol::log::log(&format!("player: decode.json: {e}"));
        }
        let keepup = KeepUp::new(cfg.keepup.clone(), Instant::now());
        let mut run = Run {
            stats: Stats {
                screen_size: [cfg.surface.0, cfg.surface.1],
                decode: "gpu".into(),
                ..Default::default()
            },
            cfg,
            video,
            audio,
            out,
            screen,
            rx: None,
            next: None,
            trial: None,
            direct_failed: HashMap::new(),
            retry_at: None,
            last_status: None,
            window: VecDeque::new(),
            stereo: Vec::new(),
            stop: Arc::new(AtomicBool::new(false)),
            last_picture: None,
            speedhq_since: None,
            offsite: None,
            path_at: None,
            keepup,
            watched: 0,
            memory,
            learned: None,
            at_last_step: false,
            limit_said: None,
            codec: None,
            coded_in: 0,
        };
        run.refresh_learned();
        run
    }

    fn run(mut self, cmds: Receiver<Cmd>) {
        self.flush_app();
        loop {
            // Commands first; between them, the feed's events.
            let wait = if self.rx.is_some() || self.next.is_some() {
                Duration::from_millis(2)
            } else {
                Duration::from_millis(100)
            };
            match cmds.recv_timeout(wait) {
                Ok(Cmd::Stop) | Err(RecvTimeoutError::Disconnected) => break,
                Ok(Cmd::Child(m)) => self.command(m),
                Ok(Cmd::Surface(size)) => {
                    self.stats.screen_size = [size.0, size.1];
                    self.screen.set_surface(size);
                    self.apply_asks();
                }
                Ok(Cmd::ResetDecodeLimit) => self.forget_steps("reset"),
                Ok(Cmd::Secure(sec)) => {
                    let changed = !same_site(sec.as_ref(), self.cfg.secure.as_ref());
                    self.cfg.secure = sec;
                    if changed && self.screen.wants_feed() {
                        self.open_feed();
                    }
                }
                Ok(Cmd::Offsite(o)) => {
                    self.offsite = o;
                    self.path_at = None;
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
            self.pump();
            let now = Instant::now();
            self.screen.tick(now);
            self.reach(now);
            self.flush_app();
            self.status(now);
            if self.stop.load(Ordering::Relaxed) {
                break;
            }
        }
        self.audio.stop();
        self.video.reset();
    }

    fn command(&mut self, m: ToChild) {
        match m {
            ToChild::Feed { source } => {
                self.screen.set_feed(&source);
                self.open_feed();
            }
            ToChild::Settings { settings } => {
                let group_before = self.screen.sync_group();
                let pick_before = self.pick();
                let limit_before = self.decode_setting().0;
                self.screen.set_settings(settings);
                self.video.rotate(self.screen.rotation());
                // Into `auto` or out of it: the steps go (asked to try the whole again).
                let limit_now = self.decode_setting().0;
                if limit_now != limit_before
                    && (limit_now == DecodeLimit::Auto || limit_before == DecodeLimit::Auto)
                {
                    self.forget_steps(&format!("decode limit {limit_before} to {limit_now}"));
                }
                self.apply_asks();
                // A new wall group: the feed received again in it, without a gap.
                if self.screen.sync_group() != group_before && self.screen.wants_feed() {
                    self.open_feed();
                } else if self.pick() != pick_before {
                    // Other channels picked: asked for from now on.
                    for r in [&self.rx, &self.next].into_iter().flatten() {
                        r.feed.set_audio_channels(self.pick());
                    }
                }
            }
            ToChild::Identify { lines, seconds } => self.screen.identify(lines, seconds),
            ToChild::Thumbnail { id, width } => self.screen.thumbnail(id, width),
            ToChild::TestPattern { on } => self.screen.test_pattern(on),
        }
        self.last_status = None;
    }

    /// Receives the screen's feed: beside the one shown, which goes with the new one's
    /// first picture; none set, everything stops.
    fn open_feed(&mut self) {
        self.next = None;
        self.trial = None;
        self.retry_at = None;
        if !self.screen.wants_feed() {
            self.rx = None;
            self.video.reset();
            self.audio.stop();
            return;
        }
        match self.open(self.screen.feed().to_owned()) {
            Ok(rx) if self.rx.is_some() => self.next = Some(rx),
            Ok(rx) => {
                self.rx = Some(rx);
                self.stats = Stats {
                    screen_size: self.stats.screen_size,
                    decode: "gpu".into(),
                    ..Default::default()
                };
            }
            Err(e) => {
                self.screen.lost(&format!("can't receive: {e}"));
                self.retry_at = Some(Instant::now() + Duration::from_secs(3));
            }
        }
    }

    /// The source channels to ask for: the screen's picks, in order, once each; none
    /// picked, none (a desk's 64 all came to a screen that plays nothing).
    fn pick(&self) -> Vec<u16> {
        let mut p = self.screen.settings().audio.channels.clone();
        p.sort_unstable();
        p.dedup();
        p
    }

    /// The feed comes over the link: the device holds its site on the link and has no
    /// trust connection up on this network (on it, or with no site at all, the LAN as
    /// always).
    fn far(&self) -> bool {
        self.offsite.as_ref().is_some_and(|o| o.far())
    }

    fn open(&self, source: String) -> io::Result<Rx> {
        if self.far()
            && let Some(o) = &self.offsite
        {
            // No more than the screen shows, and the decode limit, as an input's.
            let asked = keepup::ask(self.screen_box(), self.limit_now().0, None);
            let feed = Feed::Link(o.watch(&source, asked));
            return Ok(Rx::new(feed, source, asked, Instant::now()));
        }
        let c = self.input_config(&source, self.cfg.secure.clone());
        let asked = (c.max_size, c.picture_every);
        Ok(Rx::new(
            Feed::Lan(Input::open(c)?),
            source,
            asked,
            Instant::now(),
        ))
    }

    /// An input's settings for `source` (a name, or an address), received with `secure`.
    fn input_config(&self, source: &str, secure: Option<SecureConfig>) -> InputConfig {
        let mut c = InputConfig::new(source);
        c.receiver_name = self.cfg.receiver_name.clone();
        c.discovery_server = self.cfg.discovery_server.clone();
        c.secure = secure;
        c.codec = Some(CodecInput {
            decoder: Arc::new(Codecs(self.cfg.codecs.clone())),
            use_: CodecUse::Only,
            prefer: self.cfg.codecs.clone(),
            pass_through: true,
        });
        // Sound handed over ahead of its moment: the output schedules it itself, and
        // its own latency would make it late (idn-display.md §D.9.3).
        c.sync = self.screen.sync_group().map(|g| {
            SyncConfig::new(&g, SyncDelay::Auto)
                .with_audio_lead(crate::sound::AUDIO_LEAD)
                .with_decode_allowance(DECODE_AHEAD)
        });
        // Paths the sender encodes compressed video for: not multicast (one SpeedHQ
        // stream for all) nor one stream per picture (§E.18).
        c.transports
            .retain(|t| *t != idn_open_protocol::input::Transport::Multicast);
        c.frame_streams = false;
        c.audio_channels = Some(self.pick());
        // No more than the screen shows, and the decode limit (its rate once the source's
        // is known: `apply_asks`).
        (c.max_size, c.picture_every) = keepup::ask(self.screen_box(), self.limit_now().0, None);
        c
    }

    /// Off-site on the site's copy, the source's address known and its direct path not
    /// failed lately: one tried beside it (the site's copy shows meanwhile).
    fn try_direct(&mut self, now: Instant) {
        self.direct_failed
            .retain(|_, at| now.duration_since(*at) < DIRECT_AGAIN);
        if self.trial.is_some() || self.next.is_some() {
            return;
        }
        let Some(r) = &self.rx else { return };
        let Feed::Link(w) = &r.feed else { return };
        let Some(to) = w.addr() else { return };
        if self.direct_failed.contains_key(&to) {
            return;
        }
        let Some((port, secure)) = self.offsite.as_ref().and_then(|o| o.direct(to)) else {
            return;
        };
        let source = r.source.clone();
        let c = self.input_config(&port.to_string(), Some(secure));
        let asked = (c.max_size, c.picture_every);
        match Input::open(c) {
            Ok(i) => {
                self.trial = Some(Trial {
                    rx: Rx::new(Feed::Direct(i, to), source, asked, now),
                    to,
                    connected: false,
                    speedhq_since: None,
                });
            }
            Err(e) => {
                idn_open_protocol::log::log(&format!("player: a direct path to {to}: {e}"));
                self.direct_failed.insert(to, now);
            }
        }
    }

    /// The direct path tried: its first keyframe takes the screen (the site's copy let
    /// go); nothing within [`DIRECT_WAIT`], a loss once connected, or SpeedHQ only for
    /// [`SPEEDHQ_GRACE`]: given up on. (Attempts failing before then are the hole being
    /// punched: the input tries again.)
    fn pump_trial(&mut self) {
        let Some(t) = &mut self.trial else { return };
        let mut failed = t.rx.started.elapsed() > DIRECT_WAIT;
        while let Some(e) = t.rx.feed.try_recv() {
            match e {
                InputEvent::Compressed(v) if v.keyframe => {
                    let Some(t) = self.trial.take() else {
                        return;
                    };
                    self.video.reset();
                    self.audio.stop();
                    self.rx = Some(t.rx);
                    self.handle(InputEvent::Compressed(v));
                    return;
                }
                InputEvent::State(ConnectionState::Connected(_))
                | InputEvent::State(ConnectionState::Routed { .. }) => t.connected = true,
                InputEvent::State(ConnectionState::Lost(_)) if t.connected => {
                    failed = true;
                    break;
                }
                InputEvent::Video(_) => {
                    let since = *t.speedhq_since.get_or_insert_with(Instant::now);
                    if since.elapsed() >= SPEEDHQ_GRACE {
                        failed = true;
                        break;
                    }
                }
                _ => {}
            }
        }
        if failed && let Some(t) = self.trial.take() {
            self.direct_failed.insert(t.to, Instant::now());
        }
    }

    /// The feed on a direct path that failed (lost, or no pictures): the site's copy
    /// again, the path not tried for a while.
    fn direct_gone(&mut self) {
        let Some(Rx {
            feed: Feed::Direct(_, to),
            ..
        }) = &self.rx
        else {
            return;
        };
        self.direct_failed.insert(*to, Instant::now());
        self.rx = None;
        // (The watchdog starts again with the site's copy's first picture.)
        self.last_picture = None;
        self.video.reset();
        self.audio.stop();
        self.open_feed();
    }

    /// Whether the feed's pictures come: on the screen, or with no Surface for them.
    fn comes(&self) -> bool {
        matches!(self.screen.state(), State::Playing | State::Hidden)
    }

    /// The feed's events, as many as are waiting.
    fn pump(&mut self) {
        // The app's Surface gone, or back: before the pictures that come with it.
        self.screen
            .surface(self.video.has_surface(), Instant::now());
        self.pump_trial();
        // The new feed: its first picture takes the screen.
        if let Some(n) = &mut self.next {
            while let Some(e) = n.feed.try_recv() {
                if let InputEvent::Compressed(v) = &e
                    && v.keyframe
                {
                    // Switch: the old feed goes, the decoder starts again on this one.
                    self.video.reset();
                    self.audio.stop();
                    self.rx = self.next.take();
                    self.handle(e);
                    break;
                }
                // (What it said was thrown away until it was let in: nobody learned why the
                // feed didn't change.)
                if let Some(why) = n.note(&e, Instant::now()) {
                    let why = why.to_owned();
                    idn_open_protocol::log::log(&format!(
                        "player: changing to {}: {why}",
                        n.source
                    ));
                    self.screen.not_yet(&why);
                }
            }
            if let Some(n) = &self.next
                && n.started.elapsed() > SWITCH_WAIT
            {
                let why = n.trouble.clone();
                self.rx = self.next.take();
                self.video.reset();
                self.audio.stop();
                // (The feed before it is let go: its pictures missing are no reason.)
                if let Some(why) = why {
                    self.screen.lost(&why);
                }
            }
        }
        for _ in 0..64 {
            let Some(e) = self.rx.as_ref().and_then(|r| r.feed.try_recv()) else {
                break;
            };
            self.handle(e);
        }
        self.shown();
    }

    /// The pictures the decoder put on the screen.
    fn shown(&mut self) {
        if let Some((size, turn)) = self.video.poll() {
            // The feed's own picture plays it; the one before it (still shown while the
            // new one connects) is only held (§D.8.4: `after_s` runs from the new feed).
            let feed = self.screen.feed();
            let current = match &mut self.rx {
                Some(r) => {
                    r.shown = true;
                    r.source == feed
                }
                None => true,
            };
            if current {
                self.screen.picture(size, turn);
            } else {
                self.screen.held_picture(size, turn);
            }
        }
        // (The keeping-up judge starts again with the next picture: a decoder that stopped
        // is no slow one, and its step down was remembered for good.)
        if self.video.silent() {
            idn_open_protocol::log::log(&format!(
                "player: the decoder {} gives no pictures; opened again",
                self.video.decoder_name().unwrap_or_default()
            ));
            self.screen.lost("decoder: it stopped giving pictures");
            if let Some(r) = &self.rx {
                r.feed.ask_keyframe();
            }
        }
    }

    fn handle(&mut self, e: InputEvent) {
        match e {
            InputEvent::Compressed(v) => {
                self.last_picture = Some(Instant::now());
                self.speedhq_since = None;
                self.window.push_back((Instant::now(), v.data.len()));
                self.stats.received += 1;
                self.coded_in += 1;
                self.stats.source_size = Some([v.header.width, v.header.height]);
                if v.header.frame_rate_n > 0 && v.header.frame_rate_d > 0 {
                    let f = v.header.frame_rate_n as f64 / v.header.frame_rate_d as f64;
                    self.stats.frame_rate = Some((f * 1000.0).round() / 1000.0);
                    self.source_rate(f);
                }
                let new_codec = self.codec != Some(v.codec);
                self.codec = Some(v.codec);
                // (The feed's own, not the one before it while a new one connects.)
                if self
                    .rx
                    .as_ref()
                    .is_some_and(|r| r.source == self.screen.feed())
                {
                    self.screen.received(Instant::now());
                }
                if let Err(e) = self.video.frame(v) {
                    self.stats.decode_errors += 1;
                    self.screen.lost(&format!("decoder: {e}"));
                }
                // (After the frame: its decoder open, its name known.)
                if new_codec {
                    self.refresh_learned();
                }
            }
            InputEvent::Audio(a) => self.sound(&a),
            // A picture decoded here: the source sent SpeedHQ (it has no encoder for this
            // device, or is an NDI sender), which this device can't show.
            // (The first pictures may come as SpeedHQ while the sender sets its encoder
            // up: only SpeedHQ for a while counts.)
            InputEvent::Video(_) => {
                self.stats.received += 1;
                let since = *self.speedhq_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= SPEEDHQ_GRACE {
                    self.screen.lost(ONLY_SPEEDHQ);
                }
            }
            InputEvent::State(s) => match s {
                // Off site on a direct path: the site's copy again at once.
                ConnectionState::Lost(_)
                    if self
                        .rx
                        .as_ref()
                        .is_some_and(|r| matches!(r.feed, Feed::Direct(..))) =>
                {
                    self.direct_gone();
                }
                ConnectionState::Lost(reason) => {
                    self.audio.stop();
                    self.screen.lost(&reason);
                }
                // Reaching it again after it played: gone meanwhile.
                ConnectionState::Connecting if self.comes() => {
                    self.audio.stop();
                    self.screen.lost("reconnecting");
                }
                ConnectionState::Connected(_) | ConnectionState::Routed { .. } => {}
                _ => {}
            },
            // A decoded picture never comes (nothing is decoded in the input); the rest
            // is for logs.
            _ => {}
        }
    }

    fn sound(&mut self, a: &AudioIn) {
        let s = self.screen.settings();
        // The input was asked for the picked channels only: they come in order.
        let picked: Vec<u16> = match a.source_channels() {
            Some(have) => s
                .audio
                .channels
                .iter()
                .filter_map(|c| have.iter().position(|h| h == c).map(|i| i as u16))
                .collect(),
            None => s.audio.channels.clone(),
        };
        self.stereo.clear();
        sound::stereo(&a.channels, &picked, s.audio.gain(), 0, &mut self.stereo);
        let at = a.present_at.map(crate::clock::mono_ns);
        self.audio.block(&self.stereo, a.header.sample_rate, at);
    }

    /// A feed whose input couldn't be opened: tried again.
    fn reach(&mut self, now: Instant) {
        if self.retry_at.is_some_and(|t| now >= t) {
            self.open_feed();
        }
        // No picture for a while: the feed is gone, whatever the connection says yet.
        if self.comes()
            && self
                .last_picture
                .is_some_and(|t| now.duration_since(t) >= PICTURE_GAP)
        {
            if self
                .rx
                .as_ref()
                .is_some_and(|r| matches!(r.feed, Feed::Direct(..)))
            {
                self.direct_gone();
            } else {
                self.audio.stop();
                self.screen.lost("no pictures");
            }
        }
        // The device joined or left by its link (or found its site on this network): the
        // feed received again on its path. (Looked at each second: the link's status
        // isn't free.)
        if self
            .path_at
            .is_none_or(|t| now.duration_since(t) >= PATH_EVERY)
        {
            self.path_at = Some(now);
            // (The newest feed counts: one being reached on the right path is let be.)
            if self.screen.wants_feed()
                && let Some(r) = self.next.as_ref().or(self.rx.as_ref())
                && r.feed.is_link() != self.far()
            {
                self.open_feed();
            }
            self.try_direct(now);
            // The attempts so far, once a second too (the input's stats aren't free: the
            // loop turns every 2 ms with a feed).
            if let Some(r) = &self.rx {
                let st = r.feed.stats();
                self.screen.attempts(st.retries as u64);
                if !self.screen.wants_feed() {
                    // The cap reached: no more attempts until the feed is set again.
                    self.rx = None;
                    self.next = None;
                    self.trial = None;
                    self.video.reset();
                    self.audio.stop();
                }
            }
        }
    }

    fn flush_app(&mut self) {
        for e in self.screen.take_events() {
            self.push(Out::App(e));
        }
    }

    fn status(&mut self, now: Instant) {
        // Built once a second, or at once when the state or what is shown changes: not
        // every turn of the loop (500 a second with a feed), each with the input's stats.
        let due = self.last_status.as_ref().is_none_or(|(at, last)| {
            now.duration_since(*at) >= STATUS_EVERY
                || last.state != self.screen.state()
                || last.showing != self.screen.showing()
        });
        if !due {
            return;
        }
        while self
            .window
            .front()
            .is_some_and(|(t, _)| now.duration_since(*t) > Duration::from_secs(1))
        {
            self.window.pop_front();
        }
        let mut status = self.screen.status();
        let (shown, dropped, errors) = self.video.counts();
        self.stats.shown = shown;
        self.stats.dropped = dropped;
        self.stats.decode_errors = self.stats.decode_errors.max(errors);
        self.stats.fps = self.window.len() as f64;
        self.stats.bitrate_kbps =
            (self.window.iter().map(|(_, n)| *n).sum::<usize>() as f64 * 8.0 / 1000.0).round();
        let st = self.rx.as_ref().map(|r| r.feed.stats());
        self.keep_up(now, shown, st.as_ref());
        self.stats.decode_limit = Some(self.limit_stats());
        if let (Some(r), Some(st)) = (&self.rx, st) {
            self.stats.late = st.late as u64;
            self.stats.reconnects = st.reconnects as u64;
            self.stats.encrypted = st.encrypted;
            self.stats.site_trust = st.site_trust;
            self.stats.transport = st
                .via
                .iter()
                .max_by_key(|(_, n)| **n)
                .map(|(v, _)| v.clone())
                .unwrap_or_default();
            self.stats.sync = st.sync.as_ref().map(|y| SyncStats {
                group: y.group.clone(),
                mode: y.mode.to_owned(),
                delay_ms: y.delay_ms,
                late: y.late as u64,
            });
            let _ = &r.source;
        }
        status.stats = self.stats.clone();
        self.last_status = Some((now, status.clone()));
        self.push(Out::Screen(FromChild::Status { status }));
    }

    /// The decode limit set: the screen's setting where the site set one (it wins, as
    /// every other screen setting is the site's), else the app's; and whether it is the
    /// site's.
    fn decode_setting(&self) -> (DecodeLimit, bool) {
        let site = &self.screen.settings().decode_limit;
        match DecodeLimit::parse(site) {
            Some(d) if !site.is_empty() => (d, true),
            _ => (self.cfg.decode_limit, false),
        }
    }

    /// The limit the sender is asked to keep to now, and why: `none`, `site` or `set`
    /// (the app's), `auto` (a step the device took, or none yet).
    fn limit_now(&self) -> (Option<PictureLimit>, &'static str) {
        match self.decode_setting() {
            (DecodeLimit::Unlimited, _) => (None, "none"),
            (DecodeLimit::At(l), true) => (Some(l), "site"),
            (DecodeLimit::At(l), false) => (Some(l), "set"),
            (DecodeLimit::Auto, _) => (self.learned.map(|l| l.0), "auto"),
        }
    }

    /// The largest picture the screen shows, as received ([`keepup::screen_box`]).
    fn screen_box(&self) -> (u32, u32) {
        let [w, h] = self.stats.screen_size;
        keepup::screen_box((w, h), &self.screen.settings().view)
    }

    /// Each feed's sender asked for what it should be now: no more than the screen's
    /// size and the limit, its picture rate once the source's is known.
    fn apply_asks(&mut self) {
        let (screen, limit) = (self.screen_box(), self.limit_now().0);
        let trial = self.trial.as_mut().map(|t| &mut t.rx);
        for r in [self.rx.as_mut(), self.next.as_mut(), trial]
            .into_iter()
            .flatten()
        {
            let want = keepup::ask(screen, limit, r.src_fps);
            r.ask(want);
        }
    }

    /// The feed's picture rate as it says it: the source's while every picture is asked
    /// for (with one in N asked for, the sender says the lower rate).
    fn source_rate(&mut self, fps: f64) {
        let Some(r) = self.rx.as_mut() else { return };
        if r.asked.1.is_some() || r.src_fps.is_some_and(|f| (f - fps).abs() < 0.5) {
            return;
        }
        r.src_fps = Some(fps);
        self.apply_asks();
    }

    /// The step remembered for this decoder and codec (`auto`), asked for when it
    /// changed; before the first picture, the preferred codec's.
    fn refresh_learned(&mut self) {
        if self.decode_setting().0 != DecodeLimit::Auto {
            return;
        }
        let codec = self.codec.or(self.cfg.codecs.first().copied());
        let decoder = self.video.decoder_name();
        let found = codec.and_then(|c| self.memory.get(decoder.as_deref(), c.name()));
        if found != self.learned {
            self.learned = found;
            self.at_last_step = false;
            self.apply_asks();
        }
    }

    /// The steps forgotten (a reset, or `auto` set again or left): the screen's size
    /// asked for again, and the device judged from there.
    fn forget_steps(&mut self, why: &str) {
        if let Err(e) = self.memory.clear() {
            idn_open_protocol::log::log(&format!("player: decode.json: {e}"));
        }
        if self.learned.take().is_some() {
            idn_open_protocol::log::log(&format!("player: the decoder's limit forgotten ({why})"));
        }
        self.at_last_step = false;
        self.keepup.restart(Instant::now());
        self.apply_asks();
    }

    /// Whether the device keeps up with the feed (`auto`), judged each second from its
    /// counters: a step down when it doesn't, remembered for this decoder and codec. Only
    /// a feed playing whose sender can be asked is judged; another feed, none, or no
    /// Surface to show it on (nothing is decoded then) starts the judge again.
    fn keep_up(&mut self, now: Instant, shown: u64, st: Option<&InputStats>) {
        self.refresh_learned();
        let judged =
            self.decode_setting().0 == DecodeLimit::Auto && self.screen.state() == State::Playing;
        let watching = self
            .rx
            .as_ref()
            .filter(|r| judged && r.feed.asks() && r.source == self.screen.feed())
            .map(|r| r.id);
        let (Some(id), Some(st)) = (watching, st) else {
            self.keepup.restart(now);
            self.watched = 0;
            return;
        };
        if id != self.watched {
            self.keepup.restart(now);
            self.watched = id;
        }
        let load = self.video.load();
        let sample = keepup::Sample {
            received: self.coded_in,
            shown,
            late: load.late,
            overflows: load.overflows,
            waiting: load.waiting,
            net_trouble: (st.reconnects + st.hx_key_requests) as u64,
        };
        if let Some(why) = self.keepup.sample(now, sample) {
            self.step_down(&why);
        }
    }

    /// One step down for this decoder and codec, remembered and asked for.
    fn step_down(&mut self, why: &str) {
        let (Some(r), Some([w, h]), Some(codec)) = (&self.rx, self.stats.source_size, self.codec)
        else {
            return;
        };
        let Some(fps) = r.src_fps else { return };
        let current = self.learned.map(|l| l.0);
        let stream = keepup::Stream {
            lines: w.min(h),
            fps,
        };
        let Some(next) = keepup::next_step(&self.keepup.settings().steps, current, stream) else {
            if !std::mem::replace(&mut self.at_last_step, true) {
                idn_open_protocol::log::log(&format!(
                    "player: the decoder can't keep up ({why}), at its last step already"
                ));
            }
            return;
        };
        let since = idn_common::epoch::secs();
        let decoder = self.video.decoder_name().unwrap_or_default();
        if let Err(e) = self.memory.set(&decoder, codec.name(), next, since) {
            idn_open_protocol::log::log(&format!("player: decode.json: {e}"));
        }
        idn_open_protocol::log::log(&format!(
            "player: the decoder can't keep up ({why}): {next} from now on ({} {decoder})",
            codec.name()
        ));
        self.learned = Some((next, since));
        self.apply_asks();
    }

    /// The limit in force for the status: what, why, since when (a step: when it was
    /// taken, on this run or an earlier one).
    fn limit_stats(&mut self) -> DecodeLimitStats {
        let (limit, why) = self.limit_now();
        let changed = self
            .limit_said
            .is_none_or(|(l, w, _)| l != limit || w != why);
        if changed {
            self.limit_said = Some((limit, why, idn_common::epoch::secs()));
        }
        let since = match (why, self.learned) {
            ("auto", Some((_, s))) => s,
            _ => self.limit_said.map_or(0, |x| x.2),
        };
        DecodeLimitStats {
            limit: limit.map_or_else(|| "none".to_owned(), |l| l.to_string()),
            why: why.to_owned(),
            since,
        }
    }

    fn push(&self, o: Out) {
        let (q, cv) = &*self.out;
        let mut g = q.lock_ok();
        if g.len() >= MAX_OUT {
            // The oldest status goes first; else the oldest of anything.
            match g
                .iter()
                .position(|x| matches!(x, Out::Screen(FromChild::Status { .. })))
            {
                Some(i) => {
                    g.remove(i);
                }
                None => {
                    g.pop_front();
                }
            }
        }
        g.push_back(o);
        cv.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_display_proto::proto::Showing;
    use idn_open_protocol::input::VideoHeader;

    struct NoVideo;
    impl VideoOut for NoVideo {
        fn frame(&mut self, _: CompressedVideo) -> io::Result<()> {
            Ok(())
        }
        fn poll(&mut self) -> Option<((u32, u32), u16)> {
            None
        }
        fn rotate(&mut self, _: u16) {}
        fn reset(&mut self) {}
        fn counts(&self) -> (u64, u64, u64) {
            (0, 0, 0)
        }
    }
    struct NoAudio;
    impl AudioOut for NoAudio {
        fn block(&mut self, _: &[f32], _: u32, _: Option<i64>) {}
        fn stop(&mut self) {}
    }

    fn config() -> PlayerConfig {
        PlayerConfig {
            receiver_name: "TEST (Display)".into(),
            codecs: vec![Codec::Hevc, Codec::H264],
            discovery_server: None,
            secure: None,
            folders: vec![],
            surface: (1920, 1080),
            state_dir: None,
            fingerprint: String::new(),
            decode_limit: DecodeLimit::Auto,
            keepup: KeepUpSettings::default(),
        }
    }

    fn player() -> Player {
        Player::start(config(), Box::new(NoVideo), Box::new(NoAudio))
    }

    fn until(p: &Player, f: impl Fn(&Out) -> bool) -> Option<Out> {
        let end = Instant::now() + Duration::from_secs(5);
        while Instant::now() < end {
            if let Some(o) = p.next(Duration::from_millis(100))
                && f(&o)
            {
                return Some(o);
            }
        }
        None
    }

    #[test]
    fn a_new_player_is_idle_and_reports_its_status() {
        let p = player();
        let s = until(&p, |o| matches!(o, Out::Screen(FromChild::Status { .. })));
        let Some(Out::Screen(FromChild::Status { status })) = s else {
            panic!("no status")
        };
        assert_eq!(status.state, State::Idle);
        assert_eq!(status.showing, Showing::Black);
        assert_eq!(status.stats.screen_size, [1920, 1080]);
        // Automatic, no step taken: no limit but the screen's size.
        let d = status.stats.decode_limit.expect("decode_limit");
        assert_eq!((d.limit.as_str(), d.why.as_str()), ("none", "auto"));
        assert!(d.since > 0);
    }

    /// A decoder that shows one in `one_in` of the pictures it is given while it has a
    /// Surface, and lets all go without one.
    #[derive(Clone, Default)]
    struct OnSurface(Arc<Mutex<Decoder>>);
    #[derive(Default)]
    struct Decoder {
        surface: bool,
        one_in: u64,
        given: u64,
        shown: u64,
        new: bool,
        silent: bool,
    }
    impl VideoOut for OnSurface {
        fn frame(&mut self, _: CompressedVideo) -> io::Result<()> {
            let mut d = self.0.lock_ok();
            if d.surface {
                d.given += 1;
                if d.given.is_multiple_of(d.one_in) {
                    d.shown += 1;
                    d.new = true;
                }
            }
            Ok(())
        }
        fn poll(&mut self) -> Option<((u32, u32), u16)> {
            std::mem::take(&mut self.0.lock_ok().new).then_some(((1920, 1080), 0))
        }
        fn rotate(&mut self, _: u16) {}
        fn reset(&mut self) {}
        fn has_surface(&self) -> bool {
            self.0.lock_ok().surface
        }
        fn silent(&mut self) -> bool {
            std::mem::take(&mut self.0.lock_ok().silent)
        }
        fn counts(&self) -> (u64, u64, u64) {
            (self.0.lock_ok().shown, 0, 0)
        }
    }

    fn picture(n: i64) -> InputEvent {
        InputEvent::Compressed(CompressedVideo {
            header: VideoHeader {
                fourcc: Codec::H264.fourcc(),
                width: 1920,
                height: 1080,
                frame_rate_n: 60,
                frame_rate_d: 1,
                aspect_ratio: 16.0 / 9.0,
                field_id: 0,
                stream: 1,
                timecode: n,
                timestamp: 0,
                metadata: None,
            },
            codec: Codec::H264,
            keyframe: n % 60 == 0,
            data: Vec::new(),
            extra: Vec::new(),
            pts: n,
            dts: n,
            received: Instant::now(),
            present_at: None,
            present_site_us: None,
        })
    }

    /// A new feed that doesn't come says why while the one before it is still shown, each
    /// reason once; connected, it has none.
    #[test]
    fn a_change_of_feed_that_fails_says_why() {
        let source = "NOWHERE (Nothing)";
        let input = Input::open(InputConfig::new(source)).unwrap();
        let t0 = Instant::now();
        let mut rx = Rx::new(Feed::Lan(input), source.into(), (None, None), t0);
        let lost = |why: &str| InputEvent::State(ConnectionState::Lost(why.into()));
        assert_eq!(rx.note(&picture(1), t0), None);
        assert_eq!(rx.note(&lost("refused"), t0), Some("refused"));
        assert_eq!(rx.note(&lost("refused"), t0), None, "said already");
        let e = InputEvent::Error("not a site's".into());
        assert_eq!(rx.note(&e, t0), Some("not a site's"));
        assert_eq!(rx.trouble.as_deref(), Some("not a site's"));
        let at = "127.0.0.1:5961".parse().unwrap();
        let up = InputEvent::State(ConnectionState::Connected(at));
        assert_eq!(rx.note(&up, t0), None);
        assert_eq!(rx.trouble, None);
    }

    /// No channel chosen: none asked for, not every one.
    #[test]
    fn no_channel_chosen_asks_for_none() {
        let mut run = Run::new(
            config(),
            Box::new(NoVideo),
            Box::new(NoAudio),
            Default::default(),
        );
        let mut asked = |channels: &[u16]| {
            let mut s = idn_display_proto::proto::Settings::default();
            s.audio.channels = channels.to_vec();
            run.screen.set_settings(s);
            run.input_config("NOWHERE (Nothing)", None).audio_channels
        };
        assert_eq!(asked(&[]), Some(vec![]));
        assert_eq!(asked(&[3, 1, 3]), Some(vec![1, 3]));
    }

    /// The app in the background shows nothing of what it receives: that is no slow
    /// decoder, no step is taken however long it lasts, and the status says so.
    #[test]
    fn an_app_in_the_background_is_not_a_slow_decoder() {
        let source = "NOWHERE (Nothing)";
        let video = OnSurface::default();
        *video.0.lock_ok() = Decoder {
            surface: true,
            one_in: 1,
            ..Default::default()
        };
        let mut run = Run::new(
            config(),
            Box::new(video.clone()),
            Box::new(NoAudio),
            Default::default(),
        );
        run.screen.set_feed(source);
        let input = Input::open(InputConfig::new(source)).unwrap();
        let mut now = Instant::now();
        run.rx = Some(Rx::new(Feed::Lan(input), source.into(), (None, None), now));
        let mut n = 0;
        let mut play = |run: &mut Run, seconds: u64| {
            for _ in 0..seconds {
                now += Duration::from_secs(1);
                run.screen.surface(run.video.has_surface(), now);
                for _ in 0..60 {
                    run.handle(picture(n));
                    n += 1;
                }
                run.shown();
                run.status(now);
            }
            (run.screen.state(), run.learned.map(|l| l.0))
        };
        assert_eq!(play(&mut run, 40), (State::Playing, None));
        video.0.lock_ok().surface = false;
        assert_eq!(play(&mut run, 120), (State::Hidden, None));
        let said = run.last_status.as_ref().map(|(_, s)| (s.state, s.showing));
        assert_eq!(said, Some((State::Hidden, Showing::Black)));
        // Shown again: playing, and judged from there.
        video.0.lock_ok().surface = true;
        assert_eq!(play(&mut run, 40), (State::Playing, None));
        // (One that shows half of what it is given does step down.)
        video.0.lock_ok().one_in = 2;
        let (state, step) = play(&mut run, 40);
        assert_eq!(state, State::Playing);
        assert!(step.is_some());
    }

    /// A decoder gone silent is a feed lost until its next picture, and no slow decoder.
    #[test]
    fn a_silent_decoder_is_said_and_plays_again() {
        let source = "NOWHERE (Nothing)";
        let video = OnSurface::default();
        *video.0.lock_ok() = Decoder {
            surface: true,
            one_in: 1,
            ..Default::default()
        };
        let mut run = Run::new(
            config(),
            Box::new(video.clone()),
            Box::new(NoAudio),
            Default::default(),
        );
        run.screen.set_feed(source);
        let input = Input::open(InputConfig::new(source)).unwrap();
        let feed = Feed::Lan(input);
        run.rx = Some(Rx::new(feed, source.into(), (None, None), Instant::now()));
        run.handle(picture(0));
        run.shown();
        assert_eq!(run.screen.state(), State::Playing);
        video.0.lock_ok().silent = true;
        run.shown();
        assert_eq!(run.screen.state(), State::Lost);
        assert_eq!(run.learned, None);
        run.handle(picture(60));
        run.shown();
        assert_eq!(run.screen.state(), State::Playing);
    }

    #[test]
    fn the_sites_decode_limit_wins_over_the_apps() {
        let p = player();
        let settings = idn_display_proto::proto::Settings {
            decode_limit: "1080p60".into(),
            ..Default::default()
        };
        p.send(ToChild::Settings { settings });
        let s = until(&p, |o| {
            matches!(o, Out::Screen(FromChild::Status { status })
                if status.stats.decode_limit.as_ref().is_some_and(|d| d.why == "site"))
        });
        let Some(Out::Screen(FromChild::Status { status })) = s else {
            panic!("no status with the site's limit")
        };
        assert_eq!(status.stats.decode_limit.unwrap().limit, "1080p60");
    }

    #[test]
    fn identify_and_thumbnail_go_to_the_app() {
        let p = player();
        p.send(ToChild::Identify {
            lines: vec!["1".into(), "Lobby".into()],
            seconds: 5.0,
        });
        assert!(
            until(
                &p,
                |o| matches!(o, Out::App(AppEvent::Identify { seconds, .. }) if *seconds == 5.0)
            )
            .is_some()
        );
        p.send(ToChild::Thumbnail { id: 7, width: 320 });
        assert!(
            until(&p, |o| matches!(
                o,
                Out::App(AppEvent::Thumbnail { id: 7, width: 320 })
            ))
            .is_some()
        );
    }

    #[test]
    fn a_feed_that_is_not_there_is_connecting() {
        let p = player();
        p.send(ToChild::Feed {
            source: "NOWHERE (Nothing)".into(),
        });
        let s = until(
            &p,
            |o| matches!(o, Out::Screen(FromChild::Status { status }) if status.state != State::Idle),
        );
        let Some(Out::Screen(FromChild::Status { status })) = s else {
            panic!("no status")
        };
        assert!(matches!(status.state, State::Connecting | State::Lost));
    }
}
