//! The source: its newest picture for the screen, its sound for a sound card.

use idn_common::sync::LockOk as _;
use idn_open_protocol::color::{AlphaMode, ColorConfig, Transfer};
use idn_open_protocol::input::{ConnectionState, Input, InputConfig, InputEvent};
use idn_open_protocol::shq::Plane;
use idn_sound::delay::NetWait;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

mod aside;
mod card;
mod deep;
mod engine;
mod handlers;
use handlers::*;

/// A picture to show: its Y'CbCr planes, turned into RGB by the GPU as it draws (they
/// were converted to RGBA here first: 12% of a core at 1080p30 and twice the upload),
/// or RGBA where an HDR picture was tone-mapped (on the GPU, else on the CPU).
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub kind: Kind,
    /// When it came (a feed's; not a logo or a slide), for its age as it is shown.
    pub came: Option<crate::timing::Came>,
}

impl Picture {
    /// About how much memory it takes, here or on the GPU.
    fn bytes(&self) -> usize {
        let (w, h) = (self.width as usize, self.height as usize);
        match &self.kind {
            Kind::Planes { y, cb, cr, .. } => y.len() + cb.len() + cr.len(),
            Kind::Rgba(v) => v.len(),
            Kind::Gpu { chroma, .. } => w * h + 2 * chroma.0 as usize * chroma.1 as usize,
            Kind::GpuRgba(_) | Kind::GpuRgb10(_) => w * h * 4,
        }
    }
}

impl Drop for Picture {
    /// Its samples' memory goes back for the next picture's ([`Plane::recycle`]), shown or
    /// not (a 2160p picture tone-mapped here is 33 MB, made and freed each time).
    fn drop(&mut self) {
        let recycle = |v: &mut Vec<u8>| {
            Plane {
                width: 0,
                height: 0,
                data: std::mem::take(v),
            }
            .recycle();
        };
        match &mut self.kind {
            Kind::Rgba(v) => recycle(v),
            Kind::Planes { y, cb, cr, .. } => [y, cb, cr].into_iter().for_each(recycle),
            Kind::Gpu { .. } | Kind::GpuRgba(_) | Kind::GpuRgb10(_) => {}
        }
    }
}

pub enum Kind {
    /// Y, Cb, Cr (8 bits), the chroma planes' size, and how they become RGB.
    Planes {
        y: Vec<u8>,
        cb: Vec<u8>,
        cr: Vec<u8>,
        chroma: (u32, u32),
        rgb: ColorConfig,
    },
    /// `width * height * 4` bytes.
    Rgba(Vec<u8>),
    /// Y, Cb, Cr on the display's GPU, from a source on this machine (§E.27): copied into
    /// the textures there, never through this program's memory.
    Gpu {
        picture: idn_open_protocol::gpu::GpuPicture,
        chroma: (u32, u32),
        rgb: ColorConfig,
    },
    /// RGBA on the display's GPU: an HDR picture tone-mapped there, one that came on the
    /// GPU or one decoded on the CPU whose planes went up
    /// ([`idn_open_protocol::gpu::GpuToneMap`]: one plane, `width * 4` bytes a row, rows
    /// on 256 bytes).
    GpuRgba(idn_open_protocol::gpu::GpuPicture),
    /// The same in 10 bits a colour, a word a pixel as an `Rgb10a2Unorm` texture has it: a
    /// picture of 16 bits a sample, HDR or not (`deep.rs`).
    GpuRgb10(idn_open_protocol::gpu::GpuPicture),
}

/// HDR pictures tone-mapped on the display's GPU ([`GpuToneMap`]): those that come on the
/// GPU, and those decoded on the CPU (their planes uploaded), with the rule every
/// receiver's GPU work falls back by (as `idn_shq_gpu::OrCpu`): a picture too large for the
/// GPU's buffers tone-mapped on the CPU alone; any other failure, and every one is until
/// the GPU is tried again ([`idn_common::backoff::Retry`]).
/// Made at the first HDR picture. Never on a software GPU (llvmpipe, WARP): its shader runs
/// on the CPU's cores anyway, computing per pixel what the CPU's tone map looks up in
/// tables. `IDN_DISPLAY_GPU_TONEMAP=0`: on the CPU (to compare).
///
/// [`GpuToneMap`]: idn_open_protocol::gpu::GpuToneMap
struct ToneOnGpu {
    map: Option<idn_open_protocol::gpu::GpuToneMap>,
    /// Never on the GPU here.
    off: bool,
    /// Failures there, and when it is tried again.
    retry: idn_common::backoff::Retry,
    /// Tried again, and no picture made there since.
    trying: bool,
    /// Why it is off from the start, said at the first HDR picture.
    off_why: Option<&'static str>,
    too_large_said: bool,
    /// The device's errors not returned by the call they came of.
    errors: idn_open_protocol::gpu::ErrorSlot,
    /// What it makes now, for the log.
    about: deep::About,
}

impl ToneOnGpu {
    /// For a display whose GPU is a software one (`software`) or a real one.
    fn new(software: bool, errors: idn_open_protocol::gpu::ErrorSlot) -> ToneOnGpu {
        ToneOnGpu {
            map: None,
            off: software,
            retry: idn_common::backoff::Retry::of_gpu(),
            trying: false,
            off_why: software.then_some("a software GPU: the CPU's tables are quicker"),
            too_large_said: false,
            errors,
            about: deep::About::default(),
        }
    }

    /// `picture` (`w` × `h`, as `rgb` describes it, PQ or HLG), on the GPU, as RGBA there;
    /// `None`: this one is the CPU's.
    fn map(
        &mut self,
        hand: &idn_open_protocol::gpu::GpuHandIn,
        picture: &idn_open_protocol::gpu::GpuPicture,
        (w, h): (u32, u32),
        rgb: &ColorConfig,
    ) -> Option<idn_open_protocol::gpu::GpuPicture> {
        self.with(hand, |t| t.tone_map(hand, picture, w, h, rgb))
    }

    /// The same for a picture decoded on the CPU: its `planes` uploaded, then tone-mapped.
    fn map_planes(
        &mut self,
        hand: &idn_open_protocol::gpu::GpuHandIn,
        planes: &[idn_open_protocol::shq::Plane],
        (w, h): (u32, u32),
        rgb: &ColorConfig,
    ) -> Option<idn_open_protocol::gpu::GpuPicture> {
        self.with(hand, |t| t.tone_map_planes(hand, planes, w, h, rgb))
    }

    /// `run` on the tone map (made the first time), the fallback rule applied to its
    /// result.
    fn with(
        &mut self,
        hand: &idn_open_protocol::gpu::GpuHandIn,
        run: impl FnOnce(
            &mut idn_open_protocol::gpu::GpuToneMap,
        ) -> std::io::Result<idn_open_protocol::gpu::GpuPicture>,
    ) -> Option<idn_open_protocol::gpu::GpuPicture> {
        let what = self.about.what;
        if self.off {
            if let Some(why) = self.off_why.take() {
                idn_common::err_line!("idn-display: HDR tone-mapped on the CPU ({why})");
            }
            return None;
        }
        let now = Instant::now();
        if self.retry.off() {
            if !self.retry.due(now) {
                return None;
            }
            self.trying = true;
        }
        if self.map.is_none() {
            if !idn_common::switches::on("IDN_DISPLAY_GPU_TONEMAP") {
                idn_common::err_line!(
                    "idn-display: HDR tone-mapped on the CPU (IDN_DISPLAY_GPU_TONEMAP=0)"
                );
                self.off = true;
                return None;
            }
            match idn_open_protocol::gpu::GpuToneMap::new(hand) {
                Ok(mut t) => {
                    t.set_shoulder(deep::shoulder());
                    if !self.trying {
                        idn_common::err_line!("idn-display: {what} on the GPU");
                    }
                    self.map = Some(t);
                }
                Err(e) => {
                    self.failed(&format!("the GPU's shader: {e}"), now);
                    return None;
                }
            }
        }
        let run = run(self.map.as_mut()?).and_then(|p| match self.errors.lock_ok().take() {
            None => Ok(p),
            Some(e) => Err(std::io::Error::other(format!("GPU: {e}"))),
        });
        match run {
            Ok(p) => {
                if std::mem::take(&mut self.trying) {
                    idn_common::err_line!("idn-display: {what} on the GPU again");
                }
                Some(p)
            }
            Err(e) if e.kind() == std::io::ErrorKind::FileTooLarge => {
                if !self.too_large_said {
                    self.too_large_said = true;
                    idn_common::err_line!(
                        "idn-display: {what} on the CPU: pictures too large for the GPU ({e})"
                    );
                }
                None
            }
            // (A picture its planes don't describe: the CPU's checks have the last word.)
            Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => None,
            Err(e) => {
                self.failed(&e.to_string(), now);
                self.map = None;
                None
            }
        }
    }

    /// The GPU failed at `now`: on the CPU until it is tried again.
    fn failed(&mut self, why: &str, now: Instant) {
        self.trying = false;
        let next = match self.retry.failed(now) {
            Some(w) => format!(", the GPU tried again in {} s", w.as_secs_f64().round()),
            None => " from now".to_owned(),
        };
        let what = self.about.what;
        idn_common::err_line!("idn-display: {what} on the CPU{next} ({why})");
    }
}

/// The newest picture, waiting to be drawn (older ones not drawn are dropped: the screen
/// shows the latest, never a queue). A wall's pictures shown by time (§D.8.7) wait
/// instead in a queue of three, by moment, each for its refresh.
#[derive(Default)]
pub struct Latest {
    slot: Mutex<Option<Picture>>,
    ready: Condvar,
    timed: Mutex<crate::timing::Queue<Picture>>,
    /// Their places between the refreshes of a screen in step with the site clock.
    even: Mutex<crate::genlock::Even>,
}

impl Latest {
    pub fn put(&self, p: Picture) {
        *self.slot.lock_ok() = Some(p);
        self.ready.notify_all();
    }

    /// The newest picture not yet taken.
    pub fn take(&self) -> Option<Picture> {
        self.slot.lock_ok().take()
    }

    /// A picture to be shown at about `at` (handed over early, by time).
    pub fn put_timed(&self, at: Instant, p: Picture) {
        let at = self.even.lock_ok().moment(at);
        self.timed.lock_ok().push(at, p);
    }

    /// The refresh the screen is steered to and its period; `None`: it isn't steered.
    pub fn on_grid(&self, grid: Option<(Instant, Duration)>) {
        self.even.lock_ok().on(grid);
        self.timed.lock_ok().evened(grid.is_some());
    }

    /// The picture to draw now: the newest one put without a moment, as [`Latest::take`];
    /// else, with `due` (a refresh and the period), the one the queue gives for that refresh
    /// ([`Queue::take`](crate::timing::Queue::take)), with its moment. `None`: nothing new
    /// (what is on the screen stays).
    pub fn take_due(&self, due: Option<(Instant, Duration)>) -> Option<(Picture, Option<Instant>)> {
        if let Some(p) = self.take() {
            return Some((p, None));
        }
        let (refresh, period) = due?;
        let (at, p) = self.timed.lock_ok().take(refresh, period)?;
        Some((p, Some(at)))
    }

    /// The earliest moment of the pictures waiting by time.
    pub fn first_moment(&self) -> Option<Instant> {
        self.timed.lock_ok().first()
    }

    /// Of the pictures shown by time: refreshes that showed one again, and those never shown
    /// (a newer one was due by the same refresh, or three more were waiting).
    pub fn repeated_and_skipped(&self) -> (u64, u64) {
        let timed = self.timed.lock_ok();
        (timed.repeated, timed.skipped)
    }

    /// Waits up to `timeout` for a picture.
    #[cfg(target_os = "linux")]
    pub fn wait(&self, timeout: Duration) -> Option<Picture> {
        use idn_common::sync::CondvarOk as _;
        let g = self.slot.lock_ok();
        // A poisoned lock waits on rather than panicking.
        let (mut g, _) = self
            .ready
            .wait_timeout_while_ok(g, timeout, |p| p.is_none());
        g.take()
    }
}

/// The connection as the window sees it, for remote control (R.25): the input (once
/// open), and whether its source takes keyboard and mouse (`idn_input="true"`).
#[derive(Default)]
pub struct Link {
    pub input: Mutex<Option<Arc<Input>>>,
    /// The source takes keyboard and mouse, over a session with a site member or a linked
    /// computer (and `peer`, if given): a source's claim alone let anyone on the LAN
    /// announcing a screen be sent this keyboard.
    pub controllable: AtomicBool,
    /// The computer control is meant for (its key's fingerprint), if known.
    pub peer: Option<String>,
    /// Latency probes on their way (R.25 stage 2: Ctrl+Alt+P), when sent; and the round
    /// trips of those answered, in ms.
    pub probes: Mutex<std::collections::HashMap<u32, std::time::Instant>>,
    pub probe_ms: Mutex<Vec<f64>>,
    /// What the receiver has seen, for the display service's status (§D.8).
    pub seen: Mutex<Seen>,
    /// The sound: the source's channels on the card's first outputs and the gain (`None`:
    /// left and right, as they come).
    pub sound: Mutex<Option<(Vec<u16>, f32)>>,
    /// Whether the sound makes its group's pictures wait.
    pub hold: Mutex<Hold>,
    /// How long the network is waited for, for picture and sound.
    pub net_wait: Mutex<NetWait>,
}

/// Whether a wall's pictures wait until this screen's sound can be on time with them
/// (§D.8.7, `audio.hold_pictures`), and how much longer at most.
#[derive(Debug, Clone, Copy, Default)]
pub struct Hold {
    pub on: bool,
    pub max: Duration,
}

/// What a feed's receiver has seen (§D.8): its connection, its pictures.
#[derive(Debug, Clone, Default)]
pub struct Seen {
    /// Connected to the source (or to the one a routing source sent it to).
    pub connected: bool,
    /// Why it isn't, the last time it said.
    pub reason: String,
    /// The source a routing source sent it to (§1.8), until that connection is lost.
    pub routed_to: Option<String>,
    /// The last picture's arrival, and how many came.
    pub last_picture: Option<std::time::Instant>,
    pub pictures: u64,
    /// The last picture's size and the frame rate it gave.
    pub size: Option<(u32, u32)>,
    pub frame_rate: Option<f64>,
    /// It came on the GPU (handed over, or SpeedHQ reconstructed there).
    pub on_gpu: bool,
    /// How it came (`squic`, `quic`, `tcp`, …).
    pub via: &'static str,
    /// Pictures that came but couldn't be shown: HDR on the GPU that could be neither
    /// tone-mapped there nor read back.
    pub unshown: u64,
    /// Pictures left out because the ones before took too long to be made ready to draw.
    pub left_out: u64,
    /// How the sound plays on the card, about once a second while sound comes.
    pub sound: Option<idn_display_proto::proto::SoundStats>,
    /// The sound card, when one is asked for: open, or why not.
    pub sound_card: Option<idn_display_proto::proto::SoundCardStats>,
    /// How long pictures wait for their moment.
    pub waits: Option<crate::together::Waits>,
}

/// What to receive and where its sound goes.
pub struct Config {
    /// The source, `HOST (name)` or `address:port`.
    pub source: String,
    /// This display's name as the source sees it.
    pub receiver_name: String,
    /// Play its sound on this sound card (`Some("")`: the default).
    pub audio: Option<String>,
    pub secure: Option<idn_open_protocol::secure::SecureConfig>,
    pub discovery_server: Option<String>,
    /// Look for a source the Discovery Server doesn't have on the local network
    /// ([`InputConfig::mdns_fallback`](idn_open_protocol::input::InputConfig::mdns_fallback)).
    pub mdns_fallback: idn_open_protocol::input::MdnsFallback,
    /// The display's GPU, for pictures handed over GPU to GPU (§E.27).
    pub gpu: Option<idn_open_protocol::gpu::GpuHandIn>,
    /// That GPU is a software one (llvmpipe, WARP): HDR pictures tone-mapped on the CPU.
    pub gpu_software: bool,
    /// What that GPU's device reports as failed: its work here goes to the CPU then.
    pub gpu_errors: idn_open_protocol::gpu::ErrorSlot,
    /// For games (R.25 stage 2): this thread at real-time priority, the fewest pictures
    /// waiting.
    pub game: bool,
    /// Presented in step with the other screens of a video wall (`sync/1`, §E.14).
    pub sync: Option<idn_open_protocol::sync::SyncConfig>,
    /// Synced pictures shown by time (§D.8.7): handed over this early and put with their
    /// moment ([`Latest::put_timed`]), each shown at its refresh. `None`: handed over at
    /// their moment and shown as they come. An unsynced feed's too, by the delay it shares
    /// with its sound ([`crate::together`]).
    pub lead: Option<Duration>,
}

/// Receives until `stop`, handing pictures to `latest` and calling `woken` for each
/// (the window's event loop draws then).
pub fn run(
    cfg: Config,
    latest: Arc<Latest>,
    link: Arc<Link>,
    stop: Arc<AtomicBool>,
    woken: impl Fn() + Send + 'static,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("idn-display-in".into())
        .spawn(move || receive(&cfg, &latest, &link, &stop, &woken))
        .expect("a thread")
}

/// The receiving thread: the input opened (tried again while it can't be), its sound on
/// the card, then its events until `stop`.
fn receive(
    cfg: &Config,
    latest: &Arc<Latest>,
    link: &Arc<Link>,
    stop: &Arc<AtomicBool>,
    woken: &impl Fn(),
) {
    // (Its sound goes to the card's playing end, resampled, on this thread.)
    idn_common::rt::flush_denormals();
    let sound = link.sound.lock_ok().clone();
    let mut asked = channels_asked(cfg.audio.is_some(), sound.as_ref());
    let make = || input_config(cfg, &asked);
    // Tried again while it can't open (the screen said "connecting" for ever
    // with this thread gone).
    let failed = |e: &std::io::Error| link.seen.lock_ok().reason = e.to_string();
    let Some(input) = open_kept(&cfg.source, make, stop, failed) else {
        return;
    };
    let input = Arc::new(input);
    *link.input.lock_ok() = Some(input.clone());
    if cfg.game && !idn_common::rt::audio_this_thread() {
        idn_common::err_line!(
            "idn-display: no real-time priority here (an rtprio limit or RealtimeKit)"
        );
    }
    // The sound card, opened (and again: an HDMI output or a USB card there late).
    let card = card::Card::keep(&cfg.audio, link);
    // When the sound's figures were last put in what was seen, and when the last
    // sound block came.
    let mut sound_said: Option<std::time::Instant> = None;
    let mut sound_last: Option<std::time::Instant> = None;
    // (An error from before this receiver isn't its work's.)
    cfg.gpu_errors.lock_ok().take();
    // The pictures are made ready to draw on a thread of their own: the sound goes by this
    // one, and never waits for them.
    let making = Making {
        source: cfg.source.clone(),
        gpu: cfg.gpu.clone(),
        gpu_software: cfg.gpu_software,
        gpu_errors: cfg.gpu_errors.clone(),
        game: cfg.game,
        link: link.clone(),
    };
    let waker = input.clone();
    let mut pics = pictures_aside(making, move || waker.wake()).expect("a thread");
    let mut left_out = 0;
    let mut engine = engine::Engine::new(cfg);
    while !stop.load(Ordering::Relaxed) {
        if let Some(i) = input.take_identify() {
            identify(&cfg.source, i);
        }
        // The sound stopped (the pictures may go on): its figures are no longer
        // said (§D.8.7: only while it plays).
        if sound_stopped(sound_last, std::time::Instant::now()) {
            sound_last = None;
            sound_said = None;
            link.seen.lock_ok().sound = None;
            // (Nor does the group wait for it any more.)
            input.set_sync_sound(None);
            engine.sound_gone();
        }
        // Other channels chosen, or the card closed or opened: asked for from now on.
        let want = channels_asked(
            card.as_ref().is_some_and(|c| c.wanted()),
            link.sound.lock_ok().as_ref(),
        );
        if want != asked {
            input.set_audio_channels(want.clone());
            asked = want;
        }
        // The pictures that are ready by now.
        while let Some(made) = pics.ready(std::time::Instant::now()) {
            // SpeedHQ made on the GPU from now on, or by the input's own decoder.
            if let Some(on) = made.coefficients {
                input.set_coefficients(on);
            }
            if let Some(ready) = made.ready {
                on_ready(ready, cfg, &mut engine, latest, woken);
            }
        }
        if pics.left_out() != left_out {
            left_out = pics.left_out();
            link.seen.lock_ok().left_out = left_out;
        }
        // The pictures whose moment has come, and when the next one's does.
        engine.say(&cfg.source);
        engine.tell(link);
        engine.follow_wait(link);
        let wait = engine.hand_over(latest, woken);
        let event = input.recv(wait);
        engine.awake();
        match event {
            Some(InputEvent::Video(v)) => {
                pics.put(v, std::time::Instant::now());
            }
            // The source's capabilities: whether it takes keyboard and mouse.
            Some(InputEvent::Metadata { xml, .. }) if xml.contains("ndi_capabilities") => {
                on_capabilities(&xml, &input, link);
            }
            // A latency probe's answer (R.25 stage 2): its round trip.
            Some(InputEvent::Metadata { xml, .. })
                if let Some(id) = idn_open_protocol::remote::probe_of(&xml) =>
            {
                if let Some(t) = link.probes.lock_ok().remove(&id) {
                    link.probe_ms
                        .lock_ok()
                        .push(t.elapsed().as_secs_f64() * 1e3);
                }
            }
            Some(InputEvent::State(st)) => {
                if matches!(st, ConnectionState::Connected(_)) {
                    engine.connected();
                }
                on_state(st, link);
            }
            Some(InputEvent::Audio(a)) => {
                if engine.sound(&a, card.as_ref(), &input, link, &mut sound_said) {
                    sound_last = Some(std::time::Instant::now());
                }
            }
            _ => {}
        }
    }
}

/// Until when the screens show the machine's name for a request, and whether one is on
/// its way to the display service: one at a time, whichever screen's source asked.
static IDENTIFY: Mutex<(Option<std::time::Instant>, bool)> = Mutex::new((None, false));

/// `from` asks this display to identify itself (`identify/1`, §E.29.4): the machine's
/// name on every screen for the request's seconds, through the display service (the
/// same card as the Site Manager's "identify"; nothing when it doesn't run). A request
/// while one is on its way, or within what the screens show already, adds none. Never
/// a tone: a display's sound, if any, is the source's. Never blocks the caller.
pub fn identify(from: &str, i: idn_open_protocol::ext::Identify) {
    let secs = u64::from(i.seconds);
    let end = std::time::Instant::now() + Duration::from_secs(secs);
    {
        let mut g = IDENTIFY.lock_ok();
        if g.1 || g.0.is_some_and(|u| u >= end) {
            return;
        }
        *g = (Some(end), true);
    }
    idn_common::err_line!("idn-display: asked to identify this display by {from}: {secs} s");
    let spawned = std::thread::Builder::new()
        .name("idn-display-identify".into())
        .spawn(move || {
            idn_common::screens::identify(secs);
            IDENTIFY.lock_ok().1 = false;
        });
    if spawned.is_err() {
        *IDENTIFY.lock_ok() = (None, false);
    }
}

/// The input `make` gives for `source`, opened: tried again while it fails, until it opens
/// or `stop` ([`idn_open_protocol::input::Reopen`]). Why is said once; `failed` hears every
/// failure. `None` once stopped.
pub(crate) fn open_kept(
    source: &str,
    make: impl Fn() -> InputConfig,
    stop: &AtomicBool,
    mut failed: impl FnMut(&std::io::Error),
) -> Option<Input> {
    let stopped = || stop.load(Ordering::Relaxed);
    let (input, said) = idn_open_protocol::input::open_kept(make, stopped, |e, say| {
        if say {
            idn_common::err_line!("idn-display: {source}: {e} (trying again)");
        }
        failed(e);
    })?;
    if said {
        idn_common::err_line!("idn-display: {source}: opened");
    }
    Some(input)
}

/// The source's channels to receive (`channels/1`, §E.21): none without a sound card,
/// else those played, once each (left and right, 0 and 1, when none were chosen). A
/// 64-channel desk source then sends a screen the two it plays, not all 64.
fn channels_asked(card: bool, sound: Option<&(Vec<u16>, f32)>) -> Option<Vec<u16>> {
    if !card {
        return Some(Vec::new());
    }
    let mut p = sound.map_or_else(|| vec![0, 1], |(chosen, _)| chosen.clone());
    p.sort_unstable();
    p.dedup();
    Some(p)
}

/// Where the source's channel `c` is in a block holding `have` (`None`: every channel,
/// in order); `None` when the block hasn't it.
fn block_index(c: u16, have: Option<&[u16]>) -> Option<usize> {
    match have {
        Some(h) => h.iter().position(|&x| x == c),
        None => Some(c as usize),
    }
}

/// How long without a sound block before the sound counts as stopped and its figures
/// leave the status (§D.8.7): well over a block's time, and over the 1 s they are said at.
const SOUND_GONE: Duration = Duration::from_secs(2);

/// The sound stopped by `now`: a block came once (`last_block`), none since for
/// [`SOUND_GONE`].
fn sound_stopped(last_block: Option<Instant>, now: Instant) -> bool {
    last_block.is_some_and(|t| now.saturating_duration_since(t) >= SOUND_GONE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_route_is_forgotten_when_the_connection_is_lost() {
        use idn_open_protocol::input::ConnectionState as C;
        let link = Link::default();
        let to = || link.seen.lock_ok().routed_to.clone();
        let addr = "192.0.2.1:5961".parse().unwrap();
        on_state(
            C::Routed {
                name: "CAM-2 (Camera)".into(),
                addr,
            },
            &link,
        );
        // Said right after it, as to any source: the route stays.
        on_state(C::Connected(addr), &link);
        assert_eq!(to().as_deref(), Some("CAM-2 (Camera)"));
        on_state(C::Lost("closed".into()), &link);
        assert_eq!(to(), None);
        // Reached again with no routing source between.
        on_state(C::Connected(addr), &link);
        assert_eq!(to(), None);
    }

    /// The sound's figures go about 2 s after its last block (they stayed for the rest of
    /// the feed).
    #[test]
    fn the_sound_counts_as_stopped_2_s_after_its_last_block() {
        let t = Instant::now();
        assert!(
            !sound_stopped(None, t + Duration::from_secs(60)),
            "never came"
        );
        assert!(!sound_stopped(Some(t), t));
        assert!(!sound_stopped(Some(t), t + Duration::from_millis(1_900)));
        assert!(sound_stopped(Some(t), t + SOUND_GONE));
        // A block after the moment asked about: not stopped.
        assert!(!sound_stopped(Some(t + Duration::from_secs(1)), t));
    }

    #[test]
    fn only_the_channels_played_are_asked_for() {
        // No sound card: no sound at all.
        assert_eq!(channels_asked(false, None), Some(vec![]));
        assert_eq!(channels_asked(false, Some(&(vec![3], 1.0))), Some(vec![]));
        // A card and nothing chosen: left and right.
        assert_eq!(channels_asked(true, None), Some(vec![0, 1]));
        // The chosen ones, once each.
        assert_eq!(
            channels_asked(true, Some(&(vec![9, 4, 9], 1.0))),
            Some(vec![4, 9])
        );
        // Asked for 4 and 9: the block holds them in that order.
        assert_eq!(block_index(9, Some(&[4, 9])), Some(1));
        assert_eq!(block_index(4, Some(&[4, 9])), Some(0));
        assert_eq!(block_index(5, Some(&[4, 9])), None);
        // A source that sends everything (NDI).
        assert_eq!(block_index(9, None), Some(9));
    }
}
