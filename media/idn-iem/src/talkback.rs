//! Talkback through IDN Voice (spec/extensions/idn-iem.md §I.8.5): a musician's phone
//! talks to the sound person over the site's Voice server, not over the desk's IEM flow.
//!
//! ```no_run
//! use idn_iem::talkback::{Talkback, TalkbackConfig, VoiceInfo};
//! // `GET /api/v1/voice` on the Site Manager, and a token from `POST /api/v1/token` with
//! // `{"aud": {"engine": "app:voice"}, "scope": "read"}` (or `"control"`, below).
//! let voice = VoiceInfo::from_json(&serde_json::json!({
//!     "https": "https://192.168.1.5:29203", "cert_sha256": "3F:1A:…",
//!     "link": {"port": 29206, "addrs": ["192.168.1.5:29206"], "cert_sha256": "3F:1A:…"},
//!     "latency": "low", "talkback": ["Band talkback"]}))?;
//! let tb = Talkback::connect(
//!     TalkbackConfig::new(voice, "idn1.…", "Band talkback"),
//!     |e| println!("{}", e.to_json()),
//! )?;
//! tb.talk_start()?;
//! // From the microphone's callback (any rate, interleaved channels):
//! # let mic = [0f32; 480];
//! tb.talk_feed(&mic, 48_000, 1)?;
//! tb.talk_stop()?;
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! - **Signing in**: the site token (audience `app:voice`) is the Voice session's
//!   credential. Its scope sets the role: `read` a viewer; `control` the site user's own
//!   role (operators and administrators use `control`); a name that is no site user (a
//!   phone's, a PC's, issued by the host) a viewer or operator, never an administrator.
//!   The session is talk-only (`listen` off): nothing is buffered for a speaker.
//!   idn-voice-client carries it: QUIC on IDN's link first (its certificate pinned), the
//!   WebSocket when QUIC doesn't connect, a dropped connection connected again.
//! - **The channel**: a talkback channel (idn-voice.md: members talk, only the channel's
//!   program input, the desk, and joined administrators hear them), found by name in the
//!   server's `hello` (a talkback channel first among channels of the same name) and
//!   joined once, with its password if it has one. After a reconnect idn-voice-client
//!   joins it again itself (a fresh session) and starts a held talk again: this module
//!   doesn't repeat either.
//! - **Sound**: the microphone at any rate and channel count, made mono at 48 kHz here;
//!   idn-voice-client frames it (the frame size `hello` gives), codes it in Opus and sends
//!   it while talking. Nothing is heard back: no speaker is pulled.
//!
//! Threads: idn-voice-client's own, and one of this module's that handles the session's
//! events and calls the app's event callback.

use crate::receiver::{Error, LockOk as _};
use idn_voice_audio::reason::talk as talk_why;
use idn_voice_client::{Client, Config as VoiceConfig, Event as VoiceEvent, Stats, Transport};
use serde_json::{Value, json};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::{JoinHandle, ThreadId};
use std::time::Duration;

/// Where the site's Voice server is: the Site Manager's `GET /api/v1/voice`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct VoiceInfo {
    /// Working Voice origins, each with Voice's path on (`https://HOST/voice`), best
    /// first: tried before `https`.
    pub urls: Vec<String>,
    /// The HTTPS port's address (`https://HOST:29203`), for the WebSocket.
    pub https: String,
    /// Its leaf certificate's SHA-256 (64 hex digits, colons optional); empty: public
    /// authorities.
    pub cert_sha256: String,
    /// IDN's link for QUIC: `host:port` addresses, tried in order, and its certificate's
    /// SHA-256 (QUIC is tried only with it).
    pub link_addrs: Vec<String>,
    pub link_cert_sha256: String,
    /// The site's Voice latency setting (`standard`, `low`, `datagram`).
    pub latency: String,
    /// The site's talkback channels, by name.
    pub talkback: Vec<String>,
}

impl VoiceInfo {
    /// From `GET /api/v1/voice`'s answer: `{"urls": [origin], "https", "cert_sha256",
    /// "link": {"port", "addrs", "cert_sha256"}, "latency", "talkback": [name]}`.
    /// `{"enabled": false}` (or no `urls`, no `https` and no link): Voice is off on the
    /// site.
    pub fn from_json(v: &Value) -> Result<VoiceInfo, Error> {
        if !v.is_object() {
            return Err(Error::Config("voice: not a JSON object".into()));
        }
        if v["enabled"].as_bool() == Some(false) {
            return Err(Error::Config("IDN Voice is off on this site".into()));
        }
        let text = |x: &Value| x.as_str().unwrap_or_default().trim().to_owned();
        let list = |x: &Value, key: &str| -> Result<Vec<String>, Error> {
            match x {
                Value::Null => Ok(Vec::new()),
                Value::Array(a) => a
                    .iter()
                    .map(|s| {
                        s.as_str().map(str::to_owned).ok_or_else(|| {
                            Error::Config(format!("voice: {key}: a list of strings"))
                        })
                    })
                    .collect(),
                _ => Err(Error::Config(format!("voice: {key}: a list of strings"))),
            }
        };
        let mut urls: Vec<String> = Vec::new();
        for u in list(&v["urls"], "urls")? {
            let u = u.trim().trim_end_matches('/').to_owned();
            if !u.is_empty() && !urls.contains(&u) {
                urls.push(u);
            }
        }
        let info = VoiceInfo {
            urls,
            https: text(&v["https"]),
            cert_sha256: text(&v["cert_sha256"]),
            link_addrs: list(&v["link"]["addrs"], "link.addrs")?,
            link_cert_sha256: text(&v["link"]["cert_sha256"]),
            latency: v["latency"].as_str().unwrap_or("standard").to_owned(),
            talkback: list(&v["talkback"], "talkback")?,
        };
        if info.urls.is_empty() && info.https.is_empty() && info.link_addrs.is_empty() {
            return Err(Error::Config(
                "IDN Voice is off on this site (no address given)".into(),
            ));
        }
        Ok(info)
    }

    pub fn to_json(&self) -> Value {
        json!({"urls": self.urls, "https": self.https, "cert_sha256": self.cert_sha256,
               "link": {"addrs": self.link_addrs, "cert_sha256": self.link_cert_sha256},
               "latency": self.latency, "talkback": self.talkback})
    }
}

/// What [`Talkback::connect`] is given.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TalkbackConfig {
    pub voice: VoiceInfo,
    /// A site token for IDN Voice (`idn1.…`, audience engine `app:voice`).
    pub token: String,
    /// The talkback channel's name; empty: the site's only one (an error when it has
    /// none or several).
    pub channel: String,
    /// The channel's password, for a channel whose way in is a password (sent with the
    /// `join`); none for any other.
    pub password: Option<String>,
    /// The app's name and version (shown to the server).
    pub app: String,
    pub app_version: String,
}

impl TalkbackConfig {
    pub fn new(voice: VoiceInfo, token: &str, channel: &str) -> TalkbackConfig {
        TalkbackConfig {
            voice,
            token: token.to_owned(),
            channel: channel.to_owned(),
            password: None,
            app: "IDN IEM".into(),
            app_version: env!("CARGO_PKG_VERSION").into(),
        }
    }

    /// From JSON (the C ABI's): `{"voice": {GET /api/v1/voice's answer}, "token":
    /// "idn1.…", "channel": "Band talkback", "password": "…" (a password channel's),
    /// "app": "…", "version": "…"}`.
    pub fn from_json(v: &Value) -> Result<TalkbackConfig, Error> {
        let voice = VoiceInfo::from_json(&v["voice"])?;
        let mut c = TalkbackConfig::new(
            voice,
            v["token"].as_str().unwrap_or_default(),
            v["channel"].as_str().unwrap_or_default(),
        );
        match &v["password"] {
            Value::Null => {}
            Value::String(p) if !p.is_empty() => c.password = Some(p.clone()),
            Value::String(_) => {}
            _ => return Err(Error::Config("password: a string".into())),
        }
        if let Some(a) = v["app"].as_str() {
            c.app = a.to_owned();
        }
        if let Some(a) = v["version"].as_str() {
            c.app_version = a.to_owned();
        }
        Ok(c)
    }

    /// The channel to talk in: the one named, else the site's only talkback channel.
    fn channel_name(&self) -> Result<String, Error> {
        let named = self.channel.trim();
        if !named.is_empty() {
            return Ok(named.to_owned());
        }
        match self.voice.talkback.as_slice() {
            [one] => Ok(one.clone()),
            [] => Err(Error::Config("the site has no talkback channel".into())),
            _ => Err(Error::Config(format!(
                "name the talkback channel: one of {}",
                self.voice.talkback.join(", ")
            ))),
        }
    }

    /// idn-voice-client's configuration: the token as the credential.
    fn voice_config(&self) -> Result<VoiceConfig, Error> {
        let bad = |e: String| Error::Config(e);
        let token = self.token.trim();
        if token.is_empty() {
            return Err(Error::Config(
                "token: a site token for IDN Voice (audience app:voice)".into(),
            ));
        }
        let mut c = VoiceConfig::new(token);
        // `urls` first (best first), then the HTTPS port's address, each once.
        let mut urls = self.voice.urls.clone();
        if !self.voice.https.is_empty() {
            let base = voice_base(&self.voice.https);
            if !urls.contains(&base) {
                urls.push(base);
            }
        }
        if !urls.is_empty() {
            c.urls = urls;
        }
        let pin = |s: &str, key: &str| -> Result<Option<[u8; 32]>, Error> {
            if s.is_empty() {
                return Ok(None);
            }
            idn_pin::parse_fingerprint(s)
                .map(Some)
                .ok_or_else(|| Error::Config(format!("voice: {key}: 64 hex digits")))
        };
        c.cert_sha256 = pin(&self.voice.cert_sha256, "cert_sha256")?;
        c.link_cert_sha256 = pin(&self.voice.link_cert_sha256, "link.cert_sha256")?;
        c.link = self.voice.link_addrs.clone();
        c.app = self.app.clone();
        c.app_version = self.app_version.clone();
        // Talk only: nothing heard is buffered for a speaker nobody plays.
        c.listen = false;
        // A talk is live: kept through a short drop, not replayed long after.
        c.hold_mic_s = 2;
        c.check().map_err(bad)?;
        Ok(c)
    }
}

/// What happened, in order, on the module's own thread.
#[derive(Debug, Clone, PartialEq)]
pub enum TalkbackEvent {
    /// Signed in to Voice (again) on this transport.
    Connected { transport: Transport },
    /// In the talkback channel: talking may start (`may_talk` false: this user may only
    /// be there, not talk).
    Ready { channel: u32, may_talk: bool },
    /// This phone's talk started or ended (`why` when ended: `released`, `time limit`,
    /// `left`, …).
    Talking { on: bool, why: Option<String> },
    /// Talking was refused (the user may not talk there, the channel isn't there or isn't
    /// a talkback channel, the server refused the talk).
    Refused { reason: String },
    /// The connection dropped: connecting again (the talk goes on after it).
    Lost { reason: String },
    /// The session ended for good (the token refused or expired, the user removed): a
    /// new [`Talkback`] is needed, with a fresh token.
    Closed { reason: String },
    /// Anything else that went wrong.
    Error { message: String },
}

impl TalkbackEvent {
    /// As the C ABI delivers it: `{"type": NAME, …}`.
    pub fn to_json(&self) -> Value {
        match self {
            TalkbackEvent::Connected { transport } => {
                json!({"type": "connected", "transport": transport.name()})
            }
            TalkbackEvent::Ready { channel, may_talk } => {
                json!({"type": "ready", "channel": channel, "may_talk": may_talk})
            }
            TalkbackEvent::Talking { on, why } => json!({"type": "talking", "on": on, "why": why}),
            TalkbackEvent::Refused { reason } => json!({"type": "refused", "reason": reason}),
            TalkbackEvent::Lost { reason } => json!({"type": "lost", "reason": reason}),
            TalkbackEvent::Closed { reason } => json!({"type": "closed", "reason": reason}),
            TalkbackEvent::Error { message } => json!({"type": "error", "message": message}),
        }
    }
}

/// How it goes now.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TalkbackStatus {
    /// Signed in, and the transport.
    pub connected: bool,
    pub transport: Option<Transport>,
    /// The talkback channel (its name, and its id once found), joined, may talk.
    pub channel: String,
    pub channel_id: Option<u32>,
    pub joined: bool,
    pub may_talk: bool,
    /// The app holds the talk, and the server has it on.
    pub held: bool,
    pub talking: bool,
    /// The talkback channel's Voice latency mode and the frame length its talks are coded
    /// in (its own, else the site's), as idn-voice-client has them now (`hello`, then each
    /// `channels` and `settings`; the site's until the channel is listed, `standard` and
    /// 20 until the first `hello`).
    pub latency: String,
    pub frame_ms: u32,
    /// Microphone packets held (the link down, or not yet confirmed) and dropped.
    pub mic_held: usize,
    pub mic_dropped: u64,
    /// The session ended for good.
    pub closed: bool,
    /// The last error or refusal, if any.
    pub error: Option<String>,
}

impl TalkbackStatus {
    pub fn to_json(&self) -> Value {
        json!({"connected": self.connected,
               "transport": self.transport.map(Transport::name),
               "channel": self.channel, "channel_id": self.channel_id,
               "joined": self.joined, "may_talk": self.may_talk,
               "held": self.held, "talking": self.talking,
               "latency": self.latency, "frame_ms": self.frame_ms,
               "mic_held": self.mic_held, "mic_dropped": self.mic_dropped,
               "closed": self.closed, "error": self.error})
    }
}

/// The session as this module knows it.
#[derive(Debug, Default)]
struct State {
    connected: bool,
    transport: Option<Transport>,
    channel_id: Option<u32>,
    joined: bool,
    may_talk: bool,
    /// The channel the server accepted this session's join of (a `joined` for it, no
    /// `left` since): idn-voice-client remembers it too and joins it again itself on a
    /// fresh session, so this module doesn't.
    in_channel: Option<u32>,
    /// The app holds the talk ([`Talkback::talk_start`] until [`Talkback::talk_stop`]).
    want: bool,
    /// The talk was asked of the client and the client still holds it: kept through a
    /// reconnect (the client starts it again itself), let go only when the talk ended for
    /// good (released by the app, refused, ended by the server for a reason of its own).
    asked: bool,
    talking: bool,
    closed: bool,
    error: Option<String>,
}

/// The microphone made mono (at its own rate: idn-voice-client converts a rate Opus
/// doesn't code to 48 kHz).
#[derive(Default)]
struct Mic {
    mono: Vec<f32>,
}

impl Mic {
    /// `pcm` (interleaved, `channels` a frame) as mono samples.
    fn convert(&mut self, pcm: &[f32], channels: u16) -> &[f32] {
        let c = usize::from(channels.max(1));
        self.mono.clear();
        self.mono.extend(pcm.chunks_exact(c).map(|f| {
            f.iter()
                .map(|x| {
                    if x.is_finite() {
                        x.clamp(-1.0, 1.0)
                    } else {
                        0.0
                    }
                })
                .sum::<f32>()
                / c as f32
        }));
        &self.mono
    }
}

/// What this module asks of the Voice session: idn-voice-client's [`Client`] (a stand-in
/// in the tests).
trait Voice: Send + Sync {
    fn join(&self, channel: u32, password: Option<&str>);
    fn leave(&self, channel: u32);
    fn talk_start(&self, channel: u32);
    fn talk_stop(&self);
    fn set_channel_volume(&self, channel: u32, gain: f32);
    fn push_mic_f32(&self, pcm: &[f32], rate: u32) -> io::Result<()>;
    fn stats(&self) -> Stats;
    /// A channel's latency mode and frame length (its own, else the site's), once listed.
    fn channel_latency(&self, channel: u32) -> Option<(idn_voice_client::Latency, u32)>;
    fn close(&self);
}

impl Voice for Client {
    fn join(&self, channel: u32, password: Option<&str>) {
        Client::join(self, channel, password);
    }
    fn leave(&self, channel: u32) {
        Client::leave(self, channel);
    }
    fn talk_start(&self, channel: u32) {
        Client::talk_start(self, channel);
    }
    fn talk_stop(&self) {
        Client::talk_stop(self);
    }
    fn set_channel_volume(&self, channel: u32, gain: f32) {
        Client::set_channel_volume(self, channel, gain);
    }
    fn push_mic_f32(&self, pcm: &[f32], rate: u32) -> io::Result<()> {
        Client::push_mic_f32(self, pcm, rate)
    }
    fn stats(&self) -> Stats {
        Client::stats(self)
    }
    fn channel_latency(&self, channel: u32) -> Option<(idn_voice_client::Latency, u32)> {
        Client::channel_latency(self, channel)
    }
    fn close(&self) {
        Client::close(self);
    }
}

type Sink = Box<dyn Fn(TalkbackEvent) + Send + Sync>;

struct Inner {
    channel: String,
    password: Option<String>,
    client: Box<dyn Voice>,
    state: Mutex<State>,
    mic: Mutex<Mic>,
    events: Sink,
    stop: AtomicBool,
}

/// A phone's talkback session with the site's Voice server, until [`Talkback::close`]
/// (or dropped). Every method takes `&self` and may be called from any thread.
pub struct Talkback {
    inner: Arc<Inner>,
    worker: Mutex<Option<JoinHandle<()>>>,
    worker_id: Option<ThreadId>,
}

impl Talkback {
    /// Starts the session in the background and returns at once:
    /// [`TalkbackEvent::Connected`] and [`TalkbackEvent::Ready`] follow. `events` runs on the module's
    /// own thread, one at a time; it should hand the event to the app's thread rather than
    /// block. An error only for a configuration that can't work.
    pub fn connect(
        config: TalkbackConfig,
        events: impl Fn(TalkbackEvent) + Send + Sync + 'static,
    ) -> Result<Talkback, Error> {
        let channel = config.channel_name()?;
        let vc = config.voice_config()?;
        let (tx, rx) = mpsc::channel::<VoiceEvent>();
        let client = Client::connect(vc, move |e| {
            let _ = tx.send(e);
        })
        .map_err(|e| Error::Io(e.to_string()))?;
        let inner = Arc::new(Inner::new(
            channel,
            config.password.clone(),
            Box::new(client),
            Box::new(events),
        ));
        let i2 = inner.clone();
        let worker = std::thread::Builder::new()
            .name("idn-iem-talkback".into())
            .spawn(move || {
                while !i2.stop.load(Ordering::SeqCst) {
                    match rx.recv_timeout(Duration::from_millis(200)) {
                        Ok(e) => i2.on_event(e),
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
            })
            .map_err(|e| Error::Io(e.to_string()))?;
        Ok(Talkback {
            inner,
            worker_id: Some(worker.thread().id()),
            worker: Mutex::new(Some(worker)),
        })
    }

    /// Push-to-talk pressed: the microphone is sent from now on (once in the channel, if
    /// not yet). Refused when this user may not talk there, or the session is over.
    pub fn talk_start(&self) -> Result<(), Error> {
        self.inner.talk_start()
    }

    /// The microphone's samples while talking (interleaved, `channels` a frame, at any
    /// `rate`): made mono and sent (at 48 kHz: idn-voice-client converts other rates).
    /// Ignored while not talking. For the app's recording thread.
    pub fn talk_feed(&self, pcm: &[f32], rate: u32, channels: u16) -> Result<(), Error> {
        if rate == 0 || channels == 0 {
            return Err(Error::Config(
                "talk_feed: a rate and a channel count".into(),
            ));
        }
        let i = &self.inner;
        if !i.state.lock_ok().want {
            return Ok(());
        }
        let mut mic = i.mic.lock_ok();
        let samples = mic.convert(pcm, channels);
        if samples.is_empty() {
            return Ok(());
        }
        i.client
            .push_mic_f32(samples, rate)
            .map_err(|e| Error::Io(e.to_string()))
    }

    /// Push-to-talk released: the last part of a frame goes, then the talk ends.
    pub fn talk_stop(&self) -> Result<(), Error> {
        self.inner.talk_stop();
        Ok(())
    }

    pub fn status(&self) -> TalkbackStatus {
        self.inner.status()
    }

    /// Signs off and stops the threads. No event comes after it returns (called from the
    /// event callback, the module's thread is let go rather than waited for).
    pub fn close(&self) {
        let i = &self.inner;
        if i.stop.swap(true, Ordering::SeqCst) {
            return;
        }
        i.client.close();
        let inside = self.worker_id == Some(std::thread::current().id());
        if let Some(w) = self.worker.lock_ok().take()
            && !inside
        {
            let _ = w.join();
        }
    }
}

impl Drop for Talkback {
    fn drop(&mut self) {
        self.close();
    }
}

impl Inner {
    fn new(
        channel: String,
        password: Option<String>,
        client: Box<dyn Voice>,
        events: Sink,
    ) -> Inner {
        Inner {
            channel,
            password,
            client,
            state: Mutex::default(),
            mic: Mutex::default(),
            events,
            stop: AtomicBool::new(false),
        }
    }

    fn emit(&self, e: TalkbackEvent) {
        if !self.stop.load(Ordering::SeqCst) {
            (self.events)(e);
        }
    }

    fn talk_start(&self) -> Result<(), Error> {
        let mut st = self.state.lock_ok();
        if st.closed || self.stop.load(Ordering::SeqCst) {
            return Err(Error::Closed);
        }
        if st.joined && !st.may_talk {
            return Err(Error::NotAllowed(format!(
                "this user may not talk in {}",
                self.channel
            )));
        }
        st.want = true;
        self.ask(&mut st);
        Ok(())
    }

    fn talk_stop(&self) {
        let mut st = self.state.lock_ok();
        st.want = false;
        st.asked = false;
        self.client.talk_stop();
    }

    fn status(&self) -> TalkbackStatus {
        let stats = self.client.stats();
        // (The client's lock not taken under this module's.)
        let channel_id = self.state.lock_ok().channel_id;
        let sound = channel_id
            .and_then(|c| self.client.channel_latency(c))
            .unwrap_or((stats.latency, stats.frame_ms));
        let st = self.state.lock_ok();
        TalkbackStatus {
            connected: st.connected,
            transport: stats.transport.or(st.transport),
            channel: self.channel.clone(),
            channel_id: st.channel_id,
            joined: st.joined,
            may_talk: st.may_talk,
            held: st.want,
            talking: st.talking,
            // (The client follows `channels` and `settings` too: a changed mode shows at
            // once.)
            latency: sound.0.name().to_owned(),
            frame_ms: sound.1,
            mic_held: stats.mic_held,
            mic_dropped: stats.mic_dropped,
            closed: st.closed,
            error: st.error.clone(),
        }
    }

    /// The talk asked of the client, when the app holds it, the channel is joined and
    /// the client doesn't hold it already. (Under the state's lock: the app's thread and
    /// the events' don't both ask.)
    fn ask(&self, st: &mut State) {
        if let (true, false, true, true, Some(id)) =
            (st.want, st.asked, st.joined, st.may_talk, st.channel_id)
        {
            st.asked = true;
            self.client.talk_start(id);
        }
    }

    /// The talk ended for good while the app held it: refused, and let go.
    fn talk_over(&self, st: &mut State, reason: String, out: &mut Vec<TalkbackEvent>) {
        st.asked = false;
        if st.want {
            st.want = false;
            st.error = Some(reason.clone());
            out.push(TalkbackEvent::Refused { reason });
        }
    }

    /// A refusal of the channel (said whether or not the app held the talk): a talk held
    /// is let go with it, as in [`Self::talk_over`] (bug run 2026-12: still held, a later
    /// join that may talk started a talk nobody pressed for).
    fn refused(&self, st: &mut State, reason: String, out: &mut Vec<TalkbackEvent>) {
        if st.asked {
            st.asked = false;
            self.client.talk_stop();
        }
        st.want = false;
        st.error = Some(reason.clone());
        out.push(TalkbackEvent::Refused { reason });
    }

    /// One of the Voice session's events.
    fn on_event(&self, e: VoiceEvent) {
        let mut out = Vec::new();
        {
            let mut st = self.state.lock_ok();
            self.handle(&mut st, e, &mut out);
        }
        for e in out {
            self.emit(e);
        }
    }

    fn handle(&self, st: &mut State, e: VoiceEvent, out: &mut Vec<TalkbackEvent>) {
        match e {
            VoiceEvent::Connected(t) => st.transport = Some(t),
            VoiceEvent::Hello { resumed, hello } => self.on_hello(st, resumed, &hello, out),
            // (Also the client's own join again after a fresh session: a held talk is
            // started again by the client, not asked a second time.)
            VoiceEvent::Joined { channel, may_talk } if Some(channel) == st.channel_id => {
                st.joined = true;
                st.may_talk = may_talk;
                st.in_channel = Some(channel);
                out.push(TalkbackEvent::Ready { channel, may_talk });
                if !may_talk {
                    let reason = format!("this user may not talk in {}", self.channel);
                    self.refused(st, reason, out);
                }
                self.ask(st);
            }
            VoiceEvent::Left { channel, why } if Some(channel) == st.channel_id => {
                st.joined = false;
                st.in_channel = None;
                st.asked = false;
                st.talking = false;
                let reason = format!("out of {}: {why}", self.channel);
                self.refused(st, reason, out);
            }
            VoiceEvent::Talk { on: true, .. } => {
                st.talking = true;
                out.push(TalkbackEvent::Talking {
                    on: true,
                    why: None,
                });
            }
            VoiceEvent::Talk { on: false, why } => match why.clone().as_deref() {
                // This phone's newer talk took the place of the one before (its `on`
                // follows): not an end the app sees.
                Some(talk_why::REPLACED) => {}
                // Released (by the app), or a lost link or a gap in the sound: the client
                // starts the talk again by itself.
                None
                | Some(
                    talk_why::RELEASED
                    | talk_why::NEW_RECORDING
                    | talk_why::LINK_LOST
                    | talk_why::NO_SOUND,
                ) => {
                    st.talking = false;
                    out.push(TalkbackEvent::Talking { on: false, why });
                }
                // Ended by the server for good (a time limit, taken, busy, left…).
                Some(w) => {
                    st.talking = false;
                    let reason = format!("talk ended: {w}");
                    self.talk_over(st, reason, out);
                    out.push(TalkbackEvent::Talking { on: false, why });
                }
            },
            // (A refused talk no longer held: an old one the client sent again.)
            VoiceEvent::Error { what, error } if what.as_deref() == Some("talk") => {
                if st.asked {
                    self.talk_over(st, error, out);
                }
            }
            // (Leaving a channel that changed its id: nothing the app needs.)
            VoiceEvent::Error { what, .. } if what.as_deref() == Some("leave") => {}
            VoiceEvent::Error { what, error } if what.as_deref() == Some("join") => {
                let reason = format!("{}: {error}", self.channel);
                self.refused(st, reason, out);
            }
            VoiceEvent::Error { error, .. } => {
                st.error = Some(error.clone());
                out.push(TalkbackEvent::Error { message: error });
            }
            // (The channel and a held talk are kept: the client restores both.)
            VoiceEvent::Reconnecting { why, .. } => {
                let was = st.connected;
                st.connected = false;
                st.joined = false;
                st.talking = false;
                if was {
                    out.push(TalkbackEvent::Lost { reason: why });
                }
            }
            VoiceEvent::Closed { why } => {
                st.connected = false;
                st.joined = false;
                st.talking = false;
                st.want = false;
                st.asked = false;
                st.closed = true;
                st.error = Some(why.clone());
                out.push(TalkbackEvent::Closed { reason: why });
            }
            _ => {}
        }
    }

    /// A `hello`: the channel found by name and joined, unless the session kept it
    /// (resumed) or the client joins it again itself (a fresh session after a join the
    /// server accepted).
    fn on_hello(&self, st: &mut State, resumed: bool, hello: &Value, out: &mut Vec<TalkbackEvent>) {
        let first = !st.connected;
        st.connected = true;
        if first && let Some(t) = st.transport {
            out.push(TalkbackEvent::Connected { transport: t });
        }
        let id = match find_channel(&hello["channels"], &self.channel) {
            Err(reason) => {
                st.channel_id = None;
                st.joined = false;
                self.refused(st, reason, out);
                return;
            }
            Ok(id) => id,
        };
        st.channel_id = Some(id);
        // Nothing is heard in a talkback channel; should anything come, it isn't played.
        self.client.set_channel_volume(id, 0.0);
        if let Some(old) = st.in_channel.filter(|old| *old != id) {
            // The channel of that name is another now (made again): the old one let go,
            // a talk held there ended and asked again once in the new one.
            if st.asked {
                st.asked = false;
                self.client.talk_stop();
            }
            self.client.leave(old);
            st.in_channel = None;
        }
        let kept = hello["joined"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|j| j["channel"].as_u64() == Some(u64::from(id)));
        match kept {
            Some(j) if resumed => {
                st.joined = true;
                st.in_channel = Some(id);
                st.may_talk = j["may_talk"].as_bool().unwrap_or(false);
                self.ask(st);
            }
            // The client joins it again (its `joined` follows).
            _ if !resumed && st.in_channel == Some(id) => st.joined = false,
            _ => {
                st.joined = false;
                st.in_channel = None;
                self.client.join(id, self.password.as_deref());
            }
        }
    }
}

/// The Voice server's base address: the HTTPS port's address with Voice's path
/// (`https://HOST:29203` → `https://HOST:29203/voice`); one with a path as it is.
fn voice_base(https: &str) -> String {
    let u = https.trim().trim_end_matches('/');
    match u.split_once("://") {
        Some((_, rest)) if !rest.contains('/') => format!("{u}/voice"),
        _ => u.to_owned(),
    }
}

/// The talkback channel's id among `hello`'s channels, by name (exactly, else ignoring
/// case; among channels of the same name a talkback channel first); refused when it
/// isn't there or isn't a talkback channel.
fn find_channel(channels: &Value, name: &str) -> Result<u32, String> {
    let all = channels.as_array().map(Vec::as_slice).unwrap_or_default();
    let named = move |exact: bool| {
        let same = move |c: &&Value| {
            c["name"].as_str().is_some_and(|n| {
                if exact {
                    n == name
                } else {
                    n.eq_ignore_ascii_case(name)
                }
            })
        };
        let talkback = |c: &&Value| c["talkback"].as_bool() != Some(false);
        all.iter()
            .filter(same)
            .find(talkback)
            .or_else(|| all.iter().find(same))
    };
    let found = named(true)
        .or_else(|| named(false))
        .ok_or_else(|| format!("no channel {name:?} this user may enter on the Voice server"))?;
    if found["talkback"].as_bool() == Some(false) {
        return Err(format!("{name:?} is not a talkback channel"));
    }
    found["id"]
        .as_u64()
        .and_then(|id| u32::try_from(id).ok())
        .ok_or_else(|| format!("{name:?}: the server gave no channel id"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FP: &str = "3F1A00112233445566778899AABBCCDDEEFF00112233445566778899AABBCCDD";

    fn info() -> Value {
        json!({"https": "https://192.168.1.5:29203", "cert_sha256": FP,
               "link": {"port": 29203, "addrs": ["192.168.1.5:29203"], "cert_sha256": FP},
               "latency": "low", "talkback": ["Band talkback"]})
    }

    #[test]
    fn the_site_managers_answer_is_where_voice_is() {
        let v = VoiceInfo::from_json(&info()).unwrap();
        assert_eq!(v.https, "https://192.168.1.5:29203");
        assert_eq!(v.link_addrs, ["192.168.1.5:29203"]);
        assert_eq!((v.latency.as_str(), v.talkback.len()), ("low", 1));
        assert_eq!(VoiceInfo::from_json(&v.to_json()).unwrap(), v);
        assert!(VoiceInfo::from_json(&json!({"enabled": false})).is_err());
        assert!(VoiceInfo::from_json(&json!({})).is_err());
        assert!(VoiceInfo::from_json(&json!([])).is_err());
    }

    #[test]
    fn a_configuration_becomes_the_voice_clients() {
        let c = TalkbackConfig::from_json(&json!({"voice": info(), "token": " idn1.a.b ",
            "app": "Stage", "version": "1.0"}))
        .unwrap();
        // The site's only talkback channel when none is named.
        assert_eq!(c.channel_name().unwrap(), "Band talkback");
        let vc = c.voice_config().unwrap();
        assert_eq!(vc.credential, "idn1.a.b");
        assert_eq!(vc.urls, ["wss://192.168.1.5:29203/voice/ws"]);
        assert_eq!(vc.link, ["192.168.1.5:29203"]);
        assert_eq!(vc.cert_sha256.unwrap()[0], 0x3f);
        assert_eq!(vc.link_cert_sha256, vc.cert_sha256);
        assert_eq!((vc.app.as_str(), vc.app_version.as_str()), ("Stage", "1.0"));

        let mut none = c.clone();
        none.token = String::new();
        assert!(none.voice_config().is_err());
        let mut two = c.clone();
        two.voice.talkback.push("Choir talkback".into());
        assert!(two.channel_name().is_err());
        two.channel = "Choir talkback".into();
        assert_eq!(two.channel_name().unwrap(), "Choir talkback");
        let mut bad = c;
        bad.voice.cert_sha256 = "12".into();
        assert!(bad.voice_config().is_err());
    }

    /// `urls` first, then `https`, without repeats; `urls` alone (HTTPS off) is enough.
    #[test]
    fn the_answers_urls_come_first() {
        let mut v = info();
        v["urls"] = json!([
            "https://hub.example.com/voice",
            "https://192.168.1.5:29203/voice/",
            "https://hub.example.com/voice"
        ]);
        let i = VoiceInfo::from_json(&v).unwrap();
        assert_eq!(
            i.urls,
            [
                "https://hub.example.com/voice",
                "https://192.168.1.5:29203/voice"
            ]
        );
        assert_eq!(VoiceInfo::from_json(&i.to_json()).unwrap(), i);
        let c = TalkbackConfig::new(i, "idn1.a.b", "");
        assert_eq!(
            c.voice_config().unwrap().urls,
            [
                "wss://hub.example.com/voice/ws",
                "wss://192.168.1.5:29203/voice/ws"
            ]
        );
        let only =
            VoiceInfo::from_json(&json!({"urls": ["https://hub.example.com/voice"]})).unwrap();
        assert!(only.https.is_empty());
        let c = TalkbackConfig::new(only, "idn1.a.b", "Band talkback");
        assert_eq!(
            c.voice_config().unwrap().urls,
            ["wss://hub.example.com/voice/ws"]
        );
        assert!(VoiceInfo::from_json(&json!({"urls": []})).is_err());
        assert!(VoiceInfo::from_json(&json!({"urls": "x"})).is_err());
    }

    #[test]
    fn the_https_address_gets_voices_path() {
        assert_eq!(voice_base("https://h:29203"), "https://h:29203/voice");
        assert_eq!(voice_base("https://h:29203/"), "https://h:29203/voice");
        assert_eq!(
            voice_base("https://tunnel.example.com/voice"),
            "https://tunnel.example.com/voice"
        );
    }

    #[test]
    fn the_channel_is_found_by_name() {
        let chans = json!([
            {"id": 3, "name": "Dispatch", "talkback": false},
            {"id": 7, "name": "Band talkback", "talkback": true},
        ]);
        assert_eq!(find_channel(&chans, "Band talkback"), Ok(7));
        assert_eq!(find_channel(&chans, "band TALKBACK"), Ok(7));
        assert!(
            find_channel(&chans, "Dispatch")
                .unwrap_err()
                .contains("not a talkback")
        );
        assert!(find_channel(&chans, "Choir").is_err());
        assert!(find_channel(&Value::Null, "Band talkback").is_err());
        // Two of one name: the talkback channel, whichever comes first.
        let twice = json!([
            {"id": 3, "name": "Band", "talkback": false},
            {"id": 9, "name": "band", "talkback": true},
            {"id": 7, "name": "Band", "talkback": true},
        ]);
        assert_eq!(find_channel(&twice, "Band"), Ok(7));
        assert_eq!(find_channel(&twice, "BAND"), Ok(9));
    }

    #[test]
    fn a_password_goes_with_the_join() {
        let c = TalkbackConfig::from_json(&json!({"voice": info(), "token": "idn1.a.b",
            "password": "s3cret"}))
        .unwrap();
        assert_eq!(c.password.as_deref(), Some("s3cret"));
        let none = TalkbackConfig::from_json(&json!({"voice": info(), "token": "idn1.a.b",
            "password": ""}))
        .unwrap();
        assert_eq!(none.password, None);
        assert!(TalkbackConfig::from_json(&json!({"voice": info(), "password": 5})).is_err());

        let (inner, calls, _) = stand_in(Some("s3cret"));
        inner.on_event(hello(false, &[]));
        assert_eq!(calls.lock_ok()[1], Call::Join(7, Some("s3cret".into())));
    }

    /// Stereo in: mono out, a sample a frame, anything not a number as silence.
    #[test]
    fn the_microphone_is_made_mono() {
        let mut m = Mic::default();
        let stereo: Vec<f32> = (0..44_100).flat_map(|_| [0.5f32, 0.5]).collect();
        let mut n = 0;
        for c in stereo.chunks(882) {
            n += m.convert(c, 2).len();
        }
        assert_eq!(n, 44_100);
        let same = m.convert(&[0.25, f32::NAN, 0.75, 0.25], 2).to_vec();
        assert_eq!(same, [0.125, 0.5]);
    }

    #[test]
    fn events_and_status_are_json() {
        let e = TalkbackEvent::Refused {
            reason: "no".into(),
        };
        assert_eq!(e.to_json()["type"], "refused");
        let s = TalkbackStatus {
            channel: "Band talkback".into(),
            frame_ms: 10,
            ..TalkbackStatus::default()
        };
        let j = s.to_json();
        assert_eq!(
            (j["frame_ms"].as_u64(), j["transport"].is_null()),
            (Some(10), true)
        );
    }

    /// What the stand-in Voice session was asked.
    #[derive(Debug, Clone, PartialEq)]
    enum Call {
        Join(u32, Option<String>),
        Leave(u32),
        Talk(u32),
        TalkStop,
        Volume(u32),
    }

    #[derive(Default)]
    struct StandIn {
        calls: Arc<Mutex<Vec<Call>>>,
        stats: Arc<Mutex<Stats>>,
    }

    impl Voice for StandIn {
        fn join(&self, channel: u32, password: Option<&str>) {
            self.calls
                .lock_ok()
                .push(Call::Join(channel, password.map(str::to_owned)));
        }
        fn leave(&self, channel: u32) {
            self.calls.lock_ok().push(Call::Leave(channel));
        }
        fn talk_start(&self, channel: u32) {
            self.calls.lock_ok().push(Call::Talk(channel));
        }
        fn talk_stop(&self) {
            self.calls.lock_ok().push(Call::TalkStop);
        }
        fn set_channel_volume(&self, channel: u32, _gain: f32) {
            self.calls.lock_ok().push(Call::Volume(channel));
        }
        fn push_mic_f32(&self, _pcm: &[f32], _rate: u32) -> io::Result<()> {
            Ok(())
        }
        fn stats(&self) -> Stats {
            *self.stats.lock_ok()
        }
        fn channel_latency(&self, _channel: u32) -> Option<(idn_voice_client::Latency, u32)> {
            None
        }
        fn close(&self) {}
    }

    type Calls = Arc<Mutex<Vec<Call>>>;
    type Events = Arc<Mutex<Vec<TalkbackEvent>>>;

    /// Talkback's state machine over a stand-in session (no server): what it asked of
    /// the session and the events it gave the app.
    fn stand_in(password: Option<&str>) -> (Inner, Calls, Events) {
        let si = StandIn::default();
        let calls = si.calls.clone();
        let events: Events = Arc::default();
        let e2 = events.clone();
        let inner = Inner::new(
            "Band talkback".into(),
            password.map(str::to_owned),
            Box::new(si),
            Box::new(move |e: TalkbackEvent| e2.lock_ok().push(e)),
        );
        (inner, calls, events)
    }

    /// A `hello` listing the talkback channel (7) beside another; `joined` as the server
    /// gives it on a resumed session.
    fn hello(resumed: bool, joined: &[u32]) -> VoiceEvent {
        VoiceEvent::Hello {
            resumed,
            hello: json!({"t": "hello", "resumed": resumed,
                "channels": [{"id": 3, "name": "Dispatch", "talkback": false},
                             {"id": 7, "name": "Band talkback", "talkback": true}],
                "joined": joined.iter().map(|c| json!({"channel": c, "may_talk": true}))
                    .collect::<Vec<_>>()}),
        }
    }

    fn take<T>(m: &Arc<Mutex<Vec<T>>>) -> Vec<T> {
        std::mem::take(&mut *m.lock_ok())
    }

    fn talk(on: bool, why: Option<&str>) -> VoiceEvent {
        VoiceEvent::Talk {
            on,
            why: why.map(str::to_owned),
        }
    }

    #[test]
    fn the_channel_is_joined_once_and_a_held_talk_asked_once_through_a_reconnect() {
        let (inner, calls, events) = stand_in(None);
        inner.on_event(VoiceEvent::Connected(Transport::Quic));
        inner.on_event(hello(false, &[]));
        assert_eq!(take(&calls), [Call::Volume(7), Call::Join(7, None)]);
        assert_eq!(
            take(&events),
            [TalkbackEvent::Connected {
                transport: Transport::Quic
            }]
        );

        // Pressed before the join's answer: asked once it comes.
        inner.talk_start().unwrap();
        assert!(take(&calls).is_empty());
        inner.on_event(VoiceEvent::Joined {
            channel: 7,
            may_talk: true,
        });
        assert_eq!(take(&calls), [Call::Talk(7)]);
        inner.on_event(talk(true, None));
        assert_eq!(
            take(&events),
            [
                TalkbackEvent::Ready {
                    channel: 7,
                    may_talk: true
                },
                TalkbackEvent::Talking {
                    on: true,
                    why: None
                },
            ]
        );
        assert!(inner.status().talking);

        // The link drops; a fresh session: the client joins again and starts the held
        // talk again itself. Nothing asked here.
        inner.on_event(VoiceEvent::Reconnecting {
            attempt: 0,
            why: "timed out".into(),
        });
        assert!(!inner.status().talking && inner.status().held);
        inner.on_event(VoiceEvent::Connected(Transport::Quic));
        inner.on_event(hello(false, &[]));
        inner.on_event(VoiceEvent::Joined {
            channel: 7,
            may_talk: true,
        });
        inner.on_event(talk(false, Some("replaced")));
        inner.on_event(talk(true, None));
        assert_eq!(take(&calls), [Call::Volume(7)], "no join and no talk again");
        assert_eq!(
            take(&events),
            [
                TalkbackEvent::Lost {
                    reason: "timed out".into()
                },
                TalkbackEvent::Connected {
                    transport: Transport::Quic
                },
                TalkbackEvent::Ready {
                    channel: 7,
                    may_talk: true
                },
                TalkbackEvent::Talking {
                    on: true,
                    why: None
                },
            ]
        );

        // A resumed session kept the channel: nothing asked, joined at once.
        inner.on_event(VoiceEvent::Reconnecting {
            attempt: 0,
            why: "moved".into(),
        });
        inner.on_event(hello(true, &[7]));
        assert_eq!(take(&calls), [Call::Volume(7)]);
        let s = inner.status();
        assert!(s.joined && s.held);

        // Released, pressed again: a new talk.
        inner.talk_stop();
        inner.on_event(talk(false, Some("released")));
        inner.talk_start().unwrap();
        assert_eq!(take(&calls), [Call::TalkStop, Call::Talk(7)]);
    }

    #[test]
    fn a_talk_the_server_ends_or_refuses_is_over() {
        let (inner, calls, events) = stand_in(None);
        inner.on_event(hello(false, &[]));
        inner.on_event(VoiceEvent::Joined {
            channel: 7,
            may_talk: true,
        });
        inner.talk_start().unwrap();
        take(&calls);
        take(&events);
        // A lost link or no sound: the client starts it again, the app still holds it.
        inner.on_event(talk(false, Some("link lost")));
        assert!(inner.status().held);
        // A time limit: over, refused, not asked again on the next join.
        inner.on_event(talk(false, Some("time limit")));
        let ev = take(&events);
        assert!(
            matches!(&ev[1], TalkbackEvent::Refused { reason } if reason.contains("time limit"))
        );
        assert_eq!(
            ev[2],
            TalkbackEvent::Talking {
                on: false,
                why: Some("time limit".into())
            }
        );
        assert!(!inner.status().held);
        inner.on_event(VoiceEvent::Joined {
            channel: 7,
            may_talk: true,
        });
        assert!(take(&calls).is_empty());

        // The server refuses a talk asked: over. One not asked (an old one): nothing.
        inner.talk_start().unwrap();
        inner.on_event(VoiceEvent::Error {
            what: Some("talk".into()),
            error: "no".into(),
        });
        assert_eq!(
            take(&events)[1],
            TalkbackEvent::Refused {
                reason: "no".into()
            }
        );
        assert!(!inner.status().held);
        inner.on_event(VoiceEvent::Error {
            what: Some("talk".into()),
            error: "old".into(),
        });
        assert!(take(&events).is_empty());
    }

    #[test]
    fn a_user_who_may_not_talk_is_refused() {
        let (inner, calls, events) = stand_in(None);
        inner.on_event(hello(false, &[]));
        inner.talk_start().unwrap();
        inner.on_event(VoiceEvent::Joined {
            channel: 7,
            may_talk: false,
        });
        assert_eq!(
            take(&calls),
            [Call::Volume(7), Call::Join(7, None)],
            "no talk"
        );
        assert!(matches!(take(&events)[1], TalkbackEvent::Refused { .. }));
        assert!(matches!(inner.talk_start(), Err(Error::NotAllowed(_))));
    }

    /// A refusal of the channel lets a held talk go: a later join that may talk starts
    /// none nobody pressed for (bug run 2026-12).
    #[test]
    fn a_refused_channel_lets_the_held_talk_go() {
        let joined = |may_talk| VoiceEvent::Joined {
            channel: 7,
            may_talk,
        };
        // May not talk, then given the right: the next join asks nothing.
        let (inner, calls, _) = stand_in(None);
        inner.on_event(hello(false, &[]));
        inner.talk_start().unwrap();
        inner.on_event(joined(false));
        assert!(!inner.status().held);
        inner.on_event(VoiceEvent::Reconnecting {
            attempt: 0,
            why: "x".into(),
        });
        inner.on_event(hello(false, &[]));
        inner.on_event(joined(true));
        assert!(!take(&calls).contains(&Call::Talk(7)), "no talk asked");
        // Out of the channel while talking, joined again: nothing asked.
        inner.talk_start().unwrap();
        assert_eq!(take(&calls), [Call::Talk(7)]);
        inner.on_event(VoiceEvent::Left {
            channel: 7,
            why: "removed".into(),
        });
        assert!(!inner.status().held);
        inner.on_event(joined(true));
        assert!(take(&calls).is_empty());
        // The join refused.
        let (inner, calls, _) = stand_in(None);
        inner.on_event(hello(false, &[]));
        inner.talk_start().unwrap();
        inner.on_event(VoiceEvent::Error {
            what: Some("join".into()),
            error: "wrong password".into(),
        });
        assert!(!inner.status().held);
        inner.on_event(joined(true));
        assert!(!take(&calls).contains(&Call::Talk(7)));
        // No such channel at the hello.
        let (inner, calls, _) = stand_in(None);
        inner.talk_start().unwrap();
        inner.on_event(VoiceEvent::Hello {
            resumed: false,
            hello: json!({"channels": []}),
        });
        assert!(!inner.status().held);
        inner.on_event(hello(false, &[]));
        inner.on_event(joined(true));
        assert!(!take(&calls).contains(&Call::Talk(7)));
    }

    #[test]
    fn out_of_the_channel_it_is_joined_again_on_the_next_session() {
        let (inner, calls, events) = stand_in(None);
        inner.on_event(hello(false, &[]));
        inner.on_event(VoiceEvent::Joined {
            channel: 7,
            may_talk: true,
        });
        inner.on_event(VoiceEvent::Left {
            channel: 7,
            why: "removed".into(),
        });
        assert!(matches!(
            take(&events).last(),
            Some(TalkbackEvent::Refused { .. })
        ));
        take(&calls);
        inner.on_event(VoiceEvent::Reconnecting {
            attempt: 0,
            why: "x".into(),
        });
        inner.on_event(hello(false, &[]));
        assert_eq!(take(&calls), [Call::Volume(7), Call::Join(7, None)]);
    }

    #[test]
    fn a_channel_made_again_is_left_and_the_new_one_joined() {
        let (inner, calls, _) = stand_in(None);
        inner.on_event(hello(false, &[]));
        inner.on_event(VoiceEvent::Joined {
            channel: 7,
            may_talk: true,
        });
        inner.talk_start().unwrap();
        take(&calls);
        inner.on_event(VoiceEvent::Reconnecting {
            attempt: 0,
            why: "x".into(),
        });
        inner.on_event(VoiceEvent::Hello {
            resumed: false,
            hello: json!({"channels": [{"id": 8, "name": "Band talkback", "talkback": true}]}),
        });
        assert_eq!(
            take(&calls),
            [
                Call::Volume(8),
                Call::TalkStop,
                Call::Leave(7),
                Call::Join(8, None)
            ]
        );
        inner.on_event(VoiceEvent::Joined {
            channel: 8,
            may_talk: true,
        });
        assert_eq!(take(&calls), [Call::Talk(8)]);
    }

    #[test]
    fn closed_is_for_good_and_the_status_follows_the_clients_settings() {
        let si = StandIn::default();
        let stats = si.stats.clone();
        let inner = Inner::new(
            "Band talkback".into(),
            None,
            Box::new(si),
            Box::new(|_: TalkbackEvent| {}),
        );
        // A `settings` the client took in: shown without a reconnect.
        {
            let mut s = stats.lock_ok();
            s.latency = idn_voice_client::Latency::Low;
            s.frame_ms = 10;
        }
        assert_eq!(
            (inner.status().latency.as_str(), inner.status().frame_ms),
            ("low", 10)
        );
        inner.on_event(VoiceEvent::Closed {
            why: "token expired".into(),
        });
        assert!(inner.status().closed);
        assert!(matches!(inner.talk_start(), Err(Error::Closed)));
    }
}
