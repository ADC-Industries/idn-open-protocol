//! Which feed is received and on which path: opened, asked for what the screen takes, tried
//! again when it is gone, off-site on the site's copy or a direct path.

use super::*;
use crate::keepup;
use idn_link::punch::DIRECT_WAIT;
use idn_open_protocol::codec::{CodecInput, CodecUse, DecoderFactory, VideoDecoder};
use idn_open_protocol::input::{InputConfig, InputStats};
use idn_open_protocol::sync::{SyncConfig, SyncDelay};
use std::sync::atomic::AtomicU64;

/// A playing feed with no picture this long counts as gone (the fallback's `after_s`
/// then runs).
const PICTURE_GAP: Duration = Duration::from_secs(3);
/// How often the feed's path (the LAN or the link) is looked at again.
const PATH_EVERY: Duration = Duration::from_secs(1);
/// A source whose direct path failed isn't tried that way again for this long.
const DIRECT_AGAIN: Duration = Duration::from_secs(300);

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

impl Feed {
    pub(super) fn try_recv(&self) -> Option<InputEvent> {
        match self {
            Feed::Lan(i) | Feed::Direct(i, _) => i.try_recv(),
            Feed::Link(w) => w.try_recv(),
        }
    }

    pub(super) fn stats(&self) -> InputStats {
        match self {
            Feed::Lan(i) | Feed::Direct(i, _) => i.stats(),
            Feed::Link(w) => w.stats(),
        }
    }

    /// The source channels asked for (over the link every channel comes: picked here).
    pub(super) fn set_audio_channels(&self, pick: Vec<u16>) {
        if let Feed::Lan(i) | Feed::Direct(i, _) = self {
            i.set_audio_channels(Some(pick));
        }
    }

    /// Its sender asked for a keyframe.
    pub(super) fn ask_keyframe(&self) {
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
    pub(super) fn asks(&self) -> bool {
        match self {
            Feed::Link(w) => w.asks(),
            Feed::Lan(_) | Feed::Direct(..) => true,
        }
    }
}

/// Feeds numbered as they are opened: the keeping-up judge starts again with another.
static FEED_IDS: AtomicU64 = AtomicU64::new(1);

impl Rx {
    pub(super) fn new(feed: Feed, source: String, asked: Ask, started: Instant) -> Rx {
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
    pub(super) fn note(&mut self, e: &InputEvent, now: Instant) -> Option<&str> {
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
    pub(super) fn ask(&mut self, want: Ask) {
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
pub(super) fn same_site(a: Option<&SecureConfig>, b: Option<&SecureConfig>) -> bool {
    let site = |s: Option<&SecureConfig>| s.and_then(|s| s.site.clone());
    match (site(a), site(b)) {
        (Some(a), Some(b)) => Arc::ptr_eq(&a, &b),
        (None, None) => true,
        _ => false,
    }
}

impl Run {
    /// Receives the screen's feed: beside the one shown, which goes with the new one's
    /// first picture; none set, everything stops.
    pub(super) fn open_feed(&mut self) {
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
    pub(super) fn pick(&self) -> Vec<u16> {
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
    pub(super) fn input_config(&self, source: &str, secure: Option<SecureConfig>) -> InputConfig {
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
    pub(super) fn pump_trial(&mut self) {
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
    pub(super) fn direct_gone(&mut self) {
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
    pub(super) fn comes(&self) -> bool {
        matches!(self.screen.state(), State::Playing | State::Hidden)
    }

    /// A feed whose input couldn't be opened: tried again.
    pub(super) fn reach(&mut self, now: Instant) {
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
}
