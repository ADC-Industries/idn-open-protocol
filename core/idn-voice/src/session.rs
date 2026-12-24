//! A connection's session, whichever transport carries it (the control WebSocket, §V.8,
//! or IDN's link, §V.14): hello, commands and sound until it closes or is silent for the
//! site's `idle_timeout_s`. Both carry the same JSON and the same binary sound messages.

use crate::Voice;
use crate::hub::{Out, Target, Who};
use crate::model::UserSettings;
use axum::extract::ws::{Message, WebSocket};
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use idn_voice_audio::reason;
use serde_json::{Value, json};
use std::net::IpAddr;
use std::time::Duration;

/// JSON messages waiting for one connection past which it is closed rather than any
/// dropped (a client that stopped reading; a handset then resumes, §V.13.6).
const CONTROL_BEHIND: usize = 10_000;

/// How long a closing connection waits for its last messages (a `bye`) to go.
const LINGER: Duration = Duration::from_secs(2);

/// How often a write that waits checks the JSON queued behind it.
const CHECK_EVERY: Duration = Duration::from_millis(250);

/// A connection's sending half.
pub(crate) enum Writer {
    Ws(SplitSink<WebSocket, Message>),
    /// The stream, and its connection (closed at once when the client stops reading).
    Link(quinn::SendStream, quinn::Connection),
}

/// Why a connection's writer gave up on its client.
#[derive(Debug, Clone, Copy)]
enum Stall {
    /// A write took nothing for the stall time (the session's idle timeout).
    NotReading,
    /// More than [`CONTROL_BEHIND`] JSON messages queued behind a write that waits.
    Behind,
}

impl Stall {
    fn why(self) -> &'static str {
        match self {
            Stall::NotReading => "not reading",
            Stall::Behind => reason::bye::BEHIND,
        }
    }
}

/// A connection's receiving half.
pub(crate) enum Reader {
    Ws(SplitStream<WebSocket>),
    Link(quinn::RecvStream, quinn::Connection),
}

/// What a client sent.
pub(crate) enum In {
    Json(String),
    /// A sound message: a kind byte (1), then the Opus packet.
    Sound(Vec<u8>),
    Close,
    Other,
}

impl Writer {
    /// A JSON message; `false`: the session ends (the connection gone, or a message
    /// longer than clients take, 4 MiB: never sent, logged).
    async fn json(&mut self, v: &Value, log_name: Option<&str>) -> bool {
        let text = v.to_string();
        let too_long = |n: usize| {
            crate::log_as(
                log_name,
                &format!(
                    "voice: a {} message of {n} bytes not sent (at most {}): the session ends",
                    v["t"],
                    crate::link::MAX_FROM_SERVER
                ),
            );
            false
        };
        match self {
            Writer::Ws(_) if text.len() > crate::link::MAX_FROM_SERVER => too_long(text.len()),
            Writer::Ws(w) => w.send(Message::Text(text.into())).await.is_ok(),
            Writer::Link(s, _) => match crate::link::frame(crate::link::KIND_JSON, text.as_bytes())
            {
                Ok(f) => s.write_all(&f).await.is_ok(),
                Err(_) => too_long(text.len() + 1),
            },
        }
    }

    async fn sound(&mut self, b: Vec<u8>) -> bool {
        match self {
            Writer::Ws(w) => w.send(Message::Binary(b.into())).await.is_ok(),
            Writer::Link(s, _) => match crate::link::frame(crate::link::KIND_SOUND, &b) {
                Ok(f) => s.write_all(&f).await.is_ok(),
                Err(_) => false,
            },
        }
    }

    /// Ends the sending side; it waits (a while) for what was written to arrive.
    pub(crate) async fn close(&mut self) {
        match self {
            Writer::Ws(w) => {
                let _ = tokio::time::timeout(LINGER, w.close()).await;
            }
            Writer::Link(s, _) => {
                let _ = s.finish();
                let _ = tokio::time::timeout(LINGER, s.stopped()).await;
            }
        }
    }

    /// Ends the connection at once, for a client that stopped reading: a link's closed
    /// with the reason (a `bye` behind what it hasn't read would never reach it); a
    /// WebSocket's let go with the session.
    fn abandon(&mut self, why: &str) {
        if let Writer::Link(_, c) = self {
            c.close(crate::link::DONE.into(), why.as_bytes());
        }
    }
}

/// A write raced against its client: `Err` once it has waited `stall` (the client takes
/// nothing) or the JSON queued behind it passes [`CONTROL_BEHIND`] meanwhile. A client
/// that stopped reading held the writer in its write for good, its queue growing, and
/// the check for that never ran.
async fn watched(
    write: impl std::future::Future<Output = bool>,
    rx: &tokio::sync::mpsc::UnboundedReceiver<Out>,
    stall: Duration,
) -> Result<bool, Stall> {
    use futures_util::FutureExt as _;
    let mut write = std::pin::pin!(write);
    // (Most writes go at once: no timer for those.)
    if let Some(ok) = write.as_mut().now_or_never() {
        return Ok(ok);
    }
    let since = tokio::time::Instant::now();
    loop {
        if let Ok(ok) = tokio::time::timeout(CHECK_EVERY, write.as_mut()).await {
            return Ok(ok);
        }
        if rx.len() > CONTROL_BEHIND {
            return Err(Stall::Behind);
        }
        if since.elapsed() >= stall {
            return Err(Stall::NotReading);
        }
    }
}

/// A connection's writer: replies and events first, each time round; between them one
/// sound frame at a time, oldest first (a slow link gets it late, not lost, within its
/// window; a long backlog never holds replies up). `Ok` once the session is over (a
/// `bye` sent, the connection gone); `Err` for a client that stopped reading.
async fn write_out(
    wr: &mut Writer,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<Out>,
    sound: &crate::hub::FrameQueue,
    stall: Duration,
    log_name: Option<&str>,
) -> Result<(), Stall> {
    loop {
        // A client that stopped reading: closed, nothing dropped (a handset resumes).
        // Its `bye` only if that goes within a moment (else the link is closed with the
        // reason: a `bye` behind what it hasn't read would never reach it).
        if rx.len() > CONTROL_BEHIND {
            watched(
                wr.json(&json!({"t": "bye", "why": reason::bye::BEHIND}), log_name),
                rx,
                Duration::ZERO,
            )
            .await?;
            return Ok(());
        }
        let o = match rx.try_recv() {
            Ok(o) => Some(o),
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => None,
            Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                if let Some(f) = sound.take() {
                    if !watched(wr.sound(f), rx, stall).await? {
                        return Ok(());
                    }
                    continue;
                }
                tokio::select! {
                    biased;
                    o = rx.recv() => o,
                    _ = sound.ready.notified() => continue,
                }
            }
        };
        let Some(o) = o else { return Ok(()) };
        let sent = match o {
            Out::Json(v) => watched(wr.json(&v, log_name), rx, stall).await?,
            Out::Frame(b) => watched(wr.sound(b), rx, stall).await?,
            Out::Close(why) => {
                watched(
                    wr.json(&json!({"t": "bye", "why": why}), log_name),
                    rx,
                    stall,
                )
                .await?;
                return Ok(());
            }
        };
        if !sent {
            return Ok(());
        }
    }
}

impl Reader {
    /// The next message; `None` once the connection has ended or broken.
    async fn recv(&mut self) -> Option<In> {
        match self {
            Reader::Ws(r) => Some(match r.next().await?.ok()? {
                Message::Text(t) => In::Json(t.as_str().to_owned()),
                Message::Binary(b) => In::Sound(b.to_vec()),
                Message::Close(_) => In::Close,
                _ => In::Other,
            }),
            Reader::Link(r, conn) => match crate::link::read_frame(r).await {
                Ok(Some((crate::link::KIND_JSON, p))) => {
                    Some(String::from_utf8(p).map_or(In::Other, In::Json))
                }
                Ok(Some((crate::link::KIND_SOUND, p))) => Some(In::Sound(p)),
                // (A kind this server doesn't know: skipped, for later ones.)
                Ok(Some(_)) => Some(In::Other),
                Ok(None) => None,
                Err(e) => {
                    if e.kind() == std::io::ErrorKind::InvalidData {
                        conn.close(crate::link::PROTOCOL.into(), e.to_string().as_bytes());
                    }
                    None
                }
            },
        }
    }
}

/// A connection's life: hello, commands and sound until it closes or is silent for the
/// site's `idle_timeout_s` (30 s). A handset's (§V.13) may come back to its session with
/// `resume`, a token from a `hello`, and `have`, its last `seq` from each talker; its
/// session waits for that when the connection goes.
pub(crate) async fn run(
    voice: Voice,
    (mut rd, mut wr): (Reader, Writer),
    who: Who,
    peer: IpAddr,
    resume: Option<String>,
    have: Option<String>,
) {
    // JSON is never dropped (it was, past 256 queued, and a reader then waited for good);
    // sound has its own queue (hub::FrameQueue).
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Out>();
    let (feed, program) = (who.feed, who.program);
    let tag = who.handset.clone();
    let handset = tag.as_ref().map(|h| h.id.clone());
    let name = who.name.clone();
    let hub = voice.hub.clone();
    let guest_from = who.guest_from;
    let client = who.client.unwrap_or(peer);
    let idle = Duration::from_secs(hub.settings().idle_timeout_s.max(20) as u64);
    // On the WebSocket, what `hello` says of QUIC changed (the site's `link` turned on
    // or off, the listener's offer): told (`link`), so a handset moved here when it went
    // off tries QUIC again once it's back. Watched from before the `hello` is made, so a
    // change while it is made isn't missed (at worst told twice).
    let mut link_changes = hub.link_changes();
    link_changes.borrow_and_update();
    // A handset back with its token: its session as it was, its waiting sound sent first.
    // (Making or resuming a session reads the store, a round trip on Postgres: off the
    // runtime, which carries everyone's sound.)
    let have = have.map(|h| idn_voice_audio::have::parse::<std::collections::HashMap<_, _>>(&h));
    let resumed = match (tag.clone(), resume) {
        (Some(h), Some(t)) => {
            let (hub, tx) = (hub.clone(), tx.clone());
            tokio::task::spawn_blocking(move || hub.handset_resume(&h, &t, tx, have.as_ref()))
                .await
                .ok()
                .flatten()
        }
        _ => None,
    };
    let (sid, frames, generation) = match resumed {
        Some(r) => r,
        None => {
            // (Refused: a handset revoked or enrolled again since its credential was
            // checked, or a guest past the site's limits.)
            let connected = {
                let (hub, tx) = (hub.clone(), tx.clone());
                tokio::task::spawn_blocking(move || hub.connect(who, tx))
                    .await
                    .unwrap_or_else(|_| Err("the session couldn't be made".into()))
            };
            let (sid, frames) = match connected {
                Ok(c) => c,
                Err(why) => {
                    let bye = json!({"t": "bye", "why": why});
                    let _ =
                        tokio::time::timeout(LINGER, wr.json(&bye, voice.cfg.log_name.as_deref()))
                            .await;
                    wr.close().await;
                    return;
                }
            };
            // A guest into the audit: once a minute an address at most (each connection
            // wrote a record, without end; wide run 2026-12-03). (The hub's host writes
            // it down on a thread of its own.)
            if let Some(from) = guest_from
                && hub.guest_audit_due(from)
            {
                hub.host
                    .audit(&name, "voice.guest", json!({"address": from.to_string()}));
            }
            // A handset afresh: an earlier session of it taken over (its channels
            // joined again), its driver's channels joined (§V.13).
            if handset.is_some() {
                hub.handset_connected(sid);
            }
            (sid, frames, 0)
        }
    };
    if let Some(h) = &handset {
        seen(&hub, h);
    }
    if let Some(c) = feed {
        // A feed that can't join or talk (the channel full) ends its connection, so the
        // program connects again later: it stayed connected and silent for good (bug round
        // E).
        let joined = hub.join(sid, c, None).and_then(|()| {
            // An IEM feed talks all the time; a talk source starts its own; voice-out
            // listens.
            if program == crate::hub::Program::Feed {
                hub.talk_start(sid, Target::Channel(c), 0).map(|_| ())
            } else {
                Ok(())
            }
        });
        if let Err(e) = joined {
            hub.host.audit(
                "voice",
                "voice.feed_refused",
                json!({"channel": c, "why": e.to_string()}),
            );
            hub.disconnect(sid);
            return;
        }
    }
    // On the link, with a client that takes QUIC datagrams: its sound may go as
    // datagrams (in a talk whose mode is `datagram`), and it may send its own so
    // (§V.14), read beside the stream (whose frame reads can't be interrupted).
    let link = match &rd {
        Reader::Link(_, c) => Some(c.clone()),
        Reader::Ws(_) => None,
    };
    if let Some(c) = link.as_ref().filter(|c| c.max_datagram_size().is_some()) {
        hub.set_datagrams(sid, generation, Some(c.clone()));
    }
    let datagrams_in = link.map(|c| {
        let hub = hub.clone();
        tokio::spawn(async move {
            // At most `MAX_DATAGRAMS_PER_S` a second go on to the hub; the rest are dropped
            // here, counted, before anything is locked (datagrams have no flow control).
            let mut rate = PerSecond::new(crate::hub::MAX_DATAGRAMS_PER_S);
            while let Ok(d) = c.read_datagram().await {
                if !rate.allow() {
                    hub.datagram_dropped();
                    continue;
                }
                hub.datagram_in(sid, generation, &d);
            }
        })
    });
    let sound = frames.clone();
    let writer_name = name.clone();
    let writer_log = voice.cfg.log_name.clone();
    // A write that takes nothing for the idle timeout: the client is as gone as one that
    // sends nothing for it (the session ends; a handset resumes).
    let stall = idle;
    let mut writer = tokio::spawn(async move {
        match write_out(&mut wr, &mut rx, &sound, stall, writer_log.as_deref()).await {
            Ok(()) => wr.close().await,
            Err(s) => {
                crate::log_as(
                    writer_log.as_deref(),
                    &format!("voice: {writer_name}: {}; its connection closed", s.why()),
                );
                wr.abandon(s.why());
            }
        }
    });
    // On the link, the site's `link` turned off ends the session: its client goes to the
    // WebSocket (a handset resumes there).
    let on_link = matches!(rd, Reader::Link(..));
    let link_off = async {
        if on_link {
            hub.link_off().await
        } else {
            std::future::pending::<()>().await
        }
    };
    tokio::pin!(link_off);
    let mut bye = false;
    // Sound on the stream, as datagrams: at most `MAX_STREAM_SOUND_PER_S` a second go on
    // to the hub (each takes its lock); the rest are dropped here, counted.
    let mut sound_rate = PerSecond::new(crate::hub::MAX_STREAM_SOUND_PER_S);
    loop {
        // (The writer ending, the server closed the session — a revoked handset, one that
        // connected again — or the connection went: this ends too.)
        let next = tokio::select! {
            m = tokio::time::timeout(idle, rd.recv()) => m,
            _ = &mut writer => break,
            _ = &mut link_off => {
                hub.end_replay(sid, generation);
                let _ = tx.send(Out::Close(reason::bye::QUIC_OFF.into()));
                let _ = (&mut writer).await;
                break;
            }
            Ok(()) = link_changes.changed(), if !on_link => {
                let _ = tx.send(Out::Json(json!({"t": "link", "link": hub.link_now()})));
                continue;
            }
        };
        let m = match next {
            Ok(Some(m)) => m,
            _ => break,
        };
        match m {
            In::Json(t) => {
                let Ok(v) = serde_json::from_str::<Value>(&t) else {
                    continue;
                };
                // Ended by the server (revoked, taken over), or resumed on another
                // connection: this one acts for nobody now.
                if !hub.is_current(sid, generation) {
                    break;
                }
                // Signing off on purpose: a handset's session ends now, not waiting.
                if v["t"] == "bye" {
                    bye = true;
                    break;
                }
                if let Some(reply) = command(&voice, sid, &v, client).await
                    && tx.send(Out::Json(reply)).is_err()
                {
                    break;
                }
            }
            In::Sound(b) if b.first() == Some(&1) => {
                if sound_rate.allow() {
                    hub.media_in_on(sid, Some(generation), &b[1..]);
                } else {
                    hub.stream_sound_dropped();
                }
            }
            In::Close => break,
            _ => {}
        }
    }
    hub.detach(sid, generation, bye);
    if let Some(h) = &handset {
        seen(&hub, h);
    }
    let dropped = frames.dropped.load(std::sync::atomic::Ordering::Relaxed);
    if dropped > 0 {
        crate::log_as(
            voice.cfg.log_name.as_deref(),
            &format!("voice: {name}: {dropped} sound frames dropped so far (a slow or lost link)"),
        );
    }
    drop(tx);
    writer.abort();
    if let Some(t) = datagrams_in {
        t.abort();
    }
}

/// Handset `id` seen now, written down off the runtime (a store write: on Postgres, a
/// round trip).
fn seen(hub: &std::sync::Arc<crate::hub::Hub>, id: &str) {
    let (hub, id) = (hub.clone(), id.to_owned());
    tokio::task::spawn_blocking(move || hub.handset_seen(&id));
}

/// At most `limit` events in each second: a client's sound packets, counted before
/// anything is locked.
struct PerSecond {
    limit: u32,
    window: std::time::Instant,
    n: u32,
}

impl PerSecond {
    fn new(limit: u32) -> PerSecond {
        PerSecond {
            limit,
            window: std::time::Instant::now(),
            n: 0,
        }
    }

    /// Whether one more is taken now.
    fn allow(&mut self) -> bool {
        let now = std::time::Instant::now();
        if now.duration_since(self.window) >= Duration::from_secs(1) {
            self.window = now;
            self.n = 0;
        }
        self.n = self.n.saturating_add(1);
        self.n <= self.limit
    }
}

/// The target a command names: `channel`, `user`, `all` or `call`, or `channel` with
/// `user` (one driver of a dispatch line; any other `user` with a channel is unreadable,
/// never the whole channel).
fn target(v: &Value) -> Option<Target> {
    if let Some(c) = v["channel"].as_u64() {
        // Past 32 bits no channel, not another one cut down.
        let c = u32::try_from(c).ok()?;
        return match &v["user"] {
            Value::Null => Some(Target::Channel(c)),
            Value::String(key) => Some(Target::Driver(c, key.clone())),
            _ => None,
        };
    }
    if let Some(u) = v["user"].as_str() {
        return Some(Target::User(u.to_owned()));
    }
    if v["all"].as_bool() == Some(true) {
        return Some(Target::All);
    }
    v["call"].as_u64().map(Target::Call)
}

pub(crate) fn err(what: &str, e: impl ToString) -> Value {
    json!({"t": "error", "what": what, "error": e.to_string()})
}

/// A `join` refused: the error names its channel, so a client that sent several joins
/// knows which (§V.8).
fn join_err(channel: u32, e: impl ToString) -> Value {
    let mut v = err("join", e);
    v["channel"] = json!(channel);
    v
}

/// `client`: the client's own address (what a channel password's tries count against).
async fn command(voice: &Voice, sid: u32, v: &Value, client: IpAddr) -> Option<Value> {
    let hub = &voice.hub;
    let t = v["t"].as_str().unwrap_or_default();
    match t {
        "ping" => Some(json!({"t": "pong"})),
        "join" => {
            // (Past 32 bits no channel, as for a talk: not another one cut down.)
            let c = u32::try_from(v["channel"].as_u64()?).ok()?;
            let password = v["password"].as_str().map(str::to_owned);
            // A password: counted like a login, per client address and per channel
            // (§V.3), checked off the runtime, a few at once. Only a wrong
            // password stays counted: a full or missing channel isn't a guess.
            if password.is_some() {
                use idn_web::LoginRefused;
                let mut other: Option<String> = None;
                let h = hub.clone();
                let r = voice
                    .logins
                    .fails
                    .check_as_async(client, &format!("channel:{c}"), async {
                        match crate::http::checks()
                            .run(move || h.join(sid, c, password.as_deref()))
                            .await
                        {
                            Some(Ok(())) => Ok(()),
                            Some(Err(e)) if e == "wrong password" => Err(LoginRefused::Wrong),
                            // Taken back, unchecked as far as the limits go.
                            Some(Err(e)) => {
                                other = Some(e);
                                Err(LoginRefused::TooMany)
                            }
                            None => {
                                other = Some("join failed".into());
                                Err(LoginRefused::TooMany)
                            }
                        }
                    })
                    .await;
                return match r {
                    Ok(()) => None,
                    Err(LoginRefused::Wrong) => Some(join_err(c, "wrong password")),
                    Err(LoginRefused::TooMany) => Some(join_err(
                        c,
                        other.unwrap_or_else(|| "too many tries; wait a minute".into()),
                    )),
                };
            }
            hub.join(sid, c, None).err().map(|e| join_err(c, e))
        }
        "leave" => {
            hub.leave(sid, u32::try_from(v["channel"].as_u64()?).ok()?);
            None
        }
        "talk" => {
            if v["on"].as_bool() == Some(true) {
                let to = target(v)?;
                // The client's talk number (its datagrams carry it, §V.14); 0: none.
                let n = v["n"]
                    .as_u64()
                    .and_then(|n| u32::try_from(n).ok())
                    .unwrap_or(0);
                hub.talk_start(sid, to, n)
                    .err()
                    .filter(|e| e != "busy")
                    .map(|e| err("talk", e))
            } else {
                hub.talk_stop(sid);
                None
            }
        }
        "call" => hub
            .call(sid, v["user"].as_str()?)
            .err()
            .map(|e| err("call", e)),
        "answer" => hub
            .answer(
                sid,
                v["call"].as_u64()?,
                v["accept"].as_bool().unwrap_or(true),
            )
            .err()
            .map(|e| err("answer", e)),
        "hangup" => {
            hub.hangup(sid, v["call"].as_u64()?);
            None
        }
        // (The store, the site's users: off the runtime's threads.)
        "message" => {
            let to = target(v)?;
            let (h, text) = (
                hub.clone(),
                v["text"].as_str().unwrap_or_default().to_owned(),
            );
            tokio::task::spawn_blocking(move || h.message(sid, &to, &text))
                .await
                .unwrap_or_else(|_| Err("the message couldn't be sent".into()))
                .err()
                .map(|e| err("message", e))
        }
        // History, missed talks and replays read the store (a scan, a recording's file):
        // off the runtime's threads, so a few sockets asking again and again can't stall
        // everyone's sound. (One at a time a session: its commands are taken in turn.)
        "history" => {
            let to = target(v)?;
            let h = hub.clone();
            let found = tokio::task::spawn_blocking(move || h.history(sid, &to))
                .await
                .unwrap_or_else(|_| Err("the history couldn't be read".into()));
            Some(match found {
                Ok(m) => {
                    json!({"t": "history", "to": {"channel": v["channel"], "user": v["user"]}, "messages": m})
                }
                Err(e) => err("history", e),
            })
        }
        "missed" => {
            let since = v["since_ms"].as_i64().unwrap_or(0);
            let h = hub.clone();
            let found = tokio::task::spawn_blocking(move || h.missed(sid, since))
                .await
                .unwrap_or_default();
            Some(json!({"t": "missed", "transmissions": found}))
        }
        "replay" => {
            let tid = v["id"].as_u64()?;
            let h = hub.clone();
            tokio::task::spawn_blocking(move || h.replay(sid, tid))
                .await
                .unwrap_or_else(|_| Err("the recording couldn't be read".into()))
                .err()
                .map(|e| err("replay", e))
        }
        // (A store write, the site's users: off the runtime's threads, as the store's reads.)
        "settings" => {
            let s: UserSettings = serde_json::from_value(v["settings"].clone()).ok()?;
            let (h, put) = (hub.clone(), s.clone());
            let done = tokio::task::spawn_blocking(move || h.set_user_settings(sid, put))
                .await
                .unwrap_or_else(|_| Err("the settings couldn't be kept".into()));
            Some(match done {
                Ok(()) => json!({"t": "settings", "settings": s}),
                Err(e) => err("settings", e),
            })
        }
        "users" => {
            // Signed-in users only: a guest got every site account's name (a bug
            // round).
            if !hub.who(sid).is_some_and(|w| w.user) {
                return Some(err("users", "sign in to see the site's people"));
            }
            let host = hub.host.clone();
            let mut names: Vec<String> = tokio::task::spawn_blocking(move || host.users())
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|u| u.name)
                .collect();
            names.sort();
            Some(json!({"t": "users", "all": names}))
        }
        // An SOS (a handset's button, a person's, §V.13): to every dispatcher until
        // acknowledged.
        "sos" => {
            let position = v.get("position").filter(|p| !p.is_null()).cloned();
            Some(
                match hub.sos(sid, position, v["text"].as_str().unwrap_or_default()) {
                    Ok(id) => json!({"t": "sos_sent", "id": id}),
                    Err(e) => err("sos", e),
                },
            )
        }
        "sos_ack" => {
            let id = v["id"].as_u64()?;
            let by = hub.who(sid)?.name;
            hub.sos_ack(id, &by, Some(sid))
                .err()
                .map(|e| err("sos_ack", e))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::PerSecond;

    /// A channel number past 32 bits is no target, not the channel it wraps onto.
    #[test]
    fn a_channel_past_32_bits_is_no_target() {
        use super::{Target, target};
        use serde_json::json;
        assert_eq!(target(&json!({"channel": 5})), Some(Target::Channel(5)));
        assert_eq!(target(&json!({"channel": (1u64 << 32) + 5})), None);
        assert_eq!(target(&json!({"all": true})), Some(Target::All));
        // One driver of a dispatch line; a `user` that can't be read never makes it the
        // whole line.
        assert_eq!(
            target(&json!({"channel": 5, "user": "driver:7"})),
            Some(Target::Driver(5, "driver:7".into()))
        );
        assert_eq!(
            target(&json!({"channel": 5, "user": null})),
            Some(Target::Channel(5))
        );
        assert_eq!(target(&json!({"channel": 5, "user": 7})), None);
    }

    #[test]
    fn per_second_takes_the_limit_and_drops_the_rest() {
        let mut r = PerSecond::new(3);
        let taken = (0..10).filter(|_| r.allow()).count();
        assert_eq!(taken, 3);
        // A new second takes as many again.
        r.window -= std::time::Duration::from_secs(1);
        assert!(r.allow());
    }
}
