//! A connection's session, whichever transport carries it (the control WebSocket, §V.8,
//! or IDN's link, §V.14): hello, commands and sound until it closes or is silent for the
//! site's `idle_timeout_s`. Both carry the same JSON and the same binary sound messages.

use crate::Voice;
use crate::data::{DataQueue, join, pieces};
use crate::hub::out::{self, OutRx};
use crate::hub::{Out, Target, Who};
use crate::model::UserSettings;
use crate::pushes::DataAcks;
use axum::extract::ws::{Message, WebSocket};
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use idn_common::code::{Code, Refusal};
use idn_voice_audio::reason;
use idn_web::limits::{LOGIN_BUSY, caught};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::net::IpAddr;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

/// How long a closing connection waits for its last messages (a `bye`) to go.
const LINGER: Duration = Duration::from_secs(2);

/// How often a write that waits checks the JSON queued behind it.
const CHECK_EVERY: Duration = Duration::from_millis(250);

/// How long app data on a WebSocket waits for the answer to a ping before it goes on
/// without one (a client, or a proxy, that answers none).
const PONG_WITHIN: Duration = Duration::from_secs(2);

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
    /// Too much queued behind a write that waits ([`OutRx::behind`]).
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
    /// The answer to one of [`AppOut`]'s pings.
    Pong(u64),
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

    /// One frame of app data (a message, or a piece of one), then `ping`.
    async fn app(&mut self, text: String, ping: Option<u64>) -> bool {
        match self {
            Writer::Ws(w) => {
                if w.send(Message::Text(text.into())).await.is_err() {
                    return false;
                }
                match ping {
                    Some(n) => {
                        let n = n.to_be_bytes().to_vec();
                        w.send(Message::Ping(n.into())).await.is_ok()
                    }
                    None => true,
                }
            }
            Writer::Link(s, _) => match crate::link::frame(crate::link::KIND_JSON, text.as_bytes())
            {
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
/// nothing) or too much is queued behind it meanwhile ([`OutRx::behind`]). A client
/// that stopped reading held the writer in its write for good, its queue growing, and
/// the check for that never ran.
async fn watched(
    write: impl std::future::Future<Output = bool>,
    rx: &OutRx,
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
        if rx.behind() {
            return Err(Stall::Behind);
        }
        if since.elapsed() >= stall {
            return Err(Stall::NotReading);
        }
    }
}

/// The app data a connection's writer sends, a frame at a time: a WebSocket's long
/// messages in pieces, and once a piece's worth is out nothing more until the client has
/// answered a ping, so what lies in the network ahead of sound stays that little.
#[derive(Default)]
struct AppOut {
    /// What is left of the message under way, and the piece size it was cut to.
    parts: VecDeque<String>,
    piece: usize,
    /// [`DataQueue::cleared`] when it was taken: emptied since, the rest is dropped.
    cleared: u64,
    /// The next message in pieces.
    n: u32,
    /// Bytes sent since the last ping, that ping's number, and until when its answer is
    /// waited for.
    sent: usize,
    pings: u64,
    waits: Option<tokio::time::Instant>,
}

impl AppOut {
    /// The next frame to send now, with the ping that goes after it.
    fn next(&mut self, data: &DataQueue, ws: bool) -> Option<(String, Option<u64>)> {
        if let Some(until) = self.waits {
            if data.ponged() < self.pings && tokio::time::Instant::now() < until {
                return None;
            }
            self.waits = None;
        }
        if self.cleared != data.cleared() {
            self.parts.clear();
        }
        if self.parts.is_empty() {
            self.cleared = data.cleared();
            let item = data.take(false)?;
            self.piece = item.piece;
            if ws {
                self.parts = pieces(&item.text, self.n, item.piece);
                self.n = self.n.wrapping_add(1);
            } else {
                self.parts.push_back(item.text.to_string());
            }
        }
        let text = self.parts.pop_front()?;
        self.sent += text.len();
        if !ws || self.sent < self.piece {
            return Some((text, None));
        }
        self.sent = 0;
        self.pings += 1;
        self.waits = Some(tokio::time::Instant::now() + PONG_WITHIN);
        Some((text, Some(self.pings)))
    }
}

/// Done at `at`; never without one.
async fn until(at: Option<tokio::time::Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// A connection's writer: replies and events first, each time round; between them one
/// sound frame at a time, oldest first (a slow link gets it late, not lost, within its
/// window; a long backlog never holds replies up); app data where neither waits, a frame
/// at a time ([`AppOut`]). `Ok` once the session is over (a
/// `bye` sent, the connection gone); `Err` for a client that stopped reading.
async fn write_out(
    wr: &mut Writer,
    rx: &mut OutRx,
    sound: &crate::hub::FrameQueue,
    data: &DataQueue,
    stall: Duration,
    log_name: Option<&str>,
) -> Result<(), Stall> {
    let ws = matches!(wr, Writer::Ws(_));
    let mut app = AppOut::default();
    loop {
        // A client that stopped reading: closed, nothing dropped (a handset resumes).
        // Its `bye` only if that goes within a moment (else the link is closed with the
        // reason: a `bye` behind what it hasn't read would never reach it).
        if rx.behind() {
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
                if let Some((text, ping)) = app.next(data, ws) {
                    if !watched(wr.app(text, ping), rx, stall).await? {
                        return Ok(());
                    }
                    continue;
                }
                tokio::select! {
                    biased;
                    o = rx.recv() => o,
                    _ = sound.ready.notified() => continue,
                    _ = data.ready.notified() => continue,
                    _ = until(app.waits) => continue,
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
                Message::Pong(b) => <[u8; 8]>::try_from(&b[..])
                    .map_or(In::Other, |n| In::Pong(u64::from_be_bytes(n))),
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
/// session waits for that when the connection goes. `acks`: what its client said of app
/// data.
pub(crate) async fn run(
    voice: Voice,
    (mut rd, mut wr): (Reader, Writer),
    who: Who,
    peer: IpAddr,
    resume: Option<String>,
    have: Option<String>,
    acks: DataAcks,
) {
    // JSON isn't dropped for a client that reads (it was, past 256 queued, and a reader
    // then waited for good); one too far behind is closed. Sound has its own queue
    // (hub::FrameQueue).
    let guest = who.guest_from.is_some();
    let (tx, mut rx) = out::queue(if guest {
        out::WAITING_MOST_GUEST
    } else {
        out::WAITING_MOST
    });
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
            let (hub, tx, acks) = (hub.clone(), tx.clone(), acks.clone());
            tokio::task::spawn_blocking(move || {
                hub.handset_resume_on(&h, &t, tx, have.as_ref(), &acks)
            })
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
            // checked, or a guest past the site's limits: `bye`, final. A fault here, the
            // store's: an `error`, after which clients try again.)
            // (A handset afresh: an earlier session of it is taken over, its channels
            // joined again, its driver's channels joined, §V.13.)
            let connected = {
                let (hub, tx) = (hub.clone(), tx.clone());
                tokio::task::spawn_blocking(move || hub.begin(who, tx, &acks))
                    .await
                    .unwrap_or_else(|_| Err(Code::Internal.why("the session couldn't be made")))
            };
            let (sid, frames) = match connected {
                Ok(c) => c,
                Err(why) => {
                    let last = if why.code == Code::Internal {
                        err("auth", &why)
                    } else {
                        json!({"t": "bye", "why": why.text})
                    };
                    let _ =
                        tokio::time::timeout(LINGER, wr.json(&last, voice.cfg.log_name.as_deref()))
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
            (sid, frames, 0)
        }
    };
    // (Its program knows of the session before anything it sends.)
    hub.tell_data_host();
    let data = hub.data_queue(sid, generation).unwrap_or_default();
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
    // App data on a stream of its own, where the client opens one (§V.14).
    let data_stream = link.clone().map(|c| {
        let (hub, data) = (hub.clone(), data.clone());
        tokio::spawn(crate::link::data_streams(hub, c, sid, generation, data))
    });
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
    let app_data = data.clone();
    let writer_name = name.clone();
    let writer_log = voice.cfg.log_name.clone();
    // A write that takes nothing for the idle timeout: the client is as gone as one that
    // sends nothing for it (the session ends; a handset resumes).
    let stall = idle;
    let mut writer = tokio::spawn(async move {
        match write_out(
            &mut wr,
            &mut rx,
            &sound,
            &app_data,
            stall,
            writer_log.as_deref(),
        )
        .await
        {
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
    // Sound on the stream: at most `MAX_STREAM_SOUND_PER_S` a second go on to the hub
    // (each takes its lock), and `MAX_STREAM_SOUND_BURST` at once after a pause; the rest
    // are dropped here, counted.
    let mut sound_rate = Bucket::new(
        crate::hub::MAX_STREAM_SOUND_PER_S,
        crate::hub::MAX_STREAM_SOUND_BURST,
    );
    let mut joiner = idn_voice_audio::data::Joiner::default();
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
                let Ok(mut v) = serde_json::from_str::<Value>(&t) else {
                    // (It names no command: the error neither.)
                    let e = err("", &Code::BadRequest.why("not JSON"));
                    if tx.send(Out::Json(e)).is_err() {
                        break;
                    }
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
                // App data: a piece of it, or a message whole. Its answer comes by itself
                // (the commands after it don't wait for the site's program).
                if v["t"] == "data_part" {
                    match join(&mut joiner, &v) {
                        None => continue,
                        Some(Ok(whole)) => v = whole,
                        Some(Err(e)) => {
                            hub.data_refused(sid, None, None, &e);
                            continue;
                        }
                    }
                }
                if v["t"] == "data" {
                    hub.data_request(sid, &v);
                    continue;
                }
                if v["t"] == "data_ack" {
                    hub.data_acked(sid, &v);
                    continue;
                }
                if let Some(mut reply) = command(&voice, sid, &v, client).await {
                    // Which command it answers, where the client numbered it.
                    if reply["t"] == "error"
                        && let Some(r) = reference(&v)
                    {
                        reply["ref"] = r;
                    }
                    if tx.send(Out::Json(reply)).is_err() {
                        break;
                    }
                }
            }
            In::Sound(b) if b.first() == Some(&1) => {
                if sound_rate.allow(std::time::Instant::now()) {
                    hub.media_in_on(sid, Some(generation), &b[1..]);
                } else {
                    hub.stream_sound_dropped();
                }
            }
            In::Pong(n) => data.pong(n),
            In::Close => break,
            _ => {}
        }
    }
    hub.detach(sid, generation, bye);
    hub.tell_data_host();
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
    for t in [datagrams_in, data_stream].into_iter().flatten() {
        t.abort();
    }
}

/// Handset `id` seen now, written down off the runtime (a store write: on Postgres, a
/// round trip).
fn seen(hub: &std::sync::Arc<crate::hub::Hub>, id: &str) {
    let (hub, id) = (hub.clone(), id.to_owned());
    tokio::task::spawn_blocking(move || hub.handset_seen(&id));
}

/// `per_s` events a second and up to `most` at once: a client's sound packets on its
/// stream, which come in one go after a pause, counted before anything is locked.
struct Bucket {
    per_s: f64,
    most: f64,
    /// How many more are taken as of `at`.
    left: f64,
    at: std::time::Instant,
}

impl Bucket {
    fn new(per_s: u32, most: u32) -> Bucket {
        Bucket {
            per_s: f64::from(per_s),
            most: f64::from(most),
            left: f64::from(most),
            at: std::time::Instant::now(),
        }
    }

    /// Whether one more is taken at `now`.
    fn allow(&mut self, now: std::time::Instant) -> bool {
        let since = now.saturating_duration_since(self.at).as_secs_f64();
        self.at = now;
        self.left = (self.left + since * self.per_s).min(self.most);
        if self.left < 1.0 {
            return false;
        }
        self.left -= 1.0;
        true
    }
}

/// At most `limit` events in each second: a client's sound datagrams, counted before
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

/// An error as a client is told it: what was refused, why in words, and its code.
pub(crate) fn err(what: &str, e: &Refusal) -> Value {
    json!({"t": "error", "what": what, "error": e.text, "code": e.code})
}

/// The longest text a command's `ref`, or an app data request's `id`, may be, bytes.
const MAX_REF: usize = 64;

/// A command's `ref`, its client's own mark for it (a number or a short text), given back
/// in the error that answers it; anything else isn't one.
fn reference(v: &Value) -> Option<Value> {
    mark(&v["ref"])
}

/// A client's own mark for a message, as it is given back: a number or a short text.
pub(crate) fn mark(v: &Value) -> Option<Value> {
    match v {
        Value::String(s) if s.len() > MAX_REF => None,
        r @ (Value::Number(_) | Value::String(_)) => Some(r.clone()),
        _ => None,
    }
}

/// A `join` refused: the error names its channel, so a client that sent several joins
/// knows which (§V.8).
fn join_err(channel: u32, e: &Refusal) -> Value {
    let mut v = err("join", e);
    v["channel"] = json!(channel);
    v
}

/// A command whose `field` is missing or can't be read.
fn unread(field: &str) -> Refusal {
    Code::BadRequest.why(format!("{field}: missing, or not what it must be"))
}

/// A command's whole number `field`.
fn number(v: &Value, field: &str) -> Result<u64, Refusal> {
    v[field].as_u64().ok_or_else(|| unread(field))
}

/// A command's channel. (Past 32 bits no channel: not another one cut down.)
fn channel(v: &Value) -> Result<u32, Refusal> {
    u32::try_from(number(v, "channel")?).map_err(|_| unread("channel"))
}

/// Whom a command is for ([`target`]).
fn whom(v: &Value) -> Result<Target, Refusal> {
    target(v).ok_or_else(|| {
        Code::BadRequest.why("whom it is for: channel, user, all or call, or channel with user")
    })
}

/// The answer to a client's command, `None` where another message is it. One that can't be
/// read (a field missing or of another type, a command not known) is refused as any other:
/// the client waits for an answer. `client`: the client's own address (what a channel
/// password's tries count against).
async fn command(voice: &Voice, sid: u32, v: &Value, client: IpAddr) -> Option<Value> {
    match run_one(voice, sid, v, client).await {
        Ok(answer) => answer,
        Err(e) => {
            // (Cut: a client's own text is given back.)
            let what: String = v["t"]
                .as_str()
                .unwrap_or_default()
                .chars()
                .take(32)
                .collect();
            Some(err(&what, &e))
        }
    }
}

/// [`command`]'s work; an error: the command couldn't be read.
async fn run_one(
    voice: &Voice,
    sid: u32,
    v: &Value,
    client: IpAddr,
) -> Result<Option<Value>, Refusal> {
    let hub = &voice.hub;
    let t = v["t"].as_str().unwrap_or_default();
    Ok(match t {
        "ping" => Some(json!({"t": "pong"})),
        "join" => {
            let c = channel(v)?;
            if let Err(e) = hub.may_join(sid) {
                return Ok(Some(join_err(c, &e)));
            }
            let password = match &v["password"] {
                Value::Null => None,
                Value::String(p) => Some(p.clone()),
                _ => return Err(unread("password")),
            };
            // A password: counted like a login, per client address and per channel
            // (§V.3), checked off the runtime, a few at once. Only a wrong
            // password stays counted: a full or missing channel isn't a guess.
            if password.is_some() {
                use idn_web::LoginRefused;
                // What the check said that is no wrong password.
                let other = Arc::new(OnceLock::new());
                let (h, said) = (hub.clone(), other.clone());
                let r = voice
                    .logins
                    .fails
                    .check_in_turn_async(
                        client,
                        Some(&format!("channel:{c}")),
                        &voice.logins.checks,
                        move || {
                            let e = match caught(|| h.join(sid, c, password.as_deref())) {
                                Ok(Ok(())) => return Ok(()),
                                Ok(Err(e)) if e.code == Code::CodeWrong => {
                                    return Err(LoginRefused::Wrong);
                                }
                                Ok(Err(e)) => e,
                                Err(_) => Code::Internal.why("join failed"),
                            };
                            // Taken back: unchecked as far as the limits go.
                            let _ = said.set(e);
                            Err(LoginRefused::Busy)
                        },
                    )
                    .await;
                return Ok(match r {
                    Ok(()) => None,
                    Err(LoginRefused::Wrong) => {
                        Some(join_err(c, &Code::CodeWrong.why("wrong password")))
                    }
                    Err(LoginRefused::TooMany) => Some(join_err(
                        c,
                        &Code::TooMany.why("too many tries; wait a minute"),
                    )),
                    Err(LoginRefused::Busy) => Some(match other.get() {
                        Some(e) => join_err(c, e),
                        None => join_err(c, &Code::Busy.why(LOGIN_BUSY)),
                    }),
                });
            }
            hub.join(sid, c, None).err().map(|e| join_err(c, &e))
        }
        "leave" => {
            hub.leave(sid, channel(v)?);
            None
        }
        "talk" => {
            if v["on"].as_bool().ok_or_else(|| unread("on"))? {
                let to = whom(v)?;
                // The client's talk number (its datagrams carry it, §V.14); 0: none.
                let n = v["n"]
                    .as_u64()
                    .and_then(|n| u32::try_from(n).ok())
                    .unwrap_or(0);
                // (One to a person reads the store, who takes instant calls: off the
                // runtime's threads. Waited for: the sound that follows is this talk's.)
                let started = if matches!(to, Target::User(_)) {
                    let h = hub.clone();
                    tokio::task::spawn_blocking(move || h.talk_start(sid, to, n))
                        .await
                        .unwrap_or_else(|_| Err(Code::Internal.why("the talk couldn't start")))
                } else {
                    hub.talk_start(sid, to, n)
                };
                started
                    .err()
                    .filter(|e| e.code != Code::Busy)
                    .map(|e| err("talk", &e))
            } else {
                hub.talk_stop(sid);
                None
            }
        }
        "call" => hub
            .call(sid, v["user"].as_str().ok_or_else(|| unread("user"))?)
            .err()
            .map(|e| err("call", &e)),
        "answer" => hub
            .answer(
                sid,
                number(v, "call")?,
                // (Left out: accepted. Anything but true or false is no yes.)
                match &v["accept"] {
                    Value::Null => true,
                    a => a.as_bool().ok_or_else(|| unread("accept"))?,
                },
            )
            .err()
            .map(|e| err("answer", &e)),
        "hangup" => hub
            .hangup(sid, number(v, "call")?)
            .err()
            .map(|e| err("hangup", &e)),
        // (The store, the site's users: off the runtime's threads.)
        "message" => {
            let to = whom(v)?;
            let (h, text) = (
                hub.clone(),
                v["text"].as_str().unwrap_or_default().to_owned(),
            );
            tokio::task::spawn_blocking(move || h.message(sid, &to, &text))
                .await
                .unwrap_or_else(|_| Err(Code::Internal.why("the message couldn't be sent")))
                .err()
                .map(|e| err("message", &e))
        }
        // History, missed talks and replays read the store (a scan, a recording's file):
        // off the runtime's threads, so a few sockets asking again and again can't stall
        // everyone's sound. (One at a time a session: its commands are taken in turn.)
        "history" => {
            let to = whom(v)?;
            hub.may_look_up(sid)?;
            let h = hub.clone();
            let found = tokio::task::spawn_blocking(move || h.history(sid, &to))
                .await
                .unwrap_or_else(|_| Err(Code::Internal.why("the history couldn't be read")));
            Some(match found {
                Ok(m) => {
                    json!({"t": "history", "to": {"channel": v["channel"], "user": v["user"]}, "messages": m})
                }
                Err(e) => err("history", &e),
            })
        }
        "missed" => {
            let since = v["since_ms"].as_i64().unwrap_or(0);
            hub.may_look_up(sid)?;
            let h = hub.clone();
            let found = tokio::task::spawn_blocking(move || h.missed(sid, since))
                .await
                .unwrap_or_default();
            Some(json!({"t": "missed", "transmissions": found}))
        }
        "replay" => {
            let tid = number(v, "id")?;
            let h = hub.clone();
            tokio::task::spawn_blocking(move || h.replay(sid, tid))
                .await
                .unwrap_or_else(|_| Err(Code::Internal.why("the recording couldn't be read")))
                .err()
                .map(|e| err("replay", &e))
        }
        // (A store write, the site's users: off the runtime's threads, as the store's reads.)
        "settings" => {
            let s: UserSettings =
                serde_json::from_value(v["settings"].clone()).map_err(|_| unread("settings"))?;
            let (h, from) = (hub.clone(), s.instant_from);
            let done = tokio::task::spawn_blocking(move || h.set_instant_from(sid, from))
                .await
                .unwrap_or_else(|_| Err(Code::Internal.why("the settings couldn't be kept")));
            Some(match done {
                Ok(()) => json!({"t": "settings", "settings": {"instant_from": from}}),
                Err(e) => err("settings", &e),
            })
        }
        "users" => {
            // Signed-in users only: a guest got every site account's name (a bug
            // round).
            if !hub.who(sid).is_some_and(|w| w.user) {
                return Err(Code::NotSignedIn.why("sign in to see the site's people"));
            }
            hub.may_look_up(sid)?;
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
                    Err(e) => err("sos", &e),
                },
            )
        }
        "sos_ack" => {
            let id = number(v, "id")?;
            // (No session any more: nobody to answer.)
            let Some(by) = hub.who(sid).map(|w| w.name) else {
                return Ok(None);
            };
            hub.sos_ack(id, &by, Some(sid))
                .err()
                .map(|e| err("sos_ack", &e))
        }
        _ => return Err(Code::BadRequest.why("no such command")),
    })
}

#[cfg(test)]
mod tests {
    use super::{AppOut, Bucket, PerSecond, command, err, reference};
    use crate::data::{DataQueue, Item};
    use crate::{Host, LoginRefused, User, Voice, VoiceConfig};
    use idn_common::code::Code;
    use serde_json::json;
    use std::net::IpAddr;
    use std::sync::Arc;
    use std::time::Duration;

    struct NoUsers;

    impl Host for NoUsers {
        fn session_user(&self, _: &axum::http::HeaderMap) -> Option<User> {
            None
        }
        fn login(&self, _: &str, _: &str, _: IpAddr) -> Result<User, LoginRefused> {
            Err(LoginRefused::Wrong)
        }
        fn users(&self) -> Vec<User> {
            Vec::new()
        }
        fn audit(&self, _: &str, _: &str, _: serde_json::Value) {}
    }

    /// A channel's password that got no turn to be checked is refused as busy, however often
    /// it is tried: never as too many tries, and nothing is counted.
    #[tokio::test]
    async fn a_join_with_no_turn_in_time_is_busy() {
        let d = idn_common::testing::TempDir::new("voice-join-busy");
        let mut v = Voice::start(VoiceConfig::new(d.to_path_buf()), Arc::new(NoUsers)).unwrap();
        let mut logins = crate::http::Logins::default();
        logins.checks = idn_web::PasswordChecks::new(1).with_wait(Duration::from_millis(20));
        v.logins = Arc::new(logins);
        let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let l = v.logins.clone();
        let held = std::thread::spawn(move || {
            l.checks
                .run_blocking(|| {
                    started_tx.send(()).unwrap();
                    go_rx.recv().ok();
                })
                .unwrap();
        });
        started_rx.recv().unwrap();
        let ip = IpAddr::from([10, 0, 0, 1]);
        let join = json!({"t": "join", "channel": 1, "password": "abc"});
        for _ in 0..7 {
            assert_eq!(
                command(&v, 1, &join, ip).await,
                Some(json!({
                    "t": "error", "what": "join", "channel": 1,
                    "error": "busy: try again in a moment", "code": "busy"
                }))
            );
        }
        assert!(v.logins.fails.allowed(ip));
        go_tx.send(()).unwrap();
        held.join().unwrap();
    }

    /// A command that can't be read, or that there isn't, is answered as a refused one is.
    #[tokio::test]
    async fn an_unreadable_command_is_answered() {
        let d = idn_common::testing::TempDir::new("voice-unread");
        let v = Voice::start(VoiceConfig::new(d.to_path_buf()), Arc::new(NoUsers)).unwrap();
        let ip = IpAddr::from([10, 0, 0, 1]);
        for bad in [
            json!({"t": "join"}),
            json!({"t": "join", "channel": "3"}),
            json!({"t": "join", "channel": 3, "password": 7}),
            json!({"t": "leave", "channel": (1u64 << 32) + 3}),
            json!({"t": "talk", "on": true}),
            json!({"t": "talk", "on": "yes", "channel": 3}),
            json!({"t": "call"}),
            json!({"t": "answer", "call": 1, "accept": "no"}),
            json!({"t": "hangup", "call": "1"}),
            json!({"t": "message", "text": "hi"}),
            json!({"t": "history"}),
            json!({"t": "replay"}),
            json!({"t": "settings", "settings": {"instant_from": "nobody"}}),
            json!({"t": "sos_ack"}),
            json!({"t": "dance"}),
        ] {
            let a = command(&v, 1, &bad, ip).await.unwrap_or_default();
            assert_eq!(a["t"], "error", "{bad}");
            assert_eq!(a["what"], bad["t"], "{bad}");
            assert_eq!(a["code"], "bad_request", "{bad}");
        }
        let gone = json!({"t": "hangup", "call": 9});
        let a = command(&v, 1, &gone, ip).await.unwrap_or_default();
        assert_eq!(
            (&a["what"], &a["code"]),
            (&json!("hangup"), &json!("not_found"))
        );
    }

    /// An error has its code beside its words, and the command's `ref` where it is a number
    /// or a short text.
    #[test]
    fn errors_have_a_code_and_the_commands_ref() {
        assert_eq!(
            err("join", &Code::NotFound.why("no such channel")),
            json!({"t": "error", "what": "join", "error": "no such channel", "code": "not_found"})
        );
        assert_eq!(reference(&json!({"ref": 7})), Some(json!(7)));
        assert_eq!(reference(&json!({"ref": "a-7"})), Some(json!("a-7")));
        for v in [
            json!({}),
            json!({"ref": null}),
            json!({"ref": {"a": 1}}),
            json!({"ref": "x".repeat(65)}),
        ] {
            assert_eq!(reference(&v), None);
        }
    }

    /// On a WebSocket a long message goes in pieces, one unanswered at a time; what was
    /// emptied meanwhile takes its rest with it. On the link's stream it goes whole.
    #[tokio::test]
    async fn app_data_goes_a_piece_at_a_time() {
        let item = |n: usize| Item {
            text: "x".repeat(n).into(),
            piece: 1024,
        };
        let q = DataQueue::default();
        let mut out = AppOut::default();
        q.push(item(10));
        q.push(item(2500));
        q.push(item(20));
        // A short one asks for nothing.
        assert_eq!(out.next(&q, true), Some(("x".repeat(10), None)));
        let (first, ping) = out.next(&q, true).unwrap();
        assert!(first.contains("data_part") && ping == Some(1));
        assert!(out.next(&q, true).is_none(), "its ping not answered");
        q.pong(1);
        assert_eq!(out.next(&q, true).unwrap().1, Some(2));
        // No answer ever: it goes on after a while.
        tokio::time::sleep(super::PONG_WITHIN).await;
        assert!(out.next(&q, true).unwrap().0.contains("\"i\":2"));
        assert_eq!(out.next(&q, true).unwrap().0.len(), 20);
        q.push(item(2500));
        assert!(out.next(&q, true).is_some());
        q.clear();
        q.pong(9);
        assert!(out.next(&q, true).is_none());
        q.push(item(2500));
        assert_eq!(AppOut::default().next(&q, false).unwrap().0.len(), 2500);
    }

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

    /// A talker's backlog after a pause is taken whole; a flood is held to the rate.
    #[test]
    fn a_backlog_at_once_is_taken_a_flood_is_not() {
        use crate::hub::{MAX_STREAM_SOUND_BURST, MAX_STREAM_SOUND_PER_S};
        let ms = std::time::Duration::from_millis;
        let mut b = Bucket::new(MAX_STREAM_SOUND_PER_S, MAX_STREAM_SOUND_BURST);
        // 9 s of 10 ms frames at once, then live talk on.
        let t = b.at + ms(9_000);
        assert!((0..900).all(|_| b.allow(t)));
        assert!((1..=500).all(|k| b.allow(t + ms(10 * k))));
        // A flood of 10 a millisecond for 10 s.
        let t = t + ms(10_000);
        let taken = (0..100_000u64).filter(|k| b.allow(t + ms(k / 10))).count();
        assert!((5_990..=6_010).contains(&taken), "{taken}");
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
