//! A screen of the display service (idn-display.md §D.8): `idn-display --commands
//! --screen N` takes its feed, settings, identify and thumbnail requests as JSON lines on
//! its standard input ([`ToChild`]) and reports its screen, status and thumbnails on its
//! standard output ([`FromChild`]). A feed is changed without a gap: the new feed is
//! received beside the one shown, which stays on the screen until the new one's first
//! picture (or the fallback); the process and its window stay.

use crate::proto::{FromChild, ScreenInfo, Settings, Showing, State, Status, ToChild};
use crate::receive::{self, Latest, Link};
use crate::render::Mode;
use crate::timing::{self, Target};
use crate::{App, Wake};
use idn_common::backoff::Backoff;
use idn_common::sync::LockOk as _;
use idn_display_proto::fallback;
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

mod tick;
use tick::*;

/// The test pattern's place among the stills (no file has this name).
const TEST_PATTERN: &str = "\u{0}test-pattern";
/// How often a slideshow's folder with no pictures is listed again.
const EMPTY_SLIDES_EVERY: Duration = Duration::from_secs(2);
/// How long a logo or slide being read counts as shown (what was on the screen stays
/// meanwhile); after it the screen is black, and said to be.
const STILL_WAIT: Duration = Duration::from_secs(2);
/// The waits between looks for this machine's Node, when it was away at the start.
pub(crate) const NODE_AGAIN: Duration = Duration::from_secs(5);
pub(crate) const NODE_AGAIN_MOST: Duration = Duration::from_secs(30);
/// The waits before a receiver whose thread ended by itself is started again.
const RX_AGAIN: Duration = Duration::from_secs(1);
const RX_AGAIN_MOST: Duration = Duration::from_secs(30);

/// One feed being received.
struct Rx {
    thread: Option<std::thread::JoinHandle<()>>,
    stop: Arc<AtomicBool>,
    latest: Arc<Latest>,
    link: Arc<Link>,
    /// What it was started with: the source, the sound card, the sync group.
    with: (String, Option<String>, Option<String>),
    /// Its pictures are shown by time (on a screen whose refreshes are read, §D.8.7), and
    /// how they met their moments.
    by_time: bool,
    timing: timing::Timing,
    /// How old its pictures are as they are shown.
    ages: timing::ShownAges,
}

impl Rx {
    /// Stops it; the thread is waited for elsewhere (its input's close takes a moment, and
    /// the window must not wait).
    fn stop(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            std::thread::spawn(move || {
                let _ = t.join();
            });
        }
    }

    /// Its thread ended though nobody stopped it (a panic in it).
    fn dead(&self) -> bool {
        !self.stop.load(Ordering::Relaxed) && self.thread.as_ref().is_some_and(|t| t.is_finished())
    }

    fn input_stats(&self) -> Option<idn_open_protocol::input::InputStats> {
        self.link.input.lock_ok().as_ref().map(|i| i.stats())
    }
}

/// The screen's side of the service: what it was told and what it has seen.
pub struct Child {
    pub settings: Settings,
    feed: String,
    /// The feed shown, and a new one connecting to take its place.
    shown: Option<Rx>,
    next: Option<Rx>,
    /// Since when the feed's pictures are missing, whether it played, whether the
    /// reconnect cap was reached.
    track: fallback::Track,
    /// The state and what is shown, since when.
    state: (State, Showing),
    state_since: Instant,
    /// When the fallback began (the slideshow counts from it), and the still shown.
    fallback_since: Option<Instant>,
    still: Option<PathBuf>,
    /// The renderer holds it (else black is shown).
    still_ok: bool,
    /// Set on the renderer again though it is the same (the settings changed).
    still_again: bool,
    /// Since when a still is being read with none to show meanwhile.
    still_wait: Option<Instant>,
    slides: Vec<PathBuf>,
    /// When the slideshow's folder was last listed.
    slides_at: Option<Instant>,
    /// The logo and slides read so far, and the reading of others.
    stills: crate::still::Kept,
    /// When a receiver that ended by itself is started again, and the waits between.
    rx_again: Option<Instant>,
    rx_waits: Backoff,
    identify_until: Option<Instant>,
    /// A thumbnail on its way back from the GPU, answered at a tick once it is.
    thumb: Option<crate::render::ThumbRead>,
    /// The test pattern is up (`test_pattern`).
    test: bool,
    /// Pictures put on the screen.
    shown_count: u64,
    /// The picture just taken by time: its moment, the refresh it was meant for and the
    /// period (where it landed is counted once it is drawn).
    planned: Option<(Instant, Instant, Duration)>,
    /// The last status line sent, and when; the counters a second ago (rates).
    said: String,
    said_at: Instant,
    rate_at: (Instant, u64, u64),
    rates: (f64, f64),
}

impl Default for Child {
    fn default() -> Self {
        Child {
            settings: Settings::default(),
            feed: String::new(),
            shown: None,
            next: None,
            track: fallback::Track::default(),
            state: (State::Idle, Showing::Black),
            state_since: Instant::now(),
            fallback_since: None,
            still: None,
            still_ok: false,
            still_again: false,
            still_wait: None,
            slides: Vec::new(),
            slides_at: None,
            stills: crate::still::Kept::default(),
            rx_again: None,
            rx_waits: Backoff::new(RX_AGAIN, RX_AGAIN_MOST),
            identify_until: None,
            thumb: None,
            test: false,
            shown_count: 0,
            planned: None,
            said: String::new(),
            said_at: Instant::now(),
            rate_at: (Instant::now(), 0, 0),
            rates: (0.0, 0.0),
        }
    }
}

impl Child {
    /// A still is being read, for less than [`STILL_WAIT`]: what was shown stays.
    fn still_coming(&self, now: Instant) -> bool {
        self.still_wait
            .is_some_and(|t| now.duration_since(t) < STILL_WAIT)
    }

    /// The receiver the status follows: a new feed connecting, else the one shown (also
    /// while the same feed is received again for a new sound card or wall group, which
    /// is no loss).
    fn followed(&self) -> Option<&Rx> {
        match (&self.next, &self.shown) {
            (Some(n), Some(s)) if n.with.0 == s.with.0 => Some(s),
            (Some(n), _) => Some(n),
            (None, s) => s.as_ref(),
        }
    }
}

/// Whether the sound makes its group's pictures wait, and how long at most (`audio`).
fn hold_of(s: &Settings) -> receive::Hold {
    receive::Hold {
        on: s.audio.hold_pictures,
        max: Duration::from_millis(s.audio.hold_max_ms.into()),
    }
}

/// Thumbnail `id`'s answer: the picture as a JPEG, or why not.
fn thumbnail_answer(id: u64, got: Result<(u32, u32, Vec<u8>), String>) -> FromChild {
    match got {
        Ok((w, h, rgba)) => FromChild::Thumbnail {
            id,
            jpeg: idn_common::text::base64(idn_common::jpeg::encode_rgba(
                w as usize, h as usize, &rgba, 80,
            )),
            error: None,
        },
        Err(e) => FromChild::Thumbnail {
            id,
            jpeg: String::new(),
            error: Some(e),
        },
    }
}

/// A line to the service.
pub fn say(m: &FromChild) {
    if let Ok(line) = serde_json::to_string(m) {
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
    }
}

/// Reads the service's lines into the event loop; its end (the service gone) ends this
/// process, through the event loop (out after 10 s regardless).
pub fn read_stdin(proxy: crate::Waker) {
    std::thread::spawn(move || {
        use std::io::BufRead as _;
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            match serde_json::from_str::<ToChild>(&line) {
                Ok(c) => {
                    if proxy.send_event(Wake::Command(Box::new(c))).is_err() {
                        break;
                    }
                }
                Err(e) => idn_common::err_line!("idn-display: a command not understood ({e})"),
            }
        }
        if proxy.send_event(Wake::Quit).is_ok() {
            std::thread::sleep(Duration::from_secs(10));
        }
        idn_common::log::exit(0);
    });
}

/// Looks for this machine's Node until it answers (it was away, restarted or updated, when
/// this process started: without it a protected feed was tried for ever), then hands it to
/// the event loop. Not with `IDN_NODE=off`.
pub fn find_node(proxy: crate::Waker) {
    if idn_common::switches::value("IDN_NODE").is_some_and(|v| idn_common::switches::says_off(&v)) {
        return;
    }
    let started = std::thread::Builder::new()
        .name("idn-display-node".into())
        .spawn(move || {
            let mut waits = Backoff::new(NODE_AGAIN, NODE_AGAIN_MOST);
            loop {
                std::thread::sleep(waits.next());
                if let Ok(n) = idn_open_protocol::node::Node::connect("idn-display") {
                    idn_common::err_line!(
                        "idn-display: this computer's IDN Node answers: the site's keys from now on"
                    );
                    let _ = proxy.send_event(Wake::Node(Box::new(n)));
                    return;
                }
            }
        });
    if let Err(e) = started {
        idn_common::err_line!("idn-display: the IDN Node isn't looked for ({e})");
    }
}

/// Wakes the event loop four times a second (the status, the fallback's timing, the
/// slides).
pub fn start_ticker(proxy: crate::Waker) {
    std::thread::spawn(move || {
        while proxy.send_event(Wake::Tick).is_ok() {
            std::thread::sleep(Duration::from_millis(250));
        }
    });
}

/// The screen as `--list-screens` and the service's state give it.
pub fn screen_info(m: &winit::monitor::MonitorHandle) -> ScreenInfo {
    let (s, p) = (m.size(), m.position());
    ScreenInfo {
        name: m.name().unwrap_or_default(),
        width: s.width,
        height: s.height,
        refresh_hz: m
            .refresh_rate_millihertz()
            .map_or(0.0, |r| (r as f64 / 10.0).round() / 100.0),
        x: p.x,
        y: p.y,
        modes: modes_of(m),
    }
}

/// The modes a screen offers, largest and fastest first, each once (at most 64).
pub fn modes_of(m: &winit::monitor::MonitorHandle) -> Vec<crate::proto::ScreenMode> {
    let mut l: Vec<(u32, u32, u32)> = m
        .video_modes()
        .map(|v| (v.size().width, v.size().height, v.refresh_rate_millihertz()))
        .collect();
    l.sort_by(|a, b| b.cmp(a));
    l.dedup();
    l.truncate(64);
    l.into_iter()
        .map(|(w, h, r)| crate::proto::ScreenMode {
            width: w,
            height: h,
            refresh_hz: (r as f64 / 10.0).round() / 100.0,
        })
        .collect()
}

impl App {
    /// A command from the service.
    pub(crate) fn on_command(&mut self, c: ToChild) {
        match c {
            ToChild::Feed { source } => self.set_feed(source),
            ToChild::Settings { settings } => self.set_settings(settings),
            ToChild::Identify { lines, seconds } => {
                let Some(r) = &mut self.renderer else { return };
                let (sw, sh) = r.size();
                // A quarter of the screen's size (at most 960 wide), drawn sharp.
                let w = (sw / 4).clamp(64, 960);
                let h = (w as u64 * sh as u64 / sw.max(1) as u64).max(36) as u32;
                let rgba = crate::still::identify(&lines, w as usize, h as usize);
                r.set_overlay(Some((w, h, &rgba)));
                if let Some(ch) = &mut self.cmd {
                    ch.identify_until =
                        Some(Instant::now() + Duration::from_secs_f64(seconds.clamp(0.5, 600.0)));
                }
                self.redraw();
            }
            ToChild::TestPattern { on } => {
                if let Some(ch) = &mut self.cmd {
                    ch.test = on;
                }
                self.redraw();
            }
            ToChild::Thumbnail { id, width } => {
                // Drawn now, answered at a tick once back from the GPU (
                // the event loop waited for it).
                let busy = self.cmd.as_ref().is_some_and(|ch| ch.thumb.is_some());
                let started = match (self.renderer.as_mut(), &mut self.cmd) {
                    (Some(_), _) if busy => Err("a thumbnail is being taken: try again".into()),
                    (Some(r), Some(ch)) => r.thumbnail(id, width).map(|t| ch.thumb = Some(t)),
                    _ => Err("the screen isn't up yet".into()),
                };
                if let Err(e) = started {
                    say(&thumbnail_answer(id, Err(e)));
                }
            }
        }
    }

    fn redraw(&self) {
        match &self.window {
            Some(w) => w.request_redraw(),
            // Drawn by the KMS loop.
            None => self.dirty.set(true),
        }
    }

    /// What the feed is received with: the sound card and the sync group (a wall's).
    fn feed_with(&self, source: &str) -> (String, Option<String>, Option<String>) {
        let s = self.cmd.as_ref().map(|c| &c.settings);
        let audio = s.and_then(|s| s.audio.device.clone());
        let group = s
            .and_then(|s| s.view.wall.as_ref())
            .map(|w| crate::view::sync_group(w, source));
        (source.to_owned(), audio, group)
    }

    /// Starts receiving `with`.
    fn start_rx(&self, with: (String, Option<String>, Option<String>)) -> Option<Rx> {
        let base = self.base.as_ref()?;
        let link = Arc::new(Link::default());
        if let Some(c) = &self.cmd {
            *link.sound.lock_ok() =
                Some((c.settings.audio.channels.clone(), c.settings.audio.gain()));
            *link.hold.lock_ok() = hold_of(&c.settings);
            *link.net_wait.lock_ok() = c.settings.audio.network_wait();
        }
        let latest = Arc::new(Latest::default());
        let stop = Arc::new(AtomicBool::new(false));
        // Pictures by time on a screen whose refreshes are read: a wall's by the wall's
        // moments (§D.8.7), any other feed's in step with its sound.
        let lead = self.paced.as_ref().map(|c| c.lead());
        let cfg = receive::Config {
            source: with.0.clone(),
            receiver_name: base.receiver_name.clone(),
            audio: with.1.as_ref().map(|d| {
                if d == "default" {
                    String::new()
                } else {
                    d.clone()
                }
            }),
            secure: base.secure.clone(),
            discovery_server: base.discovery_server.clone(),
            mdns_fallback: base.mdns_fallback.clone(),
            gpu: self.renderer.as_ref().map(|r| r.hand_in()),
            gpu_software: self.renderer.as_ref().is_some_and(|r| r.software),
            gpu_errors: self.gpu_errors(),
            game: false,
            sync: with.2.as_ref().map(|g| {
                idn_open_protocol::sync::SyncConfig::new(
                    g,
                    idn_open_protocol::sync::SyncDelay::Auto,
                )
            }),
            lead,
        };
        let proxy = self.proxy.clone();
        let thread = receive::run(cfg, latest.clone(), link.clone(), stop.clone(), move || {
            let _ = proxy.send_event(Wake::Picture);
        });
        Some(Rx {
            thread: Some(thread),
            stop,
            latest,
            link,
            with,
            by_time: lead.is_some(),
            timing: timing::Timing::default(),
            ages: timing::ShownAges::default(),
        })
    }

    /// Shows `source` from its first picture on (nothing: black).
    fn set_feed(&mut self, source: String) {
        let Some(ch) = &mut self.cmd else { return };
        let same = ch.feed == source && !ch.track.gave_up;
        ch.feed = source.clone();
        if same && (ch.shown.is_some() || ch.next.is_some()) {
            return;
        }
        if let Some(n) = ch.next.take() {
            n.stop();
        }
        ch.track.restart(Instant::now());
        ch.rx_again = None;
        ch.rx_waits.reset();
        if source.is_empty() {
            if let Some(s) = ch.shown.take() {
                s.stop();
            }
            ch.track = fallback::Track::default();
            if let Some(r) = &mut self.renderer {
                r.mode = Mode::Black;
                // Not held for the next feed: it was set off (the old
                // program's last picture came back while the next feed connected).
                r.clear_picture();
            }
            self.redraw();
            return;
        }
        if self.renderer.is_none() {
            // Started once the window is up.
            return;
        }
        let with = self.feed_with(&source);
        let rx = self.start_rx(with);
        let Some(ch) = &mut self.cmd else { return };
        if ch.shown.is_none() {
            ch.shown = rx;
        } else {
            ch.next = rx;
        }
    }

    /// New settings: the view, the sound's level and whether the pictures wait for it at
    /// once; a new sound card or sync group receives the feed again (beside the one shown,
    /// no gap).
    fn set_settings(&mut self, s: Settings) {
        let new_mode = self
            .cmd
            .as_ref()
            .is_some_and(|ch| ch.settings.mode != s.mode);
        let feed = match &mut self.cmd {
            Some(ch) => {
                if ch.settings.fallback.slideshow != s.fallback.slideshow {
                    ch.slides.clear();
                }
                ch.settings = s.clone();
                // (Pictures still named stay: their share may be away when only the sound's
                // level is changed.)
                ch.still_again = true;
                ch.slides_at = None;
                ch.stills.renew(
                    std::path::Path::new(&s.fallback.logo),
                    std::path::Path::new(&s.fallback.slideshow),
                );
                ch.feed.clone()
            }
            None => return,
        };
        if let Some(r) = &mut self.renderer {
            r.view = s.view.clone();
        }
        if new_mode {
            self.apply_mode();
        }
        let want = self.feed_with(&feed);
        let Some(ch) = &mut self.cmd else { return };
        for rx in [&ch.shown, &ch.next].into_iter().flatten() {
            *rx.link.sound.lock_ok() = Some((s.audio.channels.clone(), s.audio.gain()));
            *rx.link.hold.lock_ok() = hold_of(&s);
            *rx.link.net_wait.lock_ok() = s.audio.network_wait();
        }
        let newest = ch
            .next
            .as_ref()
            .or(ch.shown.as_ref())
            .map(|r| r.with.clone());
        if !feed.is_empty() && newest.is_some_and(|w| w != want) && self.renderer.is_some() {
            let rx = self.start_rx(want);
            if let Some(ch) = &mut self.cmd {
                if let Some(n) = ch.next.take() {
                    n.stop();
                }
                ch.next = rx;
            }
        }
        self.redraw();
    }

    /// The screen's mode as the settings say: the screen taken whole in that mode
    /// (exclusive fullscreen; the nearest refresh it offers at that size), or back to the
    /// desktop's mode. A Wayland desktop keeps its own mode (it doesn't hand a screen's
    /// mode to a program).
    fn apply_mode(&self) {
        // A screen with no desktop (KMS): set up again in the new mode by its loop.
        if self.window.is_none() && self.renderer.is_some() {
            self.remode.set(true);
            return;
        }
        let (Some(w), Some(ch)) = (&self.window, &self.cmd) else {
            return;
        };
        if self.windowed {
            return;
        }
        let monitor = w.current_monitor();
        let wanted = ch.settings.mode.as_ref().and_then(|m| {
            monitor
                .as_ref()?
                .video_modes()
                .filter(|v| v.size().width == m.width && v.size().height == m.height)
                .min_by_key(|v| {
                    (v.refresh_rate_millihertz() as i64 - (m.refresh_hz * 1000.0) as i64).abs()
                })
        });
        match wanted {
            Some(v) => {
                idn_common::err_line!(
                    "idn-display: mode {}×{} at {:.2} Hz",
                    v.size().width,
                    v.size().height,
                    v.refresh_rate_millihertz() as f64 / 1000.0
                );
                w.set_fullscreen(Some(winit::window::Fullscreen::Exclusive(v)));
            }
            None => {
                if ch.settings.mode.is_some() {
                    idn_common::err_line!(
                        "idn-display: the screen doesn't offer the mode asked for"
                    );
                }
                w.set_fullscreen(Some(winit::window::Fullscreen::Borderless(monitor)));
            }
        }
    }

    /// The site's trust, there once this machine's Node answers (it was away when this
    /// process started): the feed received again with it, beside the one shown while that
    /// plays.
    pub(crate) fn node_there(&mut self, node: idn_open_protocol::node::Node) {
        if let Some(b) = &mut self.base {
            b.secure = Some(node.secure_config());
        }
        // (Opened again when wanted, where the site lists its sources.)
        self.browser = None;
        self.late_node = Some(node);
        let feed = self
            .cmd
            .as_ref()
            .map(|c| c.feed.clone())
            .unwrap_or_default();
        // (With no window yet, or no receiver: the next one is started with it.)
        if feed.is_empty()
            || !self
                .cmd
                .as_ref()
                .is_some_and(|c| c.shown.is_some() || c.next.is_some())
        {
            return;
        }
        let rx = self.start_rx(self.feed_with(&feed));
        let Some(ch) = &mut self.cmd else { return };
        if let Some(n) = ch.next.take() {
            n.stop();
        }
        if ch
            .shown
            .as_ref()
            .is_some_and(|s| s.link.seen.lock_ok().connected)
        {
            ch.next = rx;
        } else if let Some(old) = std::mem::replace(&mut ch.shown, rx) {
            old.stop();
        }
    }

    /// A receiver whose thread ended by itself (a panic in it: the last picture stood, said
    /// to be playing) is lost, and started again after a wait that grows.
    fn receivers_alive(&mut self, now: Instant) {
        let Some(ch) = &mut self.cmd else { return };
        let next = ch.next.as_ref().is_some_and(Rx::dead);
        let Some(rx) = (if next { &ch.next } else { &ch.shown })
            .as_ref()
            .filter(|r| r.dead())
        else {
            return;
        };
        {
            let mut s = rx.link.seen.lock_ok();
            s.connected = false;
            s.reason = "the receiver stopped by itself".into();
        }
        let with = rx.with.clone();
        let at = *ch.rx_again.get_or_insert_with(|| {
            let wait = ch.rx_waits.next();
            idn_common::err_line!(
                "idn-display: {}: its receiver stopped by itself; started again in {} s",
                with.0,
                wait.as_secs()
            );
            now + wait
        });
        if now < at {
            return;
        }
        ch.rx_again = None;
        let rx = self.start_rx(with);
        let Some(ch) = &mut self.cmd else { return };
        let old = if next {
            std::mem::replace(&mut ch.next, rx)
        } else {
            std::mem::replace(&mut ch.shown, rx)
        };
        if let Some(o) = old {
            o.stop();
        }
    }

    /// Once the window is up: the feed asked for before it.
    pub(crate) fn commands_ready(&mut self, info: ScreenInfo) {
        let adapter = self
            .renderer
            .as_ref()
            .map(|r| r.adapter.clone())
            .unwrap_or_default();
        say(&FromChild::Ready {
            screen: info,
            adapter,
        });
        if let Some(ch) = &self.cmd {
            let s = ch.settings.clone();
            if let Some(r) = &mut self.renderer {
                r.view = s.view;
            }
            if s.mode.is_some() {
                self.apply_mode();
            }
        }
        let feed = self
            .cmd
            .as_ref()
            .map(|c| c.feed.clone())
            .unwrap_or_default();
        if let Some(ch) = &mut self.cmd {
            // (A renderer set up again holds no still.)
            ch.still_again = true;
            ch.feed.clear();
        }
        self.set_feed(feed);
    }

    /// The newest picture to draw (the new feed's once it has one: it takes over). A
    /// wall's pictures by time (§D.8.7): the one due by the next refresh, if a new one is;
    /// while the refreshes aren't known, the newest whose moment has come.
    pub(crate) fn commands_picture(&mut self) -> Option<receive::Picture> {
        self.commands_picture_for(None)
    }

    /// [`commands_picture`](Self::commands_picture) for the refresh a steered screen is to
    /// make, with its period.
    pub(crate) fn commands_picture_for(
        &mut self,
        steered: Option<(Instant, Duration)>,
    ) -> Option<receive::Picture> {
        let ch = self.cmd.as_mut()?;
        if ch
            .next
            .as_ref()
            .is_some_and(|n| n.link.seen.lock_ok().pictures > 0)
            && let Some(n) = ch.next.take()
            && let Some(old) = ch.shown.replace(n)
        {
            old.stop();
        }
        ch.planned = None;
        let rx = ch.shown.as_mut()?;
        let now = Instant::now();
        // When it is on the screen: the refresh it is drawn for, where that is known.
        let mut shown = now;
        let p = match &self.paced {
            Some(c) if rx.by_time => {
                rx.latest.on_grid(steered);
                let target = match steered {
                    Some((r, p)) => Target::Refresh(r, p),
                    None => c.target(now),
                };
                let due = match target {
                    Target::Now(t) => Some((t, Duration::ZERO)),
                    Target::Refresh(r, p) => Some((r, p)),
                    Target::Wait => None,
                };
                let got = rx.latest.take_due(due);
                if let (Some((_, Some(at))), Target::Refresh(r, p)) = (&got, target) {
                    ch.planned = Some((*at, r, p));
                    shown = r;
                }
                got.map(|(p, _)| p)
            }
            _ => rx.latest.take(),
        };
        if let Some(p) = &p {
            ch.shown_count += 1;
            if let Some(came) = p.came {
                rx.ages.note(now, shown, came);
            }
        }
        p
    }

    /// After a draw: where the picture taken by time landed against its moment (the
    /// refresh it was meant for, or the one after when its draw was handed over too late).
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn commands_presented(&mut self) {
        let now = Instant::now();
        let Some(ch) = &mut self.cmd else { return };
        let (Some((at, refresh, period)), Some(rx)) = (ch.planned.take(), ch.shown.as_mut()) else {
            return;
        };
        let shown = timing::shown_at(refresh, period, now);
        rx.timing
            .record(timing::ms_between(at, shown), period.as_secs_f64() * 1e3);
    }

    /// The feed shown (or the one taking over) shows its pictures by time: the screen's
    /// refreshes are wanted.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn commands_by_time(&self) -> bool {
        self.cmd.as_ref().is_some_and(|ch| {
            [&ch.shown, &ch.next]
                .into_iter()
                .flatten()
                .any(|r| r.by_time)
        })
    }

    /// Whether the feed shown has pictures shown by time, and how many a second it says it
    /// has: what the screen's refreshes are steered for.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn commands_rate(&self) -> (bool, Option<f64>) {
        let shown = self.cmd.as_ref().and_then(|ch| ch.shown.as_ref());
        shown.filter(|r| r.by_time).map_or((false, None), |r| {
            let seen = r.link.seen.lock_ok();
            (seen.pictures > 0, seen.frame_rate)
        })
    }

    /// How the screen's refreshes are to be put in step with the site clock.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn commands_genlock(&self) -> crate::proto::Genlock {
        (self.cmd.as_ref()).map_or_else(Default::default, |ch| ch.settings.genlock)
    }

    /// When to draw next for pictures by time while the screen's refreshes aren't known:
    /// the earliest moment waiting (each drawn at its moment, as before). `None`: no such
    /// wait (the refreshes wake the loop, or nothing is waiting).
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn commands_due_at(&self) -> Option<Instant> {
        let c = self.paced.as_ref()?;
        let rx = self.cmd.as_ref()?.shown.as_ref().filter(|r| r.by_time)?;
        let first = rx.latest.first_moment()?;
        matches!(c.target(Instant::now()), Target::Now(_)).then_some(first)
    }

    /// Four times a second: the state, the fallback on the screen or off it, the
    /// identify overlay's end, a thumbnail back from the GPU, the status to the service.
    pub(crate) fn commands_tick(&mut self) {
        if let (Some(ch), Some(r)) = (&mut self.cmd, &self.renderer)
            && let Some(t) = &ch.thumb
            && let Some(got) = r.thumbnail_read(t)
        {
            say(&thumbnail_answer(t.id, got));
            ch.thumb = None;
        }
        let has_picture = self
            .renderer
            .as_ref()
            .is_some_and(|r| r.picture_size().is_some());
        let now = Instant::now();
        self.receivers_alive(now);
        let Some(ch) = &mut self.cmd else { return };
        // The feed's pictures: back (connected, a picture since they went), or gone.
        let (attempts, retry_reason, capped) = feed_seen(ch, now);
        // The reconnect cap: no more attempts (nor the feed before it, still shown while
        // this one connected: the fallback goes up).
        if capped {
            for rx in [ch.next.take(), ch.shown.take()].into_iter().flatten() {
                rx.stop();
            }
        }
        let (state, showing) = decide_showing(ch, has_picture, now);
        // What the renderer draws.
        let (still, mode, showing) = to_draw(ch, showing, now);
        let changed = set_renderer(ch, &mut self.renderer, still, mode, now);
        // The status: at once when it changes, else each second with the figures.
        let mut status = status_now(
            ch,
            (state, showing),
            attempts,
            retry_reason,
            &self.paced,
            &self.renderer,
            now,
        );
        status.stats.genlock = Some(self.genlock.told(idn_open_protocol::ptp::mono_ns()));
        say_status(ch, status, now);
        if changed {
            self.redraw();
        }
    }

    /// Ends the receivers (the process is ending).
    pub(crate) fn commands_end(&mut self) {
        if let Some(ch) = &mut self.cmd {
            for rx in [ch.shown.take(), ch.next.take()].into_iter().flatten() {
                rx.stop.store(true, Ordering::Relaxed);
            }
        }
    }
}
