//! What the session knows (the link's timings, the channels, the talk held, `have`) and
//! what the app's calls and the session task share: the outbox, the microphone, the
//! speaker, where a microphone packet goes.

use super::data::{AppData, DataLink};
use crate::Config;
use crate::LockOk as _;
use crate::config::{
    Latency, ResumeState, TransportChoice, parse_fingerprint, parse_url, split_host_port,
};
use crate::conn::{Back, Conn, Endpoints, LinkTarget, LinkTimes};
use crate::event::{Event, Transport};
use crate::framing::datagram_message;
use crate::mic::Mic;
use crate::outbox::{Cmd, CmdLimits, Item, Outbox, TalkId};
use crate::speaker::{Ear, Speaker};
use crate::uplink::Uplink;
use idn_voice_audio::frame::uplink;
use idn_voice_audio::hello as H;
use serde_json::Value;
use std::cell::Cell;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Notify, watch};
use tokio::time::Instant;

/// The timings `hello` gives (`link`), with the configuration's until then.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Link {
    pub ping: Duration,
    pub idle: Duration,
    pub connect: Duration,
    pub retry: Duration,
    pub keepalive: Duration,
    /// QUIC offered by the site (`link.quic` not null).
    pub quic: bool,
}

impl Link {
    pub(super) fn from_config(c: &Config) -> Link {
        Link {
            ping: Duration::from_secs(H::PING_S.default.into()),
            idle: Duration::from_secs(H::IDLE_TIMEOUT_S.default.into()),
            connect: Duration::from_millis(c.link_connect_ms),
            retry: Duration::from_secs(c.link_retry_s),
            keepalive: Duration::from_millis(c.link_keepalive_ms),
            quic: true,
        }
    }

    /// `hello.link`'s values over these; each held to a sane least (a zero would spin) and
    /// most (a huge one would overflow the clock).
    pub(super) fn update(&mut self, l: &Value) {
        let get = |k: &str| l[k].as_u64();
        // Kept within the ranges the server checks its settings against (a huge value
        // would overflow the clock).
        if let Some(v) = get(H::PING_S.name) {
            self.ping = Duration::from_secs(H::PING_S.clamp(v));
        }
        if let Some(v) = get(H::IDLE_TIMEOUT_S.name) {
            self.idle = Duration::from_secs(H::IDLE_TIMEOUT_S.clamp(v));
        }
        if let Some(v) = get(H::LINK_CONNECT_MS.name) {
            self.connect = Duration::from_millis(H::LINK_CONNECT_MS.clamp(v));
        }
        if let Some(v) = get(H::LINK_RETRY_S.name) {
            self.retry = Duration::from_secs(H::LINK_RETRY_S.clamp(v));
        }
        if let Some(v) = get(H::LINK_KEEPALIVE_MS.name) {
            self.keepalive = Duration::from_millis(H::LINK_KEEPALIVE_MS.clamp(v));
        }
        if let Some(q) = l.get("quic") {
            self.quic = !q.is_null();
        }
    }

    pub(super) fn times(&self) -> LinkTimes {
        LinkTimes {
            keepalive: self.keepalive,
            idle: self.idle,
            connect: self.connect,
        }
    }
}

/// What the session knows.
pub(crate) struct State {
    pub token: Option<String>,
    /// The last `seq` received from each talker, and when it was heard.
    pub have: BTreeMap<u32, u32>,
    pub(super) heard: HashMap<u32, std::time::Instant>,
    pub link: Link,
    /// The link's addresses, certificate and server name as `hello` gives them
    /// (`link.quic`).
    pub(super) quic_addrs: Vec<String>,
    pub(super) quic_pin: Option<[u8; 32]>,
    pub(super) quic_server_name: Option<String>,
    pub transport: Option<Transport>,
    /// The connection is to the server pinned: QUIC (always pinned), or a WebSocket whose
    /// certificate matched `cert_sha256`. Only then is `hello`'s `link.quic` learnt.
    pub(super) pinned: bool,
    /// The talk the app holds: its number and command.
    pub talk: Option<(TalkId, Value)>,
    pub(super) driver: Option<Value>,
    pub(super) hellos: u64,
    /// The site's latency mode and frame length, ms (`hello`, `settings`): calls, talks to
    /// a person, all-calls and channels without their own.
    pub latency: Latency,
    pub frame_ms: u32,
    /// The channels this session may see, (id, name), from `hello` and `channels`.
    pub channels: Vec<(u32, String)>,
    /// Each listed channel's latency mode and frame length (its own, else the site's).
    pub(super) channel_sound: HashMap<u32, (Latency, u32)>,
    /// The channels the server says the app joined, each with its `join` command: joined
    /// again on a fresh session.
    pub(super) joined: BTreeMap<u32, String>,
    /// The app's joins sent or waiting, not yet answered, oldest first: remembered at
    /// the server's `joined`, forgotten at its refusal (`error`, `what` "join", naming the
    /// channel).
    pub(super) joining: VecDeque<Joining>,
    /// The channels whose joining again was refused for now, waiting for their next try.
    pub(super) rejoining: Vec<Rejoin>,
}

/// A join of the app's the server hasn't answered yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Joining {
    pub channel: u32,
    /// Its `join` command.
    pub cmd: String,
    /// The app left the channel since: its answer is still to come (and is taken as
    /// this join's), but it is not remembered.
    pub cancelled: bool,
    /// Joined again by the library on a fresh session (not the app's own join): how often
    /// that was refused for now, so far.
    pub again: Option<u32>,
}

/// A channel to be joined again after a wait ([`State::rejoining`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Rejoin {
    pub channel: u32,
    /// Its `join` command.
    pub cmd: String,
    /// How often it was refused for now.
    pub refused: u32,
    pub at: Instant,
}

impl State {
    /// The latency mode and frame length of a talk with this `talk` command: its
    /// channel's, else the site's (the server's `talking` says the same).
    pub fn sound_for(&self, talk: &Value) -> (Latency, u32) {
        talk["channel"]
            .as_u64()
            .and_then(|c| u32::try_from(c).ok())
            .and_then(|c| self.channel_sound.get(&c).copied())
            .unwrap_or((self.latency, self.frame_ms))
    }

    /// The held talk's latency mode and frame length; `None` while not talking.
    pub fn talk_sound(&self) -> Option<(Latency, u32)> {
        self.talk.as_ref().map(|(_, v)| self.sound_for(v))
    }

    pub fn resume(&self) -> Option<ResumeState> {
        let token = self.token.clone()?;
        let have = idn_voice_audio::have::format(self.have.iter().map(|(t, s)| (*t, *s)));
        Some(ResumeState { token, have })
    }
}

thread_local! {
    /// The client (its `Shared`'s address) whose event callback this thread runs; 0: none.
    static IN_CALLBACK: Cell<usize> = const { Cell::new(0) };
}

/// Whether this thread is inside `sh`'s event callback (not another client's).
pub(crate) fn in_callback(sh: &Shared) -> bool {
    IN_CALLBACK.with(Cell::get) == sh as *const Shared as usize
}

/// Where a microphone packet goes: the QUIC connection while on it, whether the talk's
/// mode (its channel's, else the site's) wants sound as datagrams there, and whether the
/// last connection was QUIC (kept while away: a WebSocket session holds its talk through
/// a dead zone, a QUIC one in a `datagram` talk doesn't).
#[derive(Default)]
pub(crate) struct Path {
    pub(super) quic: Option<quinn::Connection>,
    pub datagram: bool,
    pub(super) quic_last: bool,
}

/// Shared by the app's calls and the session task.
pub(crate) struct Shared {
    pub cfg: Config,
    events: Box<dyn Fn(Event) + Send + Sync>,
    /// Held while the callback runs: a close waits for one under way.
    pub cb: Mutex<()>,
    pub closed: AtomicBool,
    pub connected: AtomicBool,
    pub state: Mutex<State>,
    pub speaker: Arc<Speaker>,
    /// The app's audio thread's way to it, which never waits.
    pub ear: Ear,
    pub mic: Mutex<Mic>,
    /// The talk commands and microphone packets, in order (held while away).
    pub outbox: Mutex<Outbox>,
    /// Something was put in the outbox.
    pub out_ready: Notify,
    /// A `ping` wanted now: a talk's stream packets confirmed so its sound may move to
    /// datagrams without one overtaking them.
    pub ping_soon: Notify,
    pub close: watch::Sender<bool>,
    /// The network changed: the back-off's wait cut short (`net`); a WebSocket made
    /// before the change (`net_gen` counts them) given up (`net_drive`).
    pub net: Notify,
    pub net_gen: AtomicU64,
    pub net_drive: Notify,
    /// The app is awake again: the connection is checked at once (`wake_drive`), or a fresh
    /// try begun where there is none (`net`; `wake_gen` counts them).
    pub wake_gen: AtomicU64,
    pub wake_drive: Notify,
    pub endpoints: Mutex<Endpoints>,
    /// The busy answers from QUIC's port in a row (`link_busy`): it is tried again soon.
    pub busy: Mutex<idn_nat::upgrade::Busy>,
    /// What was handed to the connection's writer (sound and JSON), for how long a `ping`
    /// behind it may take. (Locked last: nothing else is while it is.)
    pub uplink: Mutex<Uplink>,
    pub path: Mutex<Path>,
    /// Sound messages sent and received as QUIC datagrams.
    pub datagrams_out: AtomicU64,
    pub datagrams_in: AtomicU64,
    /// App data: the requests waiting, and where the connection takes it.
    pub(super) data: Mutex<AppData>,
}

impl Shared {
    pub fn new(
        cfg: Config,
        events: Box<dyn Fn(Event) + Send + Sync>,
        close: watch::Sender<bool>,
    ) -> Shared {
        let state = State {
            token: cfg.resume.as_ref().map(|r| r.token.clone()),
            have: cfg
                .resume
                .as_ref()
                .map(|r| idn_voice_audio::have::parse(&r.have))
                .unwrap_or_default(),
            heard: HashMap::new(),
            link: Link::from_config(&cfg),
            quic_addrs: Vec::new(),
            quic_pin: None,
            quic_server_name: None,
            transport: None,
            pinned: false,
            talk: None,
            driver: None,
            hellos: 0,
            latency: Latency::Standard,
            frame_ms: 20,
            channels: Vec::new(),
            channel_sound: HashMap::new(),
            joined: BTreeMap::new(),
            joining: VecDeque::new(),
            rejoining: Vec::new(),
        };
        let outbox = Mutex::new(
            Outbox::new(Outbox::held_for(cfg.hold_mic_s), 20).with_cmd_limits(CmdLimits::of(&cfg)),
        );
        let mic = Mutex::new(Mic::new(cfg.fec_loss_pct));
        let busy = Mutex::new(idn_nat::upgrade::Busy::new(cfg.link_busy));
        Shared {
            outbox,
            out_ready: Notify::new(),
            ping_soon: Notify::new(),
            cfg,
            events,
            cb: Mutex::new(()),
            closed: AtomicBool::new(false),
            connected: AtomicBool::new(false),
            state: Mutex::new(state),
            speaker: Arc::new(Speaker::new()),
            ear: Ear::default(),
            mic,
            close,
            net: Notify::new(),
            net_gen: AtomicU64::new(0),
            net_drive: Notify::new(),
            wake_gen: AtomicU64::new(0),
            wake_drive: Notify::new(),
            endpoints: Mutex::new(Endpoints::default()),
            busy,
            uplink: Mutex::new(Uplink::new(Instant::now())),
            path: Mutex::new(Path::default()),
            datagrams_out: AtomicU64::new(0),
            datagrams_in: AtomicU64::new(0),
            data: Mutex::new(AppData::default()),
        }
    }

    /// To the app, unless closed; a panic in its callback is caught.
    pub fn emit(&self, e: Event) {
        self.in_turn(|| (self.events)(e));
    }

    /// The app's code `f` (its event callback, or what it gave for an answer) run in turn:
    /// one at a time, not once closed, a panic in it caught.
    pub(super) fn in_turn(&self, f: impl FnOnce()) {
        let _g = self.cb.lock_ok();
        if self.closed.load(Ordering::SeqCst) {
            return;
        }
        let before = IN_CALLBACK.with(|c| c.replace(self as *const Shared as usize));
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
        IN_CALLBACK.with(|c| c.set(before));
    }

    /// The reasons so far for a fresh try at connecting: the network changed, the app awake
    /// again.
    pub(super) fn try_gen(&self) -> u64 {
        self.net_gen.load(Ordering::SeqCst) + self.wake_gen.load(Ordering::SeqCst)
    }

    pub(super) fn link(&self) -> Link {
        self.state.lock_ok().link
    }

    /// Where QUIC goes, the pin it checks and the name it sends: the configuration's
    /// addresses, then `hello`'s (`link.quic`: its port on each server host, its
    /// addresses); the configuration's `link_cert_sha256` and `link_server_name`, else
    /// `hello`'s (learnt over a pinned connection only). None: QUIC isn't tried.
    pub(super) fn quic_target(&self) -> Option<LinkTarget> {
        if self.cfg.transport == TransportChoice::WebSocket {
            return None;
        }
        let st = self.state.lock_ok();
        // QUIC turned off by the site: tried again once offered. A QUIC-only client has
        // no WebSocket to hear that on, so it keeps trying QUIC at its back-off
        if !st.link.quic && self.cfg.transport != TransportChoice::Quic {
            return None;
        }
        let pin = self.cfg.link_cert_sha256.or(st.quic_pin)?;
        let mut addrs = self.cfg.link.clone();
        for a in &st.quic_addrs {
            if !addrs.contains(a) {
                addrs.push(a.clone());
            }
        }
        let server_name = self
            .cfg
            .link_server_name
            .clone()
            .or_else(|| st.quic_server_name.clone());
        (!addrs.is_empty()).then_some(LinkTarget {
            addrs,
            pin,
            server_name,
        })
    }

    /// As `quic_target().is_some()`, nothing copied: the session's loop asks it for every
    /// message it handles.
    pub(super) fn has_quic_target(&self) -> bool {
        if self.cfg.transport == TransportChoice::WebSocket {
            return false;
        }
        let st = self.state.lock_ok();
        (st.link.quic || self.cfg.transport == TransportChoice::Quic)
            && (self.cfg.link_cert_sha256.is_some() || st.quic_pin.is_some())
            && !(self.cfg.link.is_empty() && st.quic_addrs.is_empty())
    }

    /// `hello`'s `link.quic`: where the link is, its certificate's hash and the server name
    /// to send there.
    pub(super) fn learn_quic(&self, st: &mut State, q: &Value) {
        if !q.is_object() {
            return;
        }
        let mut addrs = Vec::new();
        if let Some(port) = q["port"].as_u64().filter(|p| (1..=65_535).contains(p)) {
            for u in self.cfg.urls.iter().filter_map(|u| parse_url(u)) {
                addrs.push(if u.host.contains(':') {
                    format!("[{}]:{port}", u.host)
                } else {
                    format!("{}:{port}", u.host)
                });
            }
        }
        for a in q["addrs"].as_array().into_iter().flatten() {
            if let Some(a) = a.as_str().filter(|a| split_host_port(a).is_some()) {
                addrs.push(a.to_owned());
            }
        }
        st.quic_addrs = addrs;
        if let Some(pin) = q["cert_sha256"].as_str().and_then(parse_fingerprint) {
            st.quic_pin = Some(pin);
        }
        st.quic_server_name = q["server_name"]
            .as_str()
            .and_then(crate::config::server_name);
    }

    /// What a new connection goes on with, and the link's settings.
    pub(super) fn back(&self) -> (Back, Link) {
        let (resume, link) = {
            let st = self.state.lock_ok();
            (st.resume(), st.link)
        };
        let data_from = self.data_from();
        (Back { resume, data_from }, link)
    }

    pub(super) fn connected_on(&self, conn: &Conn) {
        let mut st = self.state.lock_ok();
        st.transport = Some(conn.transport);
        st.pinned = conn.pinned;
        drop(st);
        let mut p = self.path.lock_ok();
        p.quic = conn.quic_connection();
        p.quic_last = conn.transport == Transport::Quic;
        drop(p);
        self.connected.store(true, Ordering::SeqCst);
        let quic = conn.transport == Transport::Quic;
        let data = DataLink::new(conn.data.clone(), conn.acks.clone(), quic);
        self.data_link(Some(data));
    }

    pub(super) fn disconnected(&self) {
        let mut st = self.state.lock_ok();
        st.transport = None;
        st.pinned = false;
        drop(st);
        self.path.lock_ok().quic = None;
        self.connected.store(false, Ordering::SeqCst);
        self.data_link(None);
    }

    /// One microphone packet of talk `talk`. In a `datagram` talk on QUIC: on the stream
    /// (the outbox) until the server's `talking on` for this talk's start has come and
    /// nothing of it waits there, then a QUIC datagram at once (`2`, the start's `n`, the
    /// packet's `seq`; one too big for the path, or one the connection won't take as a
    /// datagram, on the stream; one the connection lost is dropped, counted: no hold, no
    /// resend), and dropped, counted, while the QUIC link is down (a late burst is no use
    /// to a live talk). Otherwise (a WebSocket session on any site too) into the outbox:
    /// held while the link is down (unless `hold_mic_s` is 0), kept until confirmed.
    pub fn send_mic(&self, talk: TalkId, packet: &[u8]) {
        let (datagram, quic, quic_last) = {
            let p = self.path.lock_ok();
            (p.datagram, p.quic.clone(), p.quic_last)
        };
        let connected = self.connected.load(Ordering::SeqCst);
        if datagram && quic_last {
            let mut ob = self.outbox.lock_ok();
            let Some(q) = quic.filter(|_| connected) else {
                ob.drop_one();
                return;
            };
            if let Some((n, seq)) = ob.datagram_slot(talk) {
                let bytes = datagram_message(n, seq, packet);
                if q.max_datagram_size().is_some_and(|m| bytes.len() <= m) {
                    match q.send_datagram(bytes.into()) {
                        Ok(()) => {
                            ob.datagram_sent();
                            self.datagrams_out.fetch_add(1, Ordering::Relaxed);
                            return;
                        }
                        // (Its `seq` used: the server sees the gap as a loss.)
                        Err(quinn::SendDatagramError::ConnectionLost(_)) => {
                            ob.datagram_sent();
                            ob.drop_one();
                            return;
                        }
                        // Too big after all (the path's size fell), or not taken as a
                        // datagram: on the stream, its `seq` counted when it goes.
                        Err(_) => {}
                    }
                }
            }
            ob.push(Item::sound(talk, uplink(packet)));
            if ob.needs_ping() && ob.sound_unconfirmed(talk) {
                self.ping_soon.notify_one();
            }
            return;
        }
        let mut ob = self.outbox.lock_ok();
        if self.cfg.hold_mic_s > 0 || connected {
            ob.push(Item::sound(talk, uplink(packet)));
        } else {
            ob.drop_one();
        }
    }

    /// Whether the held talk's sound goes as datagrams, as its mode is now (a mode changed
    /// during a talk counts at once, as at the server; its frame length stays).
    pub fn talk_datagrams(&self) {
        let datagram = self.state.lock_ok().talk_sound().map(|(l, _)| l) == Some(Latency::Datagram);
        self.path.lock_ok().datagram = datagram;
    }

    /// The app joins `channel` with this `join` command: sent in order with the rest,
    /// remembered (joined again on a fresh session) once the server says `joined`.
    pub fn join(&self, channel: u32, join: &Value) {
        let json = join.to_string();
        // (Both under the outbox's lock: a fresh session's `hello` sees the join either
        // waiting there and pending, or neither.)
        let mut ob = self.outbox.lock_ok();
        // (A join is never dropped, nor counted against the others: nothing goes here.)
        ob.push_cmd(Cmd::new(json.clone()));
        self.state.lock_ok().joining.push_back(Joining {
            channel,
            cmd: json,
            cancelled: false,
            again: None,
        });
        drop(ob);
        self.out_ready.notify_one();
    }

    /// The app left `channel`: not joined again. Its joins not yet answered stay
    /// pending, marked, so their answers are still matched to them (a refusal of one
    /// took the next join's place, which was then never remembered).
    pub fn left(&self, channel: u32) {
        let mut st = self.state.lock_ok();
        st.joined.remove(&channel);
        st.rejoining.retain(|r| r.channel != channel);
        for j in st.joining.iter_mut().filter(|j| j.channel == channel) {
            j.cancelled = true;
        }
    }

    /// Commands the outbox's limits dropped (waited too long to go, too many waiting),
    /// each told to the app: [`Event::Error`] with the command's `t` as `what`. Called on
    /// the library's threads, never under the outbox's lock nor inside an app's call
    /// (events come one at a time on the library's threads).
    pub fn report_dropped_cmds(&self) {
        let gone = self.outbox.lock_ok().take_dropped_cmds();
        for d in gone {
            self.emit(Event::Error {
                what: Some(d.what).filter(|w| !w.is_empty()),
                error: d.why,
                code: None,
                channel: None,
            });
        }
    }

    /// The talk the app holds, by number.
    pub(super) fn held_talk(&self) -> Option<TalkId> {
        self.state.lock_ok().talk.as_ref().map(|(id, _)| *id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn resume_says_the_token_and_have() {
        let st = State {
            token: Some("tok".into()),
            have: idn_voice_audio::have::parse("17:204, 22:9,bad,3:x"),
            heard: HashMap::new(),
            link: Link::from_config(&Config::new("c")),
            quic_addrs: Vec::new(),
            quic_pin: None,
            quic_server_name: None,
            transport: None,
            pinned: false,
            talk: None,
            driver: None,
            hellos: 0,
            latency: Latency::Standard,
            frame_ms: 20,
            channels: Vec::new(),
            channel_sound: HashMap::new(),
            joined: BTreeMap::new(),
            joining: VecDeque::new(),
            rejoining: Vec::new(),
        };
        assert_eq!(
            st.resume(),
            Some(ResumeState {
                token: "tok".into(),
                have: "17:204,22:9".into()
            })
        );
    }

    #[test]
    fn hello_s_link_block_sets_the_timings() {
        let mut l = Link::from_config(&Config::new("c"));
        assert_eq!(l.connect, Duration::from_millis(3000));
        l.update(
            &json!({"ping_s": 5, "idle_timeout_s": 40, "link_connect_ms": 1500,
                         "link_retry_s": 30, "link_keepalive_ms": 4000, "quic": null,
                         "jitter_start_ms": 200}),
        );
        assert_eq!(
            l,
            Link {
                ping: Duration::from_secs(5),
                idle: Duration::from_secs(40),
                connect: Duration::from_millis(1500),
                retry: Duration::from_secs(30),
                keepalive: Duration::from_millis(4000),
                quic: false,
            }
        );
        // Zeros don't make a spinning timer: each is kept within the server's range.
        l.update(&json!({"ping_s": 0, "link_retry_s": 0, "link_connect_ms": u64::MAX}));
        assert_eq!((l.ping.as_secs(), l.retry.as_secs()), (2, 5));
        assert_eq!(l.connect, Duration::from_millis(30_000));
    }
}
