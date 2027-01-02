//! The feed received and played: an IDN input asking for H.264/HEVC (§E.18.2), its
//! access units to the hardware decoder at their moments (`sync/1` on a wall, §E.14), its
//! sound to the output, and the screen's state and figures kept as it goes. A new feed is
//! received beside the old one, which stays on the screen until the new one's first
//! picture (idn-display.md §D.8.2). A device in its site by the link alone receives
//! the feed off-site instead, from the Site Manager's gateway ([`crate::offsite`]).

use crate::clock::mono_ns;
use crate::decode_queue::{Ready, When};
use crate::engine::{Block, Engine, Now};
use crate::keepup::{DecoderLoad, KeepUp, KeepUpSettings, Memory};
use crate::offsite::{Offsite, Watch};
use crate::screen::{AppEvent, Screen};
use idn_audio::timed::TimedIn;
use idn_common::sync::LockOk as _;
use idn_display_proto::proto::{
    DecodeLimit, FromChild, PictureLimit, State, Stats, Status, ToChild,
};
use idn_open_protocol::codec::Codec;
use idn_open_protocol::input::{AudioIn, CompressedVideo, ConnectionState, Input, InputEvent};
use idn_open_protocol::secure::SecureConfig;
use idn_sound::together::Settings;
use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

mod feeds;
mod limits;
mod status;
use feeds::same_site;

/// Where decoded pictures go: the hardware decoder on the app's Surface.
pub trait VideoOut: Send {
    /// One access unit, in order from a keyframe, its picture shown `at` (a stamped one
    /// [`follow`](Self::follow)'s delay after its stamp).
    fn frame(&mut self, v: CompressedVideo, at: When) -> io::Result<()>;
    /// Stamped pictures are shown `delay_ns` after their stamps from now on.
    fn follow(&mut self, delay_ns: i64) {
        let _ = delay_ns;
    }
    /// The stamped pictures decoded since this was last asked.
    fn ready(&mut self) -> Vec<Ready> {
        Vec::new()
    }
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
    /// Where the feed's sound goes in to be played by its numbers, the output starting for
    /// it; what went in before is let go. Never waits for the device. `None`: there is no
    /// output.
    fn open(&mut self) -> Option<TimedIn>;
    /// No more sound for now (the feed stopped or changed).
    fn stop(&mut self);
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
    /// Whether a name it doesn't have is looked for on the local network too.
    pub mdns_fallback: idn_open_protocol::input::MdnsFallback,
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
    /// How picture and sound are kept together ([`crate::engine`]).
    pub together: Settings,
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

/// How long a new feed may take to give its first picture before the old one is let go
/// anyway (the fallback then follows as for a lost feed).
const SWITCH_WAIT: Duration = Duration::from_secs(10);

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

/// What a feed's sender is asked for: the largest picture, one picture in N.
type Ask = (Option<(u32, u32)>, Option<u32>);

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

struct Run {
    cfg: PlayerConfig,
    video: Box<dyn VideoOut>,
    audio: Box<dyn AudioOut>,
    /// Picture and sound by one delay.
    engine: Engine,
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
            engine: Engine::new(cfg.together),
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
            self.engine.sleeps(wait, &Now::read());
            let came = cmds.recv_timeout(wait);
            self.engine.awake(&Now::read());
            match came {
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
        self.let_go();
    }

    /// No sound for now: the feed stopped, or its sound did.
    fn quiet(&mut self) {
        self.audio.stop();
        self.engine.stopped();
    }

    /// The feed on the screen goes: its decoder and its sound, and what was learned of it.
    fn let_go(&mut self) {
        self.video.reset();
        self.quiet();
        self.engine.new_feed();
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
                    self.let_go();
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
                self.let_go();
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
        self.together();
        self.shown();
    }

    /// The delay picture and sound share now, told to the decoder's side, with what the
    /// pictures that came out of it say.
    fn together(&mut self) {
        let now = Now::read();
        let wait = self.screen.settings().audio.network_wait();
        self.engine.set_net_wait(wait, &now);
        for r in self.video.ready() {
            self.engine.ready(&r, &now);
        }
        self.video.follow(self.engine.follow(&now));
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
                if let Err(e) = self.picture(v) {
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
                    self.quiet();
                    self.screen.lost(&reason);
                }
                // Reaching it again after it played: gone meanwhile.
                ConnectionState::Connecting if self.comes() => {
                    self.quiet();
                    self.screen.lost("reconnecting");
                }
                ConnectionState::Connected(_) => self.engine.connected(),
                _ => {}
            },
            // A decoded picture never comes (nothing is decoded in the input); the rest
            // is for logs.
            _ => {}
        }
    }

    /// A picture for the decoder. On a wall the wall's moment is its time; else its stamp
    /// and the delay it shares with its sound.
    fn picture(&mut self, v: CompressedVideo) -> io::Result<()> {
        let at = match v.present_at {
            Some(at) => When::At(mono_ns(at)),
            None => {
                let came = mono_ns(v.received);
                When::stamped(self.engine.picture(&v, came, &Now::read()), came)
            }
        };
        self.video.frame(v, at)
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
        let gain = s.audio.gain();
        let audio = &mut self.audio;
        self.engine
            .sound(&Block::of(a), &picked, gain, &Now::read(), || audio.open());
    }
}

#[cfg(test)]
mod tests;
