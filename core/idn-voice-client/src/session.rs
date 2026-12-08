//! The session's life on the library's runtime: connect (QUIC first, then the
//! WebSocket), read and answer, ping, notice a dead link, connect again with the newest
//! resume token and `have`, and while on the WebSocket try QUIC again every
//! `link_retry_s` (idn-nat's `upgrade` policy, with a fixed wait), moving the session over
//! when it connects. Every timing comes from
//! `hello`'s `link` block (the configuration's until the first `hello`); the latency mode
//! and the microphone's frame length from each channel's (its list entry's `latency` and
//! `frame_ms`), else the site's (`hello`'s and a `settings` message's), and a talk's
//! `talking`.

use crate::Config;
use crate::LockOk as _;
use crate::config::{
    Latency, ResumeState, TransportChoice, parse_fingerprint, parse_url, split_host_port,
};
use crate::conn::{self, Conn, Endpoints, LinkTarget, LinkTimes, Refused, Wire};
use crate::event::{Event, Talker, Transport};
use crate::framing::{AudioFrame, datagram_message};
use crate::mic::Mic;
use crate::outbox::{Item, Outbox, TalkId};
use crate::speaker::Speaker;
use idn_nat::upgrade::{self, Upgrade, UpgradeTimings};
use idn_voice_audio::frame::uplink;
use serde_json::{Value, json};
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout};

/// The longest wait any server-sent timing is taken as (one day).
const DAY_S: u64 = 86_400;

/// Talkers kept in `have` at most (the server's own cap): the least recently heard go.
const HAVE_MAX: usize = 256;
/// A connection that lived this long resets the back-off; a shorter one counts as a
/// failed try (a server that takes connections and drops them isn't hammered).
const LIVED: Duration = Duration::from_secs(5);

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
    fn from_config(c: &Config) -> Link {
        Link {
            ping: Duration::from_secs(10),
            idle: Duration::from_secs(30),
            connect: Duration::from_millis(c.link_connect_ms),
            retry: Duration::from_secs(c.link_retry_s),
            keepalive: Duration::from_millis(c.link_keepalive_ms),
            quic: true,
        }
    }

    /// `hello.link`'s values over these; each held to a sane least (a zero would spin) and
    /// most (a huge one would overflow the clock).
    fn update(&mut self, l: &Value) {
        let get = |k: &str| l[k].as_u64();
        if let Some(v) = get("ping_s") {
            self.ping = Duration::from_secs(v.clamp(1, DAY_S));
        }
        if let Some(v) = get("idle_timeout_s") {
            self.idle = Duration::from_secs(v.clamp(5, DAY_S));
        }
        if let Some(v) = get("link_connect_ms") {
            self.connect = Duration::from_millis(v.clamp(100, DAY_S * 1000));
        }
        if let Some(v) = get("link_retry_s") {
            // The client's own range (config): a huge wait would overflow the clock.
            self.retry = Duration::from_secs(v.clamp(1, 3_600));
        }
        if let Some(v) = get("link_keepalive_ms") {
            self.keepalive = Duration::from_millis(v.clamp(500, DAY_S * 1000));
        }
        if let Some(q) = l.get("quic") {
            self.quic = !q.is_null();
        }
    }

    fn times(&self) -> LinkTimes {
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
    heard: HashMap<u32, std::time::Instant>,
    pub link: Link,
    /// The link's addresses and certificate as `hello` gives them (`link.quic`).
    quic_addrs: Vec<String>,
    quic_pin: Option<[u8; 32]>,
    pub transport: Option<Transport>,
    /// The connection is to the server pinned: QUIC (always pinned), or a WebSocket whose
    /// certificate matched `cert_sha256`. Only then is `hello`'s `link.quic` learnt.
    pinned: bool,
    /// The talk the app holds: its number and command.
    pub talk: Option<(TalkId, Value)>,
    driver: Option<Value>,
    hellos: u64,
    /// The site's latency mode and frame length, ms (`hello`, `settings`): calls, talks to
    /// a person, all-calls and channels without their own.
    pub latency: Latency,
    pub frame_ms: u32,
    /// The channels this session may see, (id, name), from `hello` and `channels`.
    pub channels: Vec<(u32, String)>,
    /// Each listed channel's latency mode and frame length (its own, else the site's).
    channel_sound: HashMap<u32, (Latency, u32)>,
    /// The channels the server says the app joined, each with its `join` command: joined
    /// again on a fresh session.
    joined: BTreeMap<u32, String>,
    /// The app's joins sent or waiting, not yet answered, oldest first: remembered at
    /// the server's `joined`, forgotten at its refusal (`error`, `what` "join").
    joining: VecDeque<(u32, String)>,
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
        let have = self
            .have
            .iter()
            .map(|(t, s)| format!("{t}:{s}"))
            .collect::<Vec<_>>()
            .join(",");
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
    quic: Option<quinn::Connection>,
    pub datagram: bool,
    quic_last: bool,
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
    pub speaker: Mutex<Speaker>,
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
    pub endpoints: Mutex<Endpoints>,
    /// Bytes handed to the connection's writer (sound and JSON), for how long a `ping`
    /// behind them may take.
    pub written: AtomicU64,
    pub path: Mutex<Path>,
    /// Sound messages sent and received as QUIC datagrams.
    pub datagrams_out: AtomicU64,
    pub datagrams_in: AtomicU64,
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
                .map(|r| parse_have(&r.have))
                .unwrap_or_default(),
            heard: HashMap::new(),
            link: Link::from_config(&cfg),
            quic_addrs: Vec::new(),
            quic_pin: None,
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
        };
        let outbox = Mutex::new(Outbox::new(cfg.hold_mic_s, 20));
        let mic = Mutex::new(Mic::new(cfg.fec_loss_pct));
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
            speaker: Mutex::new(Speaker::new()),
            mic,
            close,
            net: Notify::new(),
            net_gen: AtomicU64::new(0),
            net_drive: Notify::new(),
            endpoints: Mutex::new(Endpoints::default()),
            written: AtomicU64::new(0),
            path: Mutex::new(Path::default()),
            datagrams_out: AtomicU64::new(0),
            datagrams_in: AtomicU64::new(0),
        }
    }

    /// To the app, unless closed; a panic in its callback is caught.
    pub fn emit(&self, e: Event) {
        let _g = self.cb.lock_ok();
        if self.closed.load(Ordering::SeqCst) {
            return;
        }
        let before = IN_CALLBACK.with(|c| c.replace(self as *const Shared as usize));
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (self.events)(e)));
        IN_CALLBACK.with(|c| c.set(before));
    }

    fn link(&self) -> Link {
        self.state.lock_ok().link
    }

    /// Where QUIC goes and the pin it checks: the configuration's addresses, then
    /// `hello`'s (`link.quic`: its port on each server host, its addresses); the
    /// configuration's `link_cert_sha256`, else `hello`'s (learnt over a pinned
    /// connection only). None: QUIC isn't tried.
    fn quic_target(&self) -> Option<LinkTarget> {
        if self.cfg.transport == TransportChoice::WebSocket {
            return None;
        }
        let st = self.state.lock_ok();
        if !st.link.quic {
            return None;
        }
        let pin = self.cfg.link_cert_sha256.or(st.quic_pin)?;
        let mut addrs = self.cfg.link.clone();
        for a in &st.quic_addrs {
            if !addrs.contains(a) {
                addrs.push(a.clone());
            }
        }
        (!addrs.is_empty()).then_some(LinkTarget { addrs, pin })
    }

    /// `hello`'s `link.quic`: where the link is, and its certificate's hash.
    fn learn_quic(&self, st: &mut State, q: &Value) {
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
    }

    fn connected_on(&self, conn: &Conn) {
        let mut st = self.state.lock_ok();
        st.transport = Some(conn.transport);
        st.pinned = conn.pinned;
        drop(st);
        let mut p = self.path.lock_ok();
        p.quic = conn.quic_connection();
        p.quic_last = conn.transport == Transport::Quic;
        drop(p);
        self.connected.store(true, Ordering::SeqCst);
    }

    fn disconnected(&self) {
        let mut st = self.state.lock_ok();
        st.transport = None;
        st.pinned = false;
        drop(st);
        self.path.lock_ok().quic = None;
        self.connected.store(false, Ordering::SeqCst);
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
            ob.push(Item::Sound {
                talk,
                bytes: uplink(packet),
            });
            if ob.sound_unconfirmed(talk) && ob.needs_ping() {
                self.ping_soon.notify_one();
            }
            return;
        }
        let mut ob = self.outbox.lock_ok();
        if self.cfg.hold_mic_s > 0 || connected {
            ob.push(Item::Sound {
                talk,
                bytes: uplink(packet),
            });
        } else {
            ob.drop_one();
        }
    }

    /// `latency` and `frame_ms` of a `hello` or `settings` message, where given: the
    /// site's, for the next talk's frames where its channel has no mode of its own (the
    /// microphone's and the outbox's limits are set at the talk's start, `Client::talk`:
    /// a talk on keeps its length).
    fn learn_latency(&self, v: &Value) {
        let latency = v["latency"].as_str().and_then(Latency::from_name);
        let frame_ms = v["frame_ms"].as_u64();
        if latency.is_none() && frame_ms.is_none() {
            return;
        }
        let mut st = self.state.lock_ok();
        if let Some(l) = latency {
            st.latency = l;
        }
        if let Some(f) = frame_ms {
            st.frame_ms = frame_of(f);
        }
    }

    /// Whether the held talk's sound goes as datagrams, as its mode is now (a mode changed
    /// during a talk counts at once, as at the server; its frame length stays).
    pub fn talk_datagrams(&self) {
        let datagram = self.state.lock_ok().talk_sound().map(|(l, _)| l) == Some(Latency::Datagram);
        self.path.lock_ok().datagram = datagram;
    }

    /// The server's `talking` on, with the talk's mode and frame length: where they aren't
    /// what the app's talk started with (a channel list not yet come), the microphone
    /// codes in the server's from now on.
    fn talking_sound(&self, v: &Value) {
        let Some(f) = v["frame_ms"].as_u64().map(frame_of) else {
            return;
        };
        let datagram =
            v["latency"].as_str().and_then(Latency::from_name) == Some(Latency::Datagram);
        let mut mic = self.mic.lock_ok();
        if self.state.lock_ok().talk.is_none() {
            return;
        }
        mic.set_frame_ms(f);
        self.outbox.lock_ok().set_frame_ms(f);
        self.path.lock_ok().datagram = datagram;
    }

    /// The app joins `channel` with this `join` command: sent in order with the rest,
    /// remembered (joined again on a fresh session) once the server says `joined`.
    pub fn join(&self, channel: u32, join: &Value) {
        let json = join.to_string();
        // (Both under the outbox's lock: a fresh session's `hello` sees the join either
        // waiting there and pending, or neither.)
        let mut ob = self.outbox.lock_ok();
        ob.push(Item::Cmd(json.clone()));
        self.state.lock_ok().joining.push_back((channel, json));
        drop(ob);
        self.out_ready.notify_one();
    }

    /// The app left `channel`, or the server took it out.
    pub fn left(&self, channel: u32) {
        let mut st = self.state.lock_ok();
        st.joined.remove(&channel);
        st.joining.retain(|(c, _)| *c != channel);
    }

    /// The server's `joined`: the app's join of `channel` is remembered (a channel the
    /// server joined it to of its own, with no join of the app's, isn't).
    fn on_joined(&self, channel: u32) {
        let mut st = self.state.lock_ok();
        if let Some(k) = st.joining.iter().position(|(c, _)| *c == channel)
            && let Some((_, cmd)) = st.joining.remove(k)
        {
            st.joined.insert(channel, cmd);
        }
    }

    /// A channel list (`hello`'s, `channels`): a channel remembered that is in it no
    /// longer (deleted, or no longer the session's to join) is forgotten.
    fn forget_unlisted(st: &mut State, channels: &Value) {
        let Some(list) = channels.as_array() else {
            return;
        };
        let listed: BTreeSet<u64> = list.iter().filter_map(|c| c["id"].as_u64()).collect();
        st.joined.retain(|c, _| listed.contains(&u64::from(*c)));
    }

    /// The joins a session's `hello` asks for, put in front of the outbox (`fresh`: a new
    /// session, in no channel). A fresh session joins again every channel remembered and
    /// every join pending that no longer waits in the outbox (sent, its answer lost with
    /// the connection), each once, all pending again until answered; one waiting is sent
    /// in its turn. A resumed one kept its channels (`hello`'s `joined`): those it no
    /// longer has are forgotten, and a join pending that it has and that no longer
    /// waits is remembered.
    fn rejoin(&self, v: &Value, fresh: bool) {
        let mut ob = self.outbox.lock_ok();
        let mut st = self.state.lock_ok();
        if fresh {
            Self::forget_unlisted(&mut st, &v["channels"]);
            let listed: Option<BTreeSet<u64>> = v["channels"]
                .as_array()
                .map(|l| l.iter().filter_map(|c| c["id"].as_u64()).collect());
            let shown = |c: u32| listed.as_ref().is_none_or(|l| l.contains(&u64::from(c)));
            // Every join waiting in the outbox (unconfirmed ones put back by the reconnect
            // among them) taken out: the channels still meant are joined again once each,
            // in front of the held talk; a join the server refused meanwhile is not.
            ob.take_cmds(|c| serde_json::from_str::<Value>(c).is_ok_and(|v| v["t"] == "join"));
            let joined = std::mem::take(&mut st.joined);
            let joining = std::mem::take(&mut st.joining);
            let mut again: VecDeque<(u32, String)> = VecDeque::new();
            for (c, cmd) in joined.into_iter().chain(joining) {
                if shown(c) && !again.iter().any(|(a, _)| *a == c) {
                    again.push_back((c, cmd));
                }
            }
            let cmds: Vec<String> = again.iter().map(|(_, cmd)| cmd.clone()).collect();
            st.joining = again;
            drop(st);
            if !cmds.is_empty() {
                ob.push_front_cmds(cmds);
            }
        } else if let Some(list) = v["joined"].as_array() {
            let has: BTreeSet<u64> = list.iter().filter_map(|j| j["channel"].as_u64()).collect();
            st.joined.retain(|c, _| has.contains(&u64::from(*c)));
            let joining = std::mem::take(&mut st.joining);
            for (c, cmd) in joining {
                if has.contains(&u64::from(c)) && !ob.queued_cmd(&cmd) {
                    st.joined.insert(c, cmd);
                } else {
                    st.joining.push_back((c, cmd));
                }
            }
        }
    }

    /// The channels' ids and names, from a channel list.
    fn learn_channels(&self, channels: &Value) {
        let Some(list) = channels.as_array() else {
            return;
        };
        let named = list
            .iter()
            .filter_map(|c| {
                Some((
                    u32::try_from(c["id"].as_u64()?).ok()?,
                    c["name"].as_str().unwrap_or_default().to_owned(),
                ))
            })
            .collect();
        let mut st = self.state.lock_ok();
        // Each channel's mode and frame length (a list without them: the site's).
        let site = (st.latency, st.frame_ms);
        st.channel_sound = list
            .iter()
            .filter_map(|c| {
                let id = u32::try_from(c["id"].as_u64()?).ok()?;
                let latency = c["latency"].as_str().and_then(Latency::from_name);
                let frame = c["frame_ms"].as_u64().map(frame_of);
                Some((id, (latency.unwrap_or(site.0), frame.unwrap_or(site.1))))
            })
            .collect();
        st.channels = named;
        drop(st);
        self.talk_datagrams();
    }

    /// The talk the app holds, by number.
    fn held_talk(&self) -> Option<TalkId> {
        self.state.lock_ok().talk.as_ref().map(|(id, _)| *id)
    }

    /// Talk `t` ended by the server for good: what waits of it goes (counted), and if the
    /// app still holds that talk (not a newer one) the microphone stops.
    fn talk_ended(&self, t: TalkId) {
        {
            let mut st = self.state.lock_ok();
            if st.talk.as_ref().is_some_and(|(id, _)| *id == t) {
                st.talk = None;
            } else {
                drop(st);
                self.outbox.lock_ok().end_talk(t);
                return;
            }
        }
        self.mic.lock_ok().clear();
        self.outbox.lock_ok().end_talk(t);
    }

    /// The server ended talk `t` while connected for a reason not the talk's own (no
    /// sound came during a dead zone, the link lost, a move between connections): its
    /// packets it dropped go again, the talk started again first; so is a talk the app
    /// still holds with none waiting. Otherwise the talk is over.
    fn talk_interrupted(&self, t: TalkId) {
        // (Only `t` itself: a newer talk the app started has its own start queued.)
        let held = self.held_talk().filter(|h| *h == t);
        let again = self.outbox.lock_ok().interrupted(t, held);
        if again {
            self.out_ready.notify_one();
        } else {
            self.talk_ended(t);
        }
    }

    /// A sound frame from the server.
    fn on_sound(&self, b: &[u8]) {
        let Some(f) = AudioFrame::parse(b) else {
            return;
        };
        if f.talker != 0 && f.kind != 2 {
            let mut st = self.state.lock_ok();
            st.have.insert(f.talker, f.seq);
            st.heard.insert(f.talker, std::time::Instant::now());
            if st.have.len() > HAVE_MAX {
                let oldest = st.heard.iter().min_by_key(|(_, at)| **at).map(|(t, _)| *t);
                if let Some(o) = oldest {
                    st.have.remove(&o);
                    st.heard.remove(&o);
                }
            }
        }
        // (An app that only talks: let go at once.)
        if self.cfg.listen {
            self.speaker
                .lock_ok()
                .put((f.kind, f.talker, f.channel), f.seq, f.packet.to_vec());
        }
    }

    /// The jitter settings from `hello`'s `link` and each channel (a low-latency site's
    /// start comes in each channel's: as low as 10 ms).
    fn jitter_settings(&self, site: &Value, channels: &Value) {
        let site = (
            ms(site, "jitter_start_ms").unwrap_or(200),
            ms(site, "jitter_max_ms").unwrap_or(2000),
        );
        let mut each = HashMap::new();
        for c in channels.as_array().into_iter().flatten() {
            if let Some(id) = c["id"].as_u64() {
                each.insert(
                    id as u32,
                    (
                        ms(c, "jitter_start_ms").unwrap_or(site.0),
                        ms(c, "jitter_max_ms").unwrap_or(site.1),
                    ),
                );
            }
        }
        self.speaker.lock_ok().set_limits(site, each);
    }

    /// A `settings` or `link` message's `link` block: the site's jitter settings where it
    /// gives them (the channels' own kept until a channel list comes).
    fn site_jitter(&self, link: &Value) {
        let mut sp = self.speaker.lock_ok();
        let (start, max) = sp.site_limits();
        let site = (
            ms(link, "jitter_start_ms").unwrap_or(start),
            ms(link, "jitter_max_ms").unwrap_or(max),
        );
        if site != (start, max) {
            sp.set_site_limits(site);
        }
    }

    /// A `hello`: the token, `have` afresh for a new session, the timings, the driver
    /// (`first`: the connection's first). (A held talk is started again by the outbox.)
    fn on_hello(&self, v: Value, first: bool, out: &mut Handled) {
        let resumed = v["resumed"].as_bool() == Some(true);
        let again;
        let driver_changed = {
            let mut st = self.state.lock_ok();
            st.hellos += 1;
            if let Some(t) = v["resume"].as_str() {
                st.token = Some(t.to_owned());
            }
            if first && !resumed {
                st.have.clear();
                st.heard.clear();
            }
            // A fresh session is in no channel: the app's are joined again, in front of
            // anything waiting (a held talk's start among it). A resumed one kept them
            // (those it no longer has forgotten). (Once the state's lock is let go: the
            // outbox's is taken first.)
            again = first && st.hellos > 1;
            st.link.update(&v["link"]);
            // (Where the link is, and what to pin there, only from a server pinned.)
            if st.pinned {
                self.learn_quic(&mut st, &v["link"]["quic"]);
            }
            let driver = v["me"]["driver"].clone();
            let driver = (!driver.is_null()).then_some(driver);
            let changed = st.hellos > 1 && driver != st.driver;
            st.driver = driver.clone();
            changed.then_some(driver)
        };
        if again {
            self.rejoin(&v, !resumed);
        }
        self.learn_latency(&v);
        self.learn_channels(&v["channels"]);
        self.jitter_settings(&v["link"], &v["channels"]);
        out.hello = true;
        self.emit(Event::Hello { resumed, hello: v });
        if let Some(driver) = driver_changed {
            self.emit(Event::Driver { driver });
        }
    }

    /// One JSON message from the server.
    fn on_json(&self, text: &str, first: bool) -> Handled {
        let mut out = Handled::default();
        let Ok(v) = serde_json::from_str::<Value>(text) else {
            return out;
        };
        let channel = v["channel"].as_u64().unwrap_or(0) as u32;
        match v["t"].as_str().unwrap_or_default() {
            "hello" => self.on_hello(v, first, &mut out),
            // The site's link changed (§V.14: QUIC turned on or off): the new `link`
            // block, as `hello` gives it. With QUIC offered again, a session on the
            // WebSocket tries it at its next `link_retry_s`.
            "link" => {
                {
                    let mut st = self.state.lock_ok();
                    st.link.update(&v["link"]);
                    if st.pinned {
                        self.learn_quic(&mut st, &v["link"]["quic"]);
                    }
                }
                self.site_jitter(&v["link"]);
                out.hello = true;
                out.quic_offered = v["link"]["quic"].is_object();
            }
            "pong" => {
                self.outbox.lock_ok().pong();
                out.pong = true;
            }
            "bye" => out.bye = Some(v["why"].as_str().unwrap_or("ended").to_owned()),
            "joined" => {
                self.on_joined(channel);
                self.emit(Event::Joined {
                    channel,
                    may_talk: v["may_talk"].as_bool().unwrap_or(false),
                })
            }
            "left" => {
                self.left(channel);
                self.emit(Event::Left {
                    channel,
                    why: v["why"].as_str().unwrap_or_default().to_owned(),
                })
            }
            "talkers" => {
                let talkers = v["talkers"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|t| Talker {
                        sid: t["sid"].as_u64().unwrap_or(0) as u32,
                        name: t["name"].as_str().unwrap_or_default().to_owned(),
                    })
                    .collect();
                self.emit(Event::Talking { channel, talkers });
            }
            "talking" => {
                let on = v["on"].as_bool() == Some(true);
                let why = v["why"].as_str().map(str::to_owned);
                // Ended by the app itself: nothing to do. By a lost link, or no sound
                // while away: started again (the packets held go after it). By the
                // server otherwise (a time limit, taken…): the app's talk is over.
                match (on, why.as_deref()) {
                    (true, _) => {
                        self.talking_sound(&v);
                        let n = v["n"].as_u64().and_then(|n| u32::try_from(n).ok());
                        self.outbox.lock_ok().talking_on(n)
                    }
                    (false, Some("released" | "replaced" | "a new recording") | None) => {
                        self.outbox.lock_ok().released()
                    }
                    (false, Some("link lost" | "no sound")) => {
                        // (None: the end of a talk before this connection's; nothing.)
                        let t = self.outbox.lock_ok().server_ended();
                        if let Some(t) = t {
                            self.talk_interrupted(t);
                        }
                    }
                    (false, Some(_)) => {
                        let t = self.outbox.lock_ok().server_ended();
                        if let Some(t) = t {
                            self.talk_ended(t);
                        }
                    }
                }
                self.emit(Event::Talk { on, why });
            }
            // Half duplex, someone has the floor: the start refused.
            "busy" => {
                let t = self.outbox.lock_ok().refused();
                if let Some(t) = t {
                    self.talk_ended(t);
                }
                self.emit(Event::Talk {
                    on: false,
                    why: Some("busy".into()),
                });
                self.emit(Event::Other(v));
            }
            // Dispatch took the floor (a `talking` off follows or came: whichever first).
            "taken" => {
                let t = self.outbox.lock_ok().server_ended();
                if let Some(t) = t {
                    self.talk_ended(t);
                }
                self.emit(Event::Other(v));
            }
            // A replay's last frame: the next replay's numbers start again.
            "replay_end" => {
                self.speaker.lock_ok().replay_ended();
                self.emit(Event::Other(v));
            }
            "message" => self.emit(Event::Message(v["message"].clone())),
            "sos" | "sos_sent" | "sos_ack" => self.emit(Event::Sos(v)),
            "error" => {
                let what = v["what"].as_str().map(str::to_owned);
                if what.as_deref() == Some("talk") {
                    let t = self.outbox.lock_ok().refused();
                    if let Some(t) = t {
                        self.talk_ended(t);
                    }
                }
                // A join refused (no such channel, a wrong password, no right): the
                // oldest pending (the server answers in order), not joined again.
                if what.as_deref() == Some("join") {
                    self.state.lock_ok().joining.pop_front();
                }
                self.emit(Event::Error {
                    what,
                    error: v["error"].as_str().unwrap_or_default().to_owned(),
                });
            }
            "channels" => {
                let (start, max) = self.speaker.lock_ok().site_limits();
                let site = json!({"jitter_start_ms": start, "jitter_max_ms": max});
                self.learn_channels(&v["channels"]);
                Self::forget_unlisted(&mut self.state.lock_ok(), &v["channels"]);
                self.jitter_settings(&site, &v["channels"]);
                self.emit(Event::Other(v));
            }
            // The site's settings changed: the latency mode and frame length for the next
            // talk (and the channels' jitter settings, where it gives them).
            "settings" => {
                self.learn_latency(&v);
                self.talk_datagrams();
                if v["link"].is_object() {
                    {
                        let mut st = self.state.lock_ok();
                        st.link.update(&v["link"]);
                        if st.pinned {
                            self.learn_quic(&mut st, &v["link"]["quic"]);
                        }
                    }
                    // The site's jitter start (lower in `low` and `datagram`): for every
                    // stream, a call's and a talk to a person's (channel 0) too.
                    self.site_jitter(&v["link"]);
                    out.quic_offered = v["link"]["quic"].is_object();
                }
                if v["channels"].is_array() {
                    let (start, max) = self.speaker.lock_ok().site_limits();
                    let site = json!({"jitter_start_ms": start, "jitter_max_ms": max});
                    self.learn_channels(&v["channels"]);
                    self.jitter_settings(&site, &v["channels"]);
                }
                out.hello = true;
                self.emit(Event::Other(v));
            }
            _ => self.emit(Event::Other(v)),
        }
        out
    }
}

/// What handling a message asks of the connection.
#[derive(Default)]
pub(crate) struct Handled {
    /// The server ended the session (`bye`).
    pub bye: Option<String>,
    /// A `hello` or `link` came (timings may have changed).
    pub hello: bool,
    /// A `pong` came (the oldest ping answered).
    pub pong: bool,
    /// A `link` message offered QUIC (the site turned it on again).
    pub quic_offered: bool,
}

/// A jitter setting, ms, held to 10 ms – 20 s.
/// A frame length as the server gives it: one of [`crate::FRAME_MS_CHOICES`], else the
/// standard one.
fn frame_of(ms: u64) -> u32 {
    crate::FRAME_MS_CHOICES
        .into_iter()
        .find(|f| u64::from(*f) == ms)
        .unwrap_or(crate::FRAME_MS_CHOICES[0])
}

fn ms(v: &Value, k: &str) -> Option<u32> {
    v[k].as_u64().map(|n| n.clamp(10, 20_000) as u32)
}

/// `TALKER:SEQ,…` read (what can't be read is left out).
pub(crate) fn parse_have(s: &str) -> BTreeMap<u32, u32> {
    s.split(',')
        .filter_map(|p| {
            let (t, q) = p.trim().split_once(':')?;
            Some((t.parse().ok()?, q.parse().ok()?))
        })
        .collect()
}

/// A task aborted when dropped.
struct Task<T>(JoinHandle<T>);

impl<T> Drop for Task<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl<T> Future for Task<T> {
    type Output = Option<T>;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<T>> {
        Pin::new(&mut self.0).poll(cx).map(Result::ok)
    }
}

/// A candidate's result, or never while there is none.
async fn finished<T>(c: &mut Option<Task<T>>) -> Option<T> {
    match c {
        Some(t) => t.await,
        None => std::future::pending().await,
    }
}

type Connected = Result<(Conn, Value), Refused>;

/// One connection made: QUIC first (within `link_connect_ms`), then each WebSocket.
async fn connect(sh: &Shared) -> Connected {
    let (resume, link) = {
        let st = sh.state.lock_ok();
        (st.resume(), st.link)
    };
    let cfg = &sh.cfg;
    let mut last = None;
    if let Some(to) = sh.quic_target() {
        match timeout(
            to.budget(link.connect),
            conn::quic(cfg, &to, &sh.endpoints, link.times(), resume.as_ref()),
        )
        .await
        {
            Ok(Ok(c)) => return Ok(c),
            Ok(Err(e)) => last = Some(e),
            Err(_) => {
                last = Some(Refused::Other(format!(
                    "QUIC: no answer in {} ms",
                    link.connect.as_millis()
                )))
            }
        }
    }
    if cfg.transport != TransportChoice::Quic {
        let within = Duration::from_millis(cfg.ws_connect_ms);
        for url in &cfg.urls {
            match timeout(within, conn::websocket(cfg, url, resume.as_ref())).await {
                Ok(Ok(c)) => return Ok(c),
                Ok(Err(Refused::Credential(e))) => return Err(Refused::Credential(e)),
                Ok(Err(e)) => last = Some(e),
                Err(_) => {
                    last = Some(Refused::Other(format!(
                        "{url}: no answer in {} ms",
                        cfg.ws_connect_ms
                    )))
                }
            }
        }
    }
    Err(last.unwrap_or_else(|| Refused::Other("nowhere to connect".into())))
}

/// At most this many connection tries at once while reconnecting.
const TRIES: usize = 3;

/// [`connect`], a fresh try started every `retry_overlap_ms` while the earlier ones
/// still wait (at most [`TRIES`] at once), the first connection taken. A try begun in a
/// dead zone (its packets lost) no longer holds the session for its whole timeout after
/// the network is back (lab 597(e): 10 s more of the talk lost). Tries that fail at once
/// (refused) aren't overlapped: once none is left waiting, the back-off.
/// Each try's result with the network changes counted when it began (a change after
/// that gives up the WebSocket it makes; one before it is no reason).
async fn connect_overlapped(sh: &Shared) -> Result<(Conn, Value, u64), Refused> {
    use futures_util::stream::{FuturesUnordered, StreamExt};
    let one = move || async move {
        let net_at = sh.net_gen.load(Ordering::SeqCst);
        connect(sh).await.map(|(c, hello)| (c, hello, net_at))
    };
    let mut tries = FuturesUnordered::new();
    tries.push(one());
    let gap = Duration::from_millis(sh.cfg.retry_overlap_ms);
    if gap.is_zero() {
        return tries.next().await.expect("one try");
    }
    let mut more = every(Instant::now() + gap, gap);
    // The network changes counted when the newest try began: a wakeup for a change
    // from before it (a permit left from while connected) starts nothing.
    let mut newest = sh.net_gen.load(Ordering::SeqCst);
    loop {
        tokio::select! {
            Some(r) = tries.next() => match r {
                Ok(c) => return Ok(c),
                Err(Refused::Credential(e)) => return Err(Refused::Credential(e)),
                Err(e) if tries.is_empty() => return Err(e),
                Err(_) => {}
            },
            _ = more.tick(), if tries.len() < TRIES => {
                newest = sh.net_gen.load(Ordering::SeqCst);
                tries.push(one());
            }
            // A new network since the newest try began: a try on it now, not after the
            // ones begun on the old one give up (one more than the usual most).
            _ = sh.net.notified(), if tries.len() <= TRIES => {
                let now = sh.net_gen.load(Ordering::SeqCst);
                if now > newest {
                    newest = now;
                    tries.push(one());
                }
            }
        }
    }
}

/// How a connection ended.
enum End {
    /// The app closed the client.
    Closed,
    /// The server ended the session for good (`bye`).
    Bye(String),
    /// The link went: connect again and resume.
    Dropped(String),
}

/// The first wait after a failure, and the longest (VOICE-CLIENT.md §6).
const RETRY_FIRST: Duration = Duration::from_secs(1);
const RETRY_MOST: Duration = Duration::from_secs(10);

/// The wait before the `attempt`th try after failures: 1, 2, 4, 8, then 10 s
/// (VOICE-CLIENT.md §6), by the shared back-off.
pub(crate) fn backoff(attempt: u32) -> Duration {
    let mut b = idn_common::backoff::Backoff::new(RETRY_FIRST, RETRY_MOST);
    (1..=attempt)
        .map(|_| b.next())
        .last()
        .unwrap_or(Duration::ZERO)
}

/// The session until closed or ended for good.
pub(crate) async fn run(sh: Arc<Shared>, mut close: watch::Receiver<bool>) {
    let mut attempt = 0u32;
    // Sessions taken by another connection of this handset, in a row.
    let mut taken = 0u32;
    loop {
        let r = tokio::select! {
            r = connect_overlapped(&sh) => r,
            _ = async { let _ = close.wait_for(|c| *c).await; } => break,
        };
        let why = match r {
            Ok((c, hello, net_at)) => {
                let began = Instant::now();
                match drive(&sh, c, hello, net_at, &mut close).await {
                    End::Closed => break,
                    End::Bye(why) => {
                        sh.emit(Event::Closed { why });
                        break;
                    }
                    End::Dropped(why) => {
                        // Held from now until the next connection; what wasn't
                        // confirmed goes again then.
                        sh.disconnected();
                        requeue(&sh);
                        // Taken by another connection of this handset just after
                        // connecting: one of this client's own overlapping tries, which
                        // land within moments of each other: resumed at once, not
                        // counted. Resumed elsewhere later, three times in a row with no
                        // other end between: another copy of the app holds this
                        // session's token, and the two would take it from each other
                        // for good: this one ends.
                        let own_try = (why == RESUMED_ELSEWHERE || why == TAKEN_OVER)
                            && began.elapsed() < LIVED;
                        if why == RESUMED_ELSEWHERE && !own_try {
                            taken = if began.elapsed() > Duration::from_secs(60) {
                                1
                            } else {
                                taken + 1
                            };
                            if taken >= 3 {
                                sh.emit(Event::Closed {
                                    why: "another connection of this handset keeps taking its session".into(),
                                });
                                break;
                            }
                        } else if !own_try {
                            taken = 0;
                        }
                        if began.elapsed() >= LIVED || why == QUIC_OFF || own_try {
                            attempt = 0;
                            sh.emit(Event::Reconnecting { attempt, why });
                            continue;
                        }
                        why
                    }
                }
            }
            Err(Refused::Credential(why)) => {
                sh.emit(Event::Error {
                    what: None,
                    error: why.clone(),
                });
                sh.emit(Event::Closed { why });
                break;
            }
            Err(Refused::Other(why)) => why,
        };
        attempt += 1;
        sh.emit(Event::Reconnecting { attempt, why });
        tokio::select! {
            _ = tokio::time::sleep(backoff(attempt)) => {}
            _ = sh.net.notified() => {}
            _ = async { let _ = close.wait_for(|c| *c).await; } => break,
        }
    }
    sh.disconnected();
}

/// The `bye` of a session resumed on another connection.
const RESUMED_ELSEWHERE: &str = "resumed on another connection";

/// The `bye` of a session another connection of the same handset took over.
const TAKEN_OVER: &str = "this handset connected again";

/// The `bye` ending QUIC sessions when the site turns its link off (VOICE-CLIENT.md §12
/// step 5): resumed on the WebSocket at once, QUIC not tried until a `hello` offers it.
const QUIC_OFF: &str = "QUIC is off on this site";

/// Byes after which the session is resumed rather than ended: a client too far behind,
/// a resume onto another connection (a move-over this side gave up on), and QUIC turned
/// off at the site.
fn resumable(why: &str) -> bool {
    matches!(why, "too far behind" | RESUMED_ELSEWHERE | QUIC_OFF)
}

/// How long a `ping` may go unanswered, with nothing else from the server either, before
/// the link counts as dead: the time a connection is given (`link_connect_ms`), at least
/// 2 s. QUIC's own idle timeout (30 s) alone let a path that died without a word (UDP
/// blocked mid-talk) hold the session on it that long.
fn unanswered(link: &Link) -> Duration {
    link.connect.max(Duration::from_secs(2))
}

/// When to try QUIC after a `link` message offers it: 1 s, plus up to 4 s more that
/// differs between clients.
fn offered_soon() -> Duration {
    upgrade::spread(Duration::from_secs(1), Duration::from_secs(4))
}

/// The QUIC retry policy on the WebSocket: `link_retry_s` after each try, not growing. A
/// QUIC link that ends ends the connection (the next one starts its own), so `stable`
/// isn't used.
fn retry_timings(link: &Link) -> UpgradeTimings {
    UpgradeTimings::fixed(link.retry)
}

/// A timer from `start` every `period`; ticks missed (a stalled loop, a branch turned
/// off for a while) are not made up in a burst.
fn every(start: Instant, period: Duration) -> tokio::time::Interval {
    let mut i = tokio::time::interval_at(start, period);
    i.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    i
}

/// Sends what the outbox holds into `conn`, in order: commands as they come up, live
/// packets at once, a backlog one packet a call (`paced`: the pace's tick; not paced, a
/// backlog waits for it). A full writer leaves the rest for later.
fn drain(sh: &Shared, conn: &Conn, paced: bool) {
    let mut ob = sh.outbox.lock_ok();
    let backlog = ob.backlog();
    if backlog && !paced {
        return;
    }
    let mut sounds = 0;
    while let Some(item) = ob.front() {
        let w = match item {
            // (Each start with the number it gets as it goes.)
            Item::Talk { json, on: true, .. } => Wire::Json(ob.start_json(json)),
            Item::Talk { json, .. } | Item::Cmd(json) => Wire::Json(json.clone()),
            Item::Sound { .. } if backlog && sounds == 1 => break,
            Item::Sound { bytes, .. } => {
                sounds += 1;
                Wire::Sound(bytes.clone())
            }
        };
        let n = match &w {
            Wire::Json(t) => t.len(),
            Wire::Sound(b) | Wire::Datagram(b) => b.len(),
        };
        if conn.tx.try_send(w).is_err() {
            break;
        }
        sh.written.fetch_add(n as u64 + 8, Ordering::Relaxed);
        ob.sent();
    }
}

/// A `ping`, marked in the outbox: its `pong` confirms what was sent before it. Not
/// sent while the writer's queue is full (a slow uplink still sending what came before:
/// the loop isn't held up, and the idle timeout still counts): None. Sent: when, and
/// the bytes written up to it.
fn ping(sh: &Shared, conn: &Conn) -> Option<(Instant, u64)> {
    let p = Wire::Json(json!({"t": "ping"}).to_string());
    conn.tx.try_send(p).ok()?;
    sh.outbox.lock_ok().ping();
    Some((Instant::now(), sh.written.load(Ordering::Relaxed)))
}

/// A ping sent (kept, the writer no longer counted as blocked), or not (the writer
/// full: blocked from now, if it wasn't).
fn pinged(
    p: Option<(Instant, u64)>,
    pings: &mut std::collections::VecDeque<(Instant, u64)>,
    blocked: &mut Option<(Instant, u64)>,
    sh: &Shared,
) {
    match p {
        Some(p) => {
            pings.push_back(p);
            *blocked = None;
        }
        None => {
            blocked.get_or_insert((Instant::now(), sh.written.load(Ordering::Relaxed)));
        }
    }
}

/// The least uplink a `ping` is given time for, bytes a second (32 kbit/s): one behind
/// a held talk's burst (sent at 4× real time) waits for it to go out first, and a slow
/// uplink is not taken for a dead one (bug run: it was, again and again, with the
/// backlog sent once more each time).
const UPLINK_FLOOR: f64 = 4_000.0;

/// Bytes ahead of a `ping` given no extra time: a live talk's few seconds (pings go
/// every second while anything is unconfirmed), so a dead link under a live talk is
/// still noticed at `link_connect_ms` (lab 597(b) on Beta23 10:13: 6.8 s, not 3).
const LIVE_AHEAD: u64 = 32_000;

/// When the oldest unanswered `ping` makes the link dead: `unanswered` after it went (or
/// after anything last came), plus the time the bytes sent ahead of it and not yet
/// confirmed, past [`LIVE_AHEAD`], take at [`UPLINK_FLOOR`].
///
/// What comes from the server meanwhile shows only the way down works: it puts the
/// deadline off, but never past three times `unanswered` after the ping (a handset
/// whose uplink died while it heard others talk noticed only when the server gave up
/// on it, lab 597(b) on Beta23 11:48).
fn dead_at(ping: (Instant, u64), confirmed: u64, last_rx: Instant, link: &Link) -> Instant {
    let ahead = ping.1.saturating_sub(confirmed).saturating_sub(LIVE_AHEAD) as f64;
    let extra = Duration::from_secs_f64(ahead / UPLINK_FLOOR);
    let quiet = ping.0.max(last_rx) + unanswered(link) + extra;
    quiet.min(ping.0 + unanswered(link) * 3 + extra)
}

/// The connection changed under a talk: what wasn't confirmed goes again, after the
/// talk is started again.
fn requeue(sh: &Shared) {
    let held = sh.held_talk();
    sh.outbox.lock_ok().requeue(held);
    sh.out_ready.notify_one();
}

/// One connection's life, with moves to QUIC. `net_at`: the network changes counted when
/// it was made.
async fn drive(
    sh: &Arc<Shared>,
    mut conn: Conn,
    hello: Value,
    mut net_at: u64,
    close: &mut watch::Receiver<bool>,
) -> End {
    let start = Instant::now();
    sh.connected_on(&conn);
    sh.emit(Event::Connected(conn.transport));
    let mut h = sh.on_json(&hello.to_string(), true);
    let mut link = sh.link();
    // Anything from the server shows the link lives; nothing for `idle_timeout_s`: dead.
    let mut last_rx = start;
    let mut ping_every = every(start + link.ping, link.ping);
    // QUIC was tried first when connecting: on the WebSocket, again a `link_retry_s` on.
    let mut retry = Upgrade::new(retry_timings(&link));
    retry.try_at((start + link.retry).into_std());
    // While anything sent is unconfirmed: a ping a second (at most that much is sent
    // twice after a silent drop).
    let mut confirm = every(start + Duration::from_secs(1), Duration::from_secs(1));
    let mut pace_period = sh.outbox.lock_ok().pace();
    let mut pace = every(start, pace_period);
    let mut candidate: Option<Task<Connected>> = None;
    // When each ping not yet answered went and the bytes written up to it, oldest
    // first; the bytes up to the last one answered.
    let mut pings: std::collections::VecDeque<(Instant, u64)> = std::collections::VecDeque::new();
    let mut confirmed = sh.written.load(Ordering::Relaxed);
    // Since when no ping could be sent (the writer full), and the bytes written then:
    // counted as a ping that went, so a link that dies under a full writer is still
    // noticed in seconds, not at the idle timeout.
    let mut blocked: Option<(Instant, u64)> = None;
    loop {
        if h.pong {
            if let Some((_, b)) = pings.pop_front() {
                confirmed = b;
            }
            h.pong = false;
        }
        if h.hello {
            let now = sh.link();
            if now.ping != link.ping {
                ping_every = every(Instant::now() + now.ping, now.ping);
            }
            if now.retry != link.retry {
                retry.set_timings(retry_timings(&now));
                retry.try_at((Instant::now() + now.retry).into_std());
            }
            link = now;
            h.hello = false;
        }
        // QUIC offered again (§V.14 `link`): tried within seconds, not at the next
        // `link_retry_s` (up to a minute on the WebSocket); spread over a few seconds so
        // a site's handsets don't all sign in at once.
        if std::mem::take(&mut h.quic_offered) {
            retry.try_at((Instant::now() + offered_soon()).into_std());
        }
        if let Some(why) = h.bye.take() {
            // The server moved the session to the QUIC candidate: take it.
            if candidate.is_some() && why == RESUMED_ELSEWHERE {
                match timeout(link.connect, finished(&mut candidate)).await {
                    Ok(Some(Ok((c, hello)))) => {
                        candidate = None;
                        conn = c;
                        net_at = sh.net_gen.load(Ordering::SeqCst);
                        last_rx = Instant::now();
                        pings.clear();
                        blocked = None;
                        confirmed = sh.written.load(Ordering::Relaxed);
                        requeue(sh);
                        sh.connected_on(&conn);
                        sh.emit(Event::Connected(conn.transport));
                        h = sh.on_json(&hello.to_string(), true);
                        continue;
                    }
                    _ => return End::Dropped(why),
                }
            }
            if why == QUIC_OFF {
                sh.state.lock_ok().link.quic = false;
            }
            // Taken over within seconds of connecting: by one of this client's own
            // overlapping tries that connected afresh after it (the resume window over),
            // not by another instance of the app (that one is told when it's been on for
            // a while, and ends): connect again.
            let own_try = why == TAKEN_OVER && start.elapsed() < LIVED;
            return if resumable(&why) || own_try {
                End::Dropped(why)
            } else {
                End::Bye(why)
            };
        }
        let quic_retry = conn.transport == Transport::WebSocket
            && candidate.is_none()
            && sh.quic_target().is_some();
        let retry_at = retry.due().map(Instant::from_std);
        let (waiting, unconfirmed, p) = {
            let ob = sh.outbox.lock_ok();
            (ob.waiting() > 0, ob.unconfirmed(), ob.pace())
        };
        // The frame length changed (set at a talk's start): a backlog at its pace.
        if p != pace_period {
            pace_period = p;
            pace = every(Instant::now(), p);
        }
        // The oldest ping unanswered, and nothing heard since it went: dead at this time.
        let dead_at = pings
            .front()
            .into_iter()
            .chain(blocked.as_ref())
            .map(|p| dead_at(*p, confirmed, last_rx, &link))
            .min();
        tokio::select! {
            biased;
            _ = async { let _ = close.wait_for(|c| *c).await; } => {
                // What the app said last goes first (a talk let go: its last packets and
                // its end), within a second; then the session ends now, not waiting for
                // a resume.
                let until = Instant::now() + Duration::from_secs(1);
                loop {
                    let waiting = sh.outbox.lock_ok().waiting();
                    if waiting == 0 || Instant::now() >= until {
                        break;
                    }
                    drain(sh, &conn, true);
                    tokio::time::sleep(pace_period).await;
                }
                let _ = timeout(
                    Duration::from_secs(1),
                    conn.tx.send(Wire::Json(json!({"t": "bye"}).to_string())),
                ).await;
                conn.flush(Duration::from_millis(500)).await;
                return End::Closed;
            }
            _ = tokio::time::sleep_until(last_rx + link.idle) => {
                return End::Dropped(format!(
                    "nothing from the server in {} s", link.idle.as_secs()
                ));
            }
            _ = async { tokio::time::sleep_until(dead_at.unwrap_or(last_rx)).await }, if dead_at.is_some() => {
                return End::Dropped(format!(
                    "no answer to a ping in {} ms", unanswered(&link).as_millis()
                ));
            }
            m = conn.rx.recv() => match m {
                None => {
                    // The server may be moving the session to the candidate.
                    if candidate.is_some() {
                        h.bye = Some(RESUMED_ELSEWHERE.into());
                        continue;
                    }
                    return End::Dropped("the connection ended".into());
                }
                Some(Wire::Json(t)) => {
                    last_rx = Instant::now();
                    h = sh.on_json(&t, false);
                }
                Some(Wire::Sound(b)) => {
                    last_rx = Instant::now();
                    sh.on_sound(&b);
                }
                Some(Wire::Datagram(b)) => {
                    last_rx = Instant::now();
                    sh.datagrams_in.fetch_add(1, Ordering::Relaxed);
                    sh.on_sound(&b);
                }
            },
            _ = sh.out_ready.notified() => drain(sh, &conn, false),
            _ = pace.tick(), if waiting => drain(sh, &conn, true),
            _ = sh.net_drive.notified() => {
                // QUIC moves to the new network by itself; a TCP connection made on the
                // old one is dead: resume on a new one now, not at the idle timeout. (A
                // change from before this connection was made is no reason.)
                if conn.transport == Transport::WebSocket
                    && sh.net_gen.load(Ordering::SeqCst) > net_at
                {
                    return End::Dropped("the network changed".into());
                }
            }
            _ = ping_every.tick() => pinged(ping(sh, &conn), &mut pings, &mut blocked, sh),
            _ = sh.ping_soon.notified() => {
                // (What waits goes first, so the ping confirms it.)
                drain(sh, &conn, false);
                pinged(ping(sh, &conn), &mut pings, &mut blocked, sh)
            }
            _ = confirm.tick(), if unconfirmed => {
                pinged(ping(sh, &conn), &mut pings, &mut blocked, sh)
            }
            _ = async { tokio::time::sleep_until(retry_at.unwrap_or(start)).await }, if quic_retry && retry_at.is_some() => {
                let (resume, link) = {
                    let st = sh.state.lock_ok();
                    (st.resume(), st.link)
                };
                // The next try a wait after this one begins, whatever its end (once on
                // QUIC there's nothing more to try on this connection).
                retry.failed(Instant::now().into_std());
                let Some(to) = sh.quic_target() else { continue };
                let sh2 = sh.clone();
                candidate = Some(Task(tokio::spawn(async move {
                    match timeout(
                        to.budget(link.connect),
                        conn::quic(&sh2.cfg, &to, &sh2.endpoints, link.times(), resume.as_ref()),
                    )
                    .await
                    {
                        Ok(r) => r,
                        Err(_) => Err(Refused::Other("QUIC: no answer".into())),
                    }
                })));
            }
            r = finished(&mut candidate) => {
                candidate = None;
                if let Some(Ok((c, hello))) = r {
                    // On QUIC now; the WebSocket is let go without a word (the server
                    // moved the session already, and ended its talk: what wasn't
                    // confirmed there goes again here).
                    conn = c;
                    net_at = sh.net_gen.load(Ordering::SeqCst);
                    last_rx = Instant::now();
                    pings.clear();
                    blocked = None;
                    confirmed = sh.written.load(Ordering::Relaxed);
                    requeue(sh);
                    sh.connected_on(&conn);
                    sh.emit(Event::Connected(conn.transport));
                    h = sh.on_json(&hello.to_string(), true);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A ping behind a held talk's burst on a slow uplink is given the time the bytes
    /// ahead of it take at 32 kbit/s; with nothing ahead, `link_connect_ms` (3 s).
    #[test]
    fn a_ping_behind_a_burst_is_given_time_for_it() {
        let link = Link::from_config(&Config::new("c"));
        let t = Instant::now();
        assert_eq!(
            dead_at((t, 1_000), 1_000, t, &link),
            t + Duration::from_secs(3)
        );
        // A live talk's few seconds ahead of it: no more.
        assert_eq!(
            dead_at((t, 29_000), 1_000, t, &link),
            t + Duration::from_secs(3)
        );
        // 72 kB not yet confirmed ahead of it (a held burst): 40 kB past the live
        // allowance, 10 s more.
        assert_eq!(
            dead_at((t, 73_000), 1_000, t, &link),
            t + Duration::from_secs(13)
        );
        // Something came since it went: counted from then.
        let later = t + Duration::from_secs(2);
        assert_eq!(
            dead_at((t, 1_000), 1_000, later, &link),
            later + Duration::from_secs(3)
        );
        // Others heard all along (only the uplink dead): 9 s after the ping at most.
        let all_along = t + Duration::from_secs(20);
        assert_eq!(
            dead_at((t, 1_000), 1_000, all_along, &link),
            t + Duration::from_secs(9)
        );
    }

    #[test]
    fn have_and_backoff() {
        let h = parse_have("17:204, 22:9,bad,3:x");
        assert_eq!(h, BTreeMap::from([(17, 204), (22, 9)]));
        let st = State {
            token: Some("tok".into()),
            have: h,
            heard: HashMap::new(),
            link: Link::from_config(&Config::new("c")),
            quic_addrs: Vec::new(),
            quic_pin: None,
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
        };
        assert_eq!(
            st.resume(),
            Some(ResumeState {
                token: "tok".into(),
                have: "17:204,22:9".into()
            })
        );
        let waits: Vec<u64> = (0..8).map(|a| backoff(a).as_secs()).collect();
        assert_eq!(waits, [0, 1, 2, 4, 8, 10, 10, 10]);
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
        // Zeros don't make a spinning timer.
        l.update(&json!({"ping_s": 0, "link_retry_s": 0}));
        assert_eq!((l.ping.as_secs(), l.retry.as_secs()), (1, 1));
    }

    fn shared(cfg: &str) -> Shared {
        let mut cfg = Config::from_json(cfg).unwrap();
        cfg.check().unwrap();
        Shared::new(cfg, Box::new(|_| {}), watch::channel(false).0)
    }

    #[test]
    fn hello_and_settings_say_the_latency_and_frame_length() {
        let sh = shared(r#"{"credential": "c", "urls": ["https://h/voice"]}"#);
        sh.on_json(
            &json!({"t": "hello", "sid": 1, "latency": "low", "frame_ms": 10,
                    "channels": [{"id": 4, "name": "Desk", "jitter_start_ms": 10}]})
            .to_string(),
            true,
        );
        {
            let st = sh.state.lock_ok();
            assert_eq!((st.latency, st.frame_ms), (Latency::Low, 10));
            assert_eq!(st.channels, [(4, "Desk".to_owned())]);
        }
        assert!(!sh.path.lock_ok().datagram);
        // The outbox's frame length is a talk's, set at its start: not yet.
        assert_eq!(sh.outbox.lock_ok().pace(), Duration::from_millis(5));
        // A talk held (an all-call: the site's mode); datagrams follow its mode.
        sh.state.lock_ok().talk = Some((1, json!({"t": "talk", "on": true, "all": true})));
        sh.on_json(
            &json!({"t": "settings", "latency": "datagram", "frame_ms": 10,
                    "link": {"jitter_start_ms": 20, "jitter_max_ms": 1000}})
            .to_string(),
            false,
        );
        assert!(sh.path.lock_ok().datagram);
        // The link block's jitter settings for every stream (a call's too).
        assert_eq!(sh.speaker.lock_ok().site_limits(), (20, 1000));
        // Never connected (so not over QUIC): the reliable way, held while away.
        sh.send_mic(1, &[0xf8, 1, 2]);
        assert_eq!(sh.outbox.lock_ok().held(), 1, "held while away");
        // Last on QUIC: dropped while away, not held.
        sh.path.lock_ok().quic_last = true;
        sh.send_mic(1, &[0xf8, 1, 2]);
        let ob = sh.outbox.lock_ok();
        assert_eq!((ob.held(), ob.dropped), (1, 1));
        drop(ob);
        sh.path.lock_ok().quic_last = false;
        sh.on_json(
            &json!({"t": "settings", "latency": "standard", "frame_ms": 20}).to_string(),
            false,
        );
        sh.send_mic(1, &[0xf8, 1, 2]);
        assert_eq!(sh.outbox.lock_ok().held(), 2, "held while away");
        assert_eq!(sh.state.lock_ok().frame_ms, 20);
        assert_eq!(sh.speaker.lock_ok().site_limits(), (20, 1000), "kept");
        assert!(!sh.path.lock_ok().datagram);
    }

    /// A channel's own mode (its list entry's `latency` and `frame_ms`): a talk there is
    /// coded in its frames and sent as datagrams where it is `datagram`, whatever the
    /// site's; the server's `talking` has the last word on the frame length.
    #[test]
    fn a_channel_s_own_mode_is_its_talks() {
        let sh = shared(r#"{"credential": "c", "urls": ["https://h/voice"]}"#);
        sh.on_json(
            &json!({"t": "hello", "sid": 1, "latency": "standard", "frame_ms": 20,
                    "channels": [{"id": 4, "name": "Fast", "latency": "datagram",
                                  "frame_ms": 10},
                                 {"id": 5, "name": "Plain"}]})
            .to_string(),
            true,
        );
        {
            let st = sh.state.lock_ok();
            let talk = |c: u32| json!({"t": "talk", "on": true, "channel": c});
            assert_eq!(st.sound_for(&talk(4)), (Latency::Datagram, 10));
            assert_eq!(st.sound_for(&talk(5)), (Latency::Standard, 20));
            assert_eq!(
                st.sound_for(&talk(9)),
                (Latency::Standard, 20),
                "not listed"
            );
            assert_eq!(st.talk_sound(), None);
        }
        // A talk into the fast channel: datagrams.
        sh.state.lock_ok().talk = Some((1, json!({"t": "talk", "on": true, "channel": 4})));
        sh.talk_datagrams();
        assert!(sh.path.lock_ok().datagram);
        // Its mode taken off (the channel now the site's): reliable at once.
        sh.on_json(
            &json!({"t": "channels", "channels": [{"id": 4, "name": "Fast",
                    "latency": "standard", "frame_ms": 20}]})
            .to_string(),
            false,
        );
        assert!(!sh.path.lock_ok().datagram);
        // The server's `talking` names the frame length: the outbox paces by it.
        sh.on_json(
            &json!({"t": "talking", "on": true, "n": 1, "latency": "low", "frame_ms": 10})
                .to_string(),
            false,
        );
        assert_eq!(sh.outbox.lock_ok().pace(), Duration::from_micros(2500));
        assert!(!sh.path.lock_ok().datagram);
    }

    /// A channel is remembered once the server says `joined`; one refused is not, nor
    /// one no longer listed; a fresh session joins the remembered ones again, once each
    /// (not those still waiting to go); a resumed one keeps those it still has.
    #[test]
    fn joins_are_remembered_as_the_server_answers_them() {
        let sh = shared(r#"{"credential": "c", "urls": ["https://h/voice"]}"#);
        let list = json!([{"id": 3, "name": "Crew"}, {"id": 4, "name": "Yard"},
                          {"id": 5, "name": "Gate"}]);
        sh.on_json(
            &json!({"t": "hello", "sid": 1, "channels": list}).to_string(),
            true,
        );
        let join = |c: u32| json!({"t": "join", "channel": c});
        sh.join(3, &join(3));
        sh.join(9, &join(9));
        sh.join(4, &join(4));
        // All three sent.
        {
            let mut ob = sh.outbox.lock_ok();
            while ob.front().is_some() {
                ob.sent();
            }
            ob.ping();
            ob.pong();
        }
        sh.on_json(&json!({"t": "joined", "channel": 3}).to_string(), false);
        sh.on_json(
            &json!({"t": "error", "what": "join", "error": "no such channel"}).to_string(),
            false,
        );
        sh.on_json(&json!({"t": "joined", "channel": 4}).to_string(), false);
        {
            let st = sh.state.lock_ok();
            assert_eq!(st.joined.keys().copied().collect::<Vec<_>>(), [3, 4]);
            assert!(st.joining.is_empty());
        }
        // Channel 4 deleted: forgotten.
        sh.on_json(
            &json!({"t": "channels", "channels": [{"id": 3, "name": "Crew"},
                                                  {"id": 5, "name": "Gate"}]})
            .to_string(),
            false,
        );
        // A join of the app's waits when a fresh session starts: sent once, in its turn.
        sh.join(5, &join(5));
        sh.on_json(
            &json!({"t": "hello", "sid": 2, "channels": list}).to_string(),
            true,
        );
        let mut sent = Vec::new();
        {
            let mut ob = sh.outbox.lock_ok();
            while let Some(Item::Cmd(c)) = ob.front().cloned() {
                sent.push(c);
                ob.sent();
            }
        }
        assert_eq!(sent, [join(3).to_string(), join(5).to_string()]);
        // Pending again until answered.
        assert!(sh.state.lock_ok().joined.is_empty());
        sh.on_json(&json!({"t": "joined", "channel": 3}).to_string(), false);
        sh.on_json(&json!({"t": "joined", "channel": 5}).to_string(), false);
        // Resumed without channel 5 (taken out meanwhile): 5 forgotten.
        sh.on_json(
            &json!({"t": "hello", "sid": 2, "resumed": true, "channels": list,
                    "joined": [{"channel": 3, "may_talk": true}]})
            .to_string(),
            true,
        );
        assert_eq!(
            sh.state
                .lock_ok()
                .joined
                .keys()
                .copied()
                .collect::<Vec<_>>(),
            [3]
        );
        assert_eq!(sh.outbox.lock_ok().waiting(), 0, "nothing joined again");
    }

    #[test]
    fn hello_says_where_the_link_is_and_its_certificate() {
        let sh = shared(
            r#"{"credential": "c", "urls": ["https://10.0.0.5:29203/voice", "https://[fd00::5]:29203/voice"]}"#,
        );
        assert_eq!(sh.quic_target(), None, "no address, no pin yet");
        let hello = |quic: Value| {
            json!({"t": "hello", "sid": 1, "resume": "t1", "link": {"quic": quic}}).to_string()
        };
        let offer = || {
            json!({"port": 29203, "addrs": ["voice.example.com:29203", "bad"],
                   "cert_sha256": "ab".repeat(32)})
        };
        // Over a connection not pinned (plain, or a public authority's certificate):
        // nothing learnt.
        sh.on_json(&hello(offer()), true);
        assert_eq!(sh.quic_target(), None);
        sh.state.lock_ok().pinned = true;
        sh.on_json(
            &hello(
                json!({"port": 29203, "addrs": ["voice.example.com:29203", "bad"],
                          "cert_sha256": "ab".repeat(32)}),
            ),
            true,
        );
        assert_eq!(
            sh.quic_target(),
            Some(LinkTarget {
                addrs: vec![
                    "10.0.0.5:29203".into(),
                    "[fd00::5]:29203".into(),
                    "voice.example.com:29203".into()
                ],
                pin: [0xab; 32],
            })
        );
        assert_eq!(sh.state.lock_ok().token.as_deref(), Some("t1"));
        // The site turned it off.
        sh.on_json(&hello(Value::Null), false);
        assert_eq!(sh.quic_target(), None);
        // A configured pin is never replaced by hello's.
        let mine = shared(
            r#"{"credential": "c", "urls": ["https://h/voice"], "link_cert_sha256": "CDCDCDCDCDCDCDCDCDCDCDCDCDCDCDCDCDCDCDCDCDCDCDCDCDCDCDCDCDCDCDCD"}"#,
        );
        mine.state.lock_ok().pinned = true;
        mine.on_json(&hello(offer()), true);
        assert_eq!(mine.quic_target().unwrap().pin, [0xcd; 32]);
        // A WebSocket-only client never tries it.
        let ws = shared(
            r#"{"credential": "c", "urls": ["https://h/voice"], "link": ["h:1"], "link_cert_sha256": "ABABABABABABABABABABABABABABABABABABABABABABABABABABABABABABABAB", "transport": "websocket"}"#,
        );
        assert_eq!(ws.quic_target(), None);
    }
}
