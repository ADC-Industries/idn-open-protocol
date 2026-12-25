//! The broker (the `broker` feature); the crate's own documentation says what it does.

use idn_common::sync::LockOk as _;
use idn_web::limits::caught;
use idn_web::{LoginRefused, Logins, NoCheck, PasswordChecks};
mod v311;

use bytes::{Bytes, BytesMut};
use idn_store::{Store, Table};
use rumqttc::v5::mqttbytes::v5::{
    ConnAck, ConnAckProperties, ConnectReturnCode, Disconnect, DisconnectReasonCode, Packet,
    PingResp, PubAck, PubAckReason, Publish, PublishProperties, RetainForwardRule, SubAck,
    SubscribeReasonCode, UnsubAck, UnsubAckReason,
};
use rumqttc::v5::mqttbytes::{self as mb, QoS};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;

mod packets;
use packets::*;

mod client;
mod store;
mod users;

fn err(m: impl std::fmt::Display) -> io::Error {
    idn_common::err::other(format_args!("mqtt: {m}"))
}

/// The largest packet taken or sent (a 16 MiB item plus its topic and properties).
const MAX_PACKET: u32 = (16 << 20) + 65536;
/// QoS 1 messages in flight to one client at once (at most what it allows).
const IN_FLIGHT: u16 = 100;

const SESSIONS: Table<str, [u8]> = Table::new("sessions");
/// A persistent session's waiting messages: client id, a NUL, the sequence (u64 BE).
const QUEUE: Table<[u8], [u8]> = Table::new("queue");
const RETAINED: Table<str, [u8]> = Table::new("retained");
/// Logins: user name → Argon2id hash.
const USERS: Table<str, str> = Table::new("users");
/// Messages published when nothing took them, kept to go when a session subscribes
/// ([`Broker::publish_or_hold`]): a number → when it was held (ms, BE) and the message.
const HELD: Table<u64, [u8]> = Table::new("held");
/// Held messages kept at most (the oldest go).
const MAX_HELD: u64 = 10_000;
/// Bytes of held messages kept at most, all together (the oldest go): large messages
/// held for long would otherwise fill the store's disk.
const MAX_HELD_BYTES: u64 = 256 * 1024 * 1024;
/// Held messages read at a time when they are released (and their bytes), so a release
/// never holds them all in memory at once.
const RELEASE_ROWS: usize = 256;
const RELEASE_BYTES: usize = 16 * 1024 * 1024;

/// Every table of the broker's store, for a program moving an old `mqtt.redb` into its
/// own store (`idn_store::snapshot::move_from_redb`).
pub const TABLES: &[&dyn idn_store::snapshot::AnyTable] =
    &[&SESSIONS, &QUEUE, &RETAINED, &USERS, &HELD];

/// A message as the broker keeps and routes it.
#[derive(Debug, Clone, PartialEq)]
pub struct Msg {
    pub topic: String,
    pub payload: Bytes,
    pub qos: u8,
    pub retain: bool,
    pub props: Props,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Props {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_topic: Option<String>,
    /// Base64 in storage.
    #[serde(default, skip_serializing_if = "Option::is_none", with = "opt_b64")]
    pub correlation: Option<Vec<u8>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub user: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload_format: Option<u8>,
    /// When it expires (ms since 1970), from the message expiry interval.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_ms: Option<i64>,
}

mod opt_b64 {
    use serde::{Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(v: &Option<Vec<u8>>, s: S) -> Result<S::Ok, S::Error> {
        match v {
            Some(b) => s.serialize_str(&idn_common::text::base64(b)),
            None => s.serialize_none(),
        }
    }
    pub fn deserialize<'d, D: Deserializer<'d>>(d: D) -> Result<Option<Vec<u8>>, D::Error> {
        let s: Option<String> = Option::deserialize(d)?;
        Ok(s.and_then(|s| idn_common::text::unbase64_r(s).ok()))
    }
}

impl Msg {
    pub fn new(topic: &str, payload: impl Into<Bytes>, qos: u8, retain: bool) -> Msg {
        Msg {
            topic: topic.to_owned(),
            payload: payload.into(),
            qos,
            retain,
            props: Props::default(),
        }
    }

    fn encode(&self) -> Vec<u8> {
        let props = serde_json::to_vec(&self.props).unwrap_or_default();
        let mut b = Vec::with_capacity(8 + self.topic.len() + props.len() + self.payload.len());
        b.push(self.qos);
        b.push(self.retain as u8);
        b.extend_from_slice(&(self.topic.len() as u16).to_le_bytes());
        b.extend_from_slice(self.topic.as_bytes());
        b.extend_from_slice(&(props.len() as u32).to_le_bytes());
        b.extend_from_slice(&props);
        b.extend_from_slice(&self.payload);
        b
    }

    fn decode(b: &[u8]) -> Option<Msg> {
        let tl = u16::from_le_bytes(b.get(2..4)?.try_into().ok()?) as usize;
        let topic = std::str::from_utf8(b.get(4..4 + tl)?).ok()?.to_owned();
        let at = 4 + tl;
        let pl = u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?) as usize;
        let props = serde_json::from_slice(b.get(at + 4..at + 4 + pl)?).ok()?;
        Some(Msg {
            qos: *b.first()?,
            retain: *b.get(1)? != 0,
            topic,
            props,
            payload: Bytes::copy_from_slice(b.get(at + 4 + pl..)?),
        })
    }

    fn expired(&self) -> bool {
        self.props.expires_ms.is_some_and(|e| now_ms() > e)
    }

    /// The bytes it takes while it waits for a connection, as counted against
    /// [`MAX_BEHIND`]: its topic, payload and properties, and [`MSG_OVERHEAD`] (its
    /// payload alone let empty messages with long topics pile up without limit).
    fn cost(&self) -> usize {
        let p = &self.props;
        MSG_OVERHEAD
            + self.topic.len()
            + self.payload.len()
            + p.response_topic.as_ref().map_or(0, String::len)
            + p.correlation.as_ref().map_or(0, Vec::len)
            + p.content_type.as_ref().map_or(0, String::len)
            + p.user.iter().map(|(k, v)| k.len() + v.len()).sum::<usize>()
    }

    fn from_publish(p: &Publish) -> io::Result<Msg> {
        let topic = std::str::from_utf8(&p.topic)
            .map_err(|_| err("topic isn't text"))?
            .to_owned();
        let pr = p.properties.clone().unwrap_or_default();
        Ok(Msg {
            topic,
            payload: p.payload.clone(),
            qos: (p.qos as u8).min(1),
            retain: p.retain,
            props: Props {
                response_topic: pr.response_topic,
                correlation: pr.correlation_data.map(|c| c.to_vec()),
                user: pr.user_properties,
                content_type: pr.content_type,
                payload_format: pr.payload_format_indicator,
                expires_ms: pr
                    .message_expiry_interval
                    .map(|s| now_ms() + s as i64 * 1000),
            },
        })
    }

    fn to_publish(&self, pkid: u16, dup: bool) -> Publish {
        let remaining = self
            .props
            .expires_ms
            .map(|e| ((e - now_ms()).max(1000) / 1000) as u32);
        let props = PublishProperties {
            payload_format_indicator: self.props.payload_format,
            message_expiry_interval: remaining,
            topic_alias: None,
            response_topic: self.props.response_topic.clone(),
            correlation_data: self.props.correlation.clone().map(Bytes::from),
            user_properties: self.props.user.clone(),
            subscription_identifiers: Vec::new(),
            content_type: self.props.content_type.clone(),
        };
        let mut p = Publish::new(
            self.topic.clone(),
            if self.qos >= 1 {
                QoS::AtLeastOnce
            } else {
                QoS::AtMostOnce
            },
            self.payload.clone(),
            Some(props),
        );
        p.retain = self.retain;
        p.pkid = pkid;
        p.dup = dup;
        p
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Sub {
    filter: String,
    qos: u8,
    nolocal: bool,
    /// Retain as published.
    rap: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct SessionRec {
    subs: Vec<Sub>,
    /// Session expiry interval, seconds (0: ends with the connection).
    expiry_s: u32,
    /// When its client went away (ms), if it did.
    gone_ms: Option<i64>,
    #[serde(default)]
    next_seq: u64,
    /// The login that made it: another login's client with the same id may not take it
    /// over, nor its messages. `None`: an open (loopback) client's.
    #[serde(default)]
    user: Option<String>,
}

/// What a connection is told to do.
enum Out {
    /// A message for it (not stored: QoS 0, or a session that ends with the connection).
    Deliver(Msg),
    /// Its stored queue has more.
    Queued,
    /// Taken over by a newer connection with the same client id.
    Kick,
    /// The broker is turned off: told so, then closed (its will published).
    Shutdown,
    /// Too far behind: closed (its will published).
    Behind,
    /// Its login was removed or its password changed: closed (its will published).
    LoginGone,
}

struct Live {
    tx: mpsc::UnboundedSender<Out>,
    conn: u64,
    /// Bytes handed to it and not yet written ([`Msg::cost`]): past [`MAX_BEHIND`], it is
    /// disconnected (a client reading slower than its subscriptions arrive grew the broker
    /// without limit).
    queued: Arc<std::sync::atomic::AtomicUsize>,
}

/// Bytes a connection may be behind before it is disconnected.
pub(crate) const MAX_BEHIND: usize = 32 << 20;
/// What one message waiting for a connection costs beyond its topic, payload and
/// properties (the message itself, its allocations, its place in the channel).
const MSG_OVERHEAD: usize = 256;

impl Live {
    /// Hands `m` to the connection, or tells it it is too far behind.
    fn deliver(&self, m: Msg) {
        use std::sync::atomic::Ordering;
        let n = m.cost();
        if self.queued.fetch_add(n, Ordering::Relaxed) + n > MAX_BEHIND {
            self.queued.fetch_sub(n, Ordering::Relaxed);
            let _ = self.tx.send(Out::Behind);
            return;
        }
        let _ = self.tx.send(Out::Deliver(m));
    }
}

/// What [`Broker::keep`] stored: for how many sessions; the messages for clients connected
/// now (client, its connection, message), to hand over once stored; the connections whose
/// queue grew.
type Kept = (
    usize,
    Vec<(String, u64, Msg)>,
    Vec<mpsc::UnboundedSender<Out>>,
);

#[derive(Default)]
struct State {
    live: HashMap<String, Live>,
    sessions: HashMap<String, SessionRec>,
    /// QoS 1 messages each client sent lately: (packet id, topic and payload's hash,
    /// when). One sent again (DUP: its PUBACK was lost with the connection) is acked, not
    /// acted on twice — a command to a machine was run twice.
    recent: HashMap<String, std::collections::VecDeque<(u16, u64, std::time::Instant)>>,
    /// When `recent` was last swept of clients gone ([`RECENT_SWEEP`]).
    swept: Option<std::time::Instant>,
}

/// Over 1024 clients in `State::recent`, those gone for good are let go at most this
/// often (on every QoS 1 message, the whole map under the state's lock).
const RECENT_SWEEP: Duration = Duration::from_secs(60);

impl State {
    /// Remembers a QoS 1 message as taken (after it was handed on and kept).
    fn taken(&mut self, client: &str, pkid: u16, m: &Msg) {
        let hash = Self::hash_of(m);
        self.recent
            .entry(client.to_owned())
            .or_default()
            .push_back((pkid, hash, std::time::Instant::now()));
    }

    fn hash_of(m: &Msg) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        m.topic.hash(&mut h);
        m.payload.hash(&mut h);
        h.finish()
    }

    /// Whether this QoS 1 message, resent (DUP), was taken already.
    fn seen_before(&mut self, client: &str, pkid: u16, m: &Msg, dup: bool) -> bool {
        let hash = Self::hash_of(m);
        let keep = std::time::Duration::from_secs(600);
        // (Clients gone for good let go now and then.)
        if self.recent.len() > 1024 && self.swept.is_none_or(|t| t.elapsed() >= RECENT_SWEEP) {
            self.swept = Some(std::time::Instant::now());
            self.recent
                .retain(|_, q| q.back().is_some_and(|e| e.2.elapsed() <= keep));
        }
        let q = self.recent.entry(client.to_owned()).or_default();
        while q.front().is_some_and(|e| e.2.elapsed() > keep) || q.len() > 256 {
            q.pop_front();
        }
        dup && q.iter().any(|e| e.0 == pkid && e.1 == hash)
    }
}

/// What clients publish that the Site Manager acts on (idn-site-manager.md §SM.6.2): commands to machines
/// (`idn/<machine>/cmd/<type>`), answers to machines' requests (`idn/<machine>/res/<id>`).
/// None of it unless the program turned it on ([`Broker::set_commands`]), which is off by
/// default — `Subscribed` and a Node's own `Local` are not commands and always come.
#[derive(Debug)]
pub enum Hook {
    Command {
        machine: String,
        kind: String,
        msg: Msg,
        /// Said once the command is held (saved): the client's PUBACK waits for it.
        saved: Saved,
    },
    Answer {
        machine: String,
        id: String,
        msg: Msg,
    },
    /// An application refused an item (idn-site-manager.md §SM.6.5): `idn/<machine>/nack/<item id>`, the
    /// payload `{"code", "reason"}` (or the reason as text).
    Nack {
        machine: String,
        id: String,
        msg: Msg,
    },
    /// A session subscribed: messages kept for want of a subscriber may now have one.
    Subscribed,
    /// For a machine's local MQTT (idn-site-manager.md §SM.6.4): published to `idn/<machine>/to/<topic>`,
    /// to be published there as `<topic>`.
    Down {
        machine: String,
        topic: String,
        msg: Msg,
    },
    /// A local broker's message taken into the Node's outbox: the PUBACK waits for it.
    Local { msg: Msg, saved: Saved },
}

/// Told when what a hook carries is safely kept, so the publisher's PUBACK says so only
/// then: acked first, a Site Manager or a Node stopping in between lost a command or a
/// device's message the device thought delivered. Dropped
/// without a word: taken as kept (as before).
#[derive(Debug)]
pub struct Saved(Option<tokio::sync::oneshot::Sender<bool>>);

impl Saved {
    fn new() -> (Saved, tokio::sync::oneshot::Receiver<bool>) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        (Saved(Some(tx)), rx)
    }

    /// Kept (`true`), or not (the publisher is told it failed).
    pub fn done(mut self, ok: bool) {
        if let Some(t) = self.0.take() {
            let _ = t.send(ok);
        }
    }
}

impl Drop for Saved {
    fn drop(&mut self) {
        if let Some(t) = self.0.take() {
            let _ = t.send(true);
        }
    }
}

/// What kind of broker: the site's (the Site Manager's, idn-site-manager.md §SM.6), or a
/// Node's local one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// The site's one broker: `idn/site/…` and what machines send (`idn/<machine>/status`,
    /// `report`, `v/…`, `m/…`, `f/…`, `req/…`, `chat-in/…`, `local/…`) are the Site
    /// Manager's own, closed to clients; every other topic is open to logged-in clients
    /// (the site's programs, Companion, Home Assistant, a plant's application). Commands,
    /// answers and down-link topics are handed to the Site Manager only with
    /// [`Broker::set_commands`] on.
    Site,
    /// A Node's local broker: any topic; everything published handed over, to go up the
    /// link.
    Local,
}

impl Role {
    /// Whether a client may not publish to `topic`.
    fn reserves(self, topic: &str) -> bool {
        match self {
            Role::Site => reserved(topic),
            Role::Local => false,
        }
    }
}

/// Milliseconds since 1970.
pub fn now_ms() -> i64 {
    idn_common::epoch::millis() as i64
}

struct Inner {
    db: Store,
    role: Role,
    /// Whether what a client publishes to a command topic is acted on
    /// ([`Broker::set_commands`]); off until the program says otherwise.
    commands: std::sync::atomic::AtomicBool,
    /// Whether the log has already said a command topic was published to with commands
    /// off: said once, so a client retrying can't fill the log.
    said_commands_off: std::sync::atomic::AtomicBool,
    state: Mutex<State>,
    hooks: mpsc::UnboundedSender<Hook>,
    next_conn: std::sync::atomic::AtomicU64,
    /// Password checks running at once (Argon2: tens of ms and 19 MiB each), off the
    /// runtime's threads.
    checks: PasswordChecks,
    /// Failed logins by address and by name (as the Site Managers' web logins: 5 an
    /// address and 20 a name in a minute).
    logins: Logins,
    /// The held messages' topics ([`Broker::publish_or_hold`]) with how many each, and
    /// their count and bytes, read from the store at first use; its lock is held across a hold or a release, so
    /// the two never interleave (a message published twice, or a newer one going before
    /// an older one of its topic).
    held: Mutex<Option<Held>>,
    /// Held over a stored message's write and its hand-over to the clients connected, so
    /// that they get the messages in the order the store took them (the last one given is
    /// the one retained).
    order: Mutex<()>,
    /// Whether the last save of a session failed: said once an outage, not for each
    /// client's.
    sessions_unsaved: std::sync::atomic::AtomicBool,
    /// The store's writes fail at their end (the tests' full disk).
    #[cfg(test)]
    fail_writes: std::sync::atomic::AtomicBool,
}

/// What is held ([`Broker::publish_or_hold`]), as the store has it.
#[derive(Default)]
struct Held {
    /// The topics, with how many messages each.
    topics: HashMap<String, usize>,
    /// The messages, and their bytes as stored.
    count: u64,
    bytes: u64,
}

/// The broker. Cheap to clone.
#[derive(Clone)]
pub struct Broker(Arc<Inner>);

/// A store call made from a task on the runtime: the worker thread is told it is about
/// to block (`block_in_place`), so the rest of the runtime's tasks move to another thread
/// while the store works. A write waits for the disk (redb's commit) or for a round trip
/// to the database (Postgres); without this, every client on that worker waited with it.
///
/// The call still runs on the thread that made it, so everything around it is as it was:
/// the order writes are made in, the store's own one-writer rule, and its check for a
/// write inside a write (a thread-local). On a single-threaded runtime (the tests), on a
/// `spawn_blocking` thread and off the runtime altogether (a program's own thread) the
/// call is simply made.
///
/// It must not be called while a `LocalSet` is being polled on a multi-threaded runtime:
/// tokio forbids `block_in_place` there, and the flavour alone doesn't say so. No part of
/// IDN uses a `LocalSet`.
fn off_runtime<T>(f: impl FnOnce() -> T) -> T {
    use tokio::runtime::{Handle, RuntimeFlavor};
    match Handle::try_current() {
        Ok(h) if h.runtime_flavor() == RuntimeFlavor::MultiThread => tokio::task::block_in_place(f),
        _ => f(),
    }
}

impl Broker {
    /// A write of the broker's store, off the runtime's threads ([`off_runtime`]).
    pub(crate) fn db_write<T>(
        &self,
        f: impl FnOnce(&idn_store::Write<'_>) -> io::Result<T>,
    ) -> io::Result<T> {
        off_runtime(|| self.store_write(f))
    }

    /// [`db_write`](Self::db_write) on the thread it is called on.
    fn store_write<T>(
        &self,
        f: impl FnOnce(&idn_store::Write<'_>) -> io::Result<T>,
    ) -> io::Result<T> {
        #[cfg(test)]
        if self
            .0
            .fail_writes
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            // As a full disk does: all of it done, then not kept.
            return self
                .0
                .db
                .write(|w| f(w).and_then(|_| Err(err("the write failed"))));
        }
        self.0.db.write(f)
    }

    /// The program stops: the broker's store closes by `until`
    /// ([`idn_store::Store::closing`]).
    pub fn store_closing(&self, until: std::time::Instant, call: std::time::Duration) {
        self.0.db.closing(until, call);
    }

    /// A read of the broker's store. On Postgres it goes off the runtime's threads
    /// ([`off_runtime`]) as a write does; on redb it doesn't: those reads are a look at
    /// memory-mapped pages, and handing the runtime's core to another thread for one
    /// would cost more than the read (a PUBACK and a subscription make one each).
    pub(crate) fn db_read<T>(
        &self,
        f: impl FnOnce(&idn_store::Read<'_>) -> io::Result<T>,
    ) -> io::Result<T> {
        match self.0.db.is_postgres() {
            true => off_runtime(|| self.0.db.read(f)),
            false => self.0.db.read(f),
        }
    }
}

/// Messages kept for one session at most (the oldest go).
const MAX_QUEUED: u64 = 10_000;
/// Filters one session may hold: more are refused (Quota exceeded). Every publish matches
/// every session's filters under the broker's lock, and one SUBSCRIBE could add a million
const MAX_SUBS: usize = 1_000;
/// The longest a session is kept after its client goes: 7 days (a 3.1.1 client's
/// persistent session was kept for 136 years; MQTT 5's asked for were taken as given).
pub const MAX_SESSION_EXPIRY: u32 = 7 * 24 * 3600;

fn queue_key(client: &str, seq: u64) -> Vec<u8> {
    let mut k = client.as_bytes().to_vec();
    k.push(0);
    k.extend_from_slice(&seq.to_be_bytes());
    k
}

/// Topics only the Site Manager writes (its own, what machines sent, their status and
/// reports).
fn reserved(topic: &str) -> bool {
    let l: Vec<&str> = topic.split('/').collect();
    if l.first() != Some(&"idn") {
        return false;
    }
    if l.get(1) == Some(&"site") {
        return true;
    }
    matches!(
        l.get(2),
        Some(&("status" | "report" | "v" | "m" | "f" | "req" | "chat-in" | "local"))
    )
}

impl Broker {
    /// Opens the Site Manager's broker in the redb file `path`; it reads [`Hook`]s from
    /// the receiver.
    pub fn open(path: &Path) -> io::Result<(Broker, mpsc::UnboundedReceiver<Hook>)> {
        Self::open_as(path, Role::Site)
    }

    /// Opens a broker of either [`Role`] in the redb file `path`.
    pub fn open_as(path: &Path, role: Role) -> io::Result<(Broker, mpsc::UnboundedReceiver<Hook>)> {
        Self::open_store_as(Store::open_redb(path)?, role)
    }

    /// Opens the Site Manager's broker in `store` (a redb file or an application's
    /// Postgres, the broker's own: it uses the table names `sessions`, `queue`, `retained`
    /// and `users`).
    pub fn open_store(store: Store) -> io::Result<(Broker, mpsc::UnboundedReceiver<Hook>)> {
        Self::open_store_as(store, Role::Site)
    }

    /// Opens a broker of either [`Role`] in `store`.
    pub fn open_store_as(
        db: Store,
        role: Role,
    ) -> io::Result<(Broker, mpsc::UnboundedReceiver<Hook>)> {
        let mut sessions = HashMap::new();
        // The start's own store call, before there is a broker to make it through
        // [`Broker::db_write`]: a program that opens its broker on a runtime's thread
        // (the Site Manager's link component does) shouldn't hold one for the scan.
        off_runtime(|| {
            db.write(|w| {
                w.scan(SESSIONS, .., false, |k, v| {
                    if let Ok(mut s) = serde_json::from_slice::<SessionRec>(&v) {
                        // Everyone was away while the broker was.
                        s.gone_ms.get_or_insert(now_ms());
                        // (Kept from before the cap: at most the longest now.)
                        s.expiry_s = s.expiry_s.min(MAX_SESSION_EXPIRY);
                        sessions.insert(k, s);
                    }
                    Ok(true)
                })?;
                w.create_table(SESSIONS)?;
                w.create_table(QUEUE)?;
                w.create_table(RETAINED)?;
                w.create_table(HELD)?;
                w.create_table(USERS)
            })
        })?;
        let (tx, rx) = mpsc::unbounded_channel();
        let b = Broker(Arc::new(Inner {
            db,
            role,
            commands: false.into(),
            said_commands_off: false.into(),
            state: Mutex::new(State {
                live: HashMap::new(),
                sessions,
                recent: HashMap::new(),
                swept: None,
            }),
            hooks: tx,
            next_conn: 1.into(),
            checks: PasswordChecks::default(),
            // No per-name limit: machine accounts are shared by many programs (one still
            // retrying an old password kept the updated ones out), and their passwords are
            // machine-made.
            logins: Logins::new(idn_web::LoginLimits {
                per_name: usize::MAX,
                ..Default::default()
            }),
            held: Mutex::new(None),
            order: Mutex::new(()),
            sessions_unsaved: false.into(),
            #[cfg(test)]
            fail_writes: false.into(),
        }));
        // Sessions whose expiry passed are forgotten, with their queues. Held weakly: a
        // broker let go of (stopped, or a start that failed after this) closes its store
        // and the task ends; it kept the file open for good.
        let me = Arc::downgrade(&b.0);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(60)).await;
                let Some(inner) = me.upgrade() else {
                    break;
                };
                let _ = Broker(inner).expire();
            }
        });
        Ok((b, rx))
    }

    // ---- logins

    // ---- routing

    /// Publishes as the Site Manager (any topic). Returns how many persistent sessions
    /// stored it and how many connected clients it went to straight.
    pub fn publish(&self, msg: &Msg) -> io::Result<(usize, usize)> {
        self.route(msg, None, false)
    }

    /// As [`Broker::publish`], to persistent sessions only (a message published before,
    /// kept for want of one).
    pub fn publish_persistent(&self, msg: &Msg) -> io::Result<usize> {
        self.route(msg, None, true).map(|r| r.0)
    }

    /// Whether some persistent session would store a QoS 1 message on `topic`.
    pub fn has_persistent_subscriber(&self, topic: &str) -> bool {
        let st = self.0.state.lock_ok();
        st.sessions.values().any(|s| {
            s.expiry_s > 0
                && s.subs
                    .iter()
                    .any(|f| f.qos >= 1 && mb::matches(topic, &f.filter))
        })
    }

    fn route(
        &self,
        msg: &Msg,
        from: Option<&str>,
        persistent_only: bool,
    ) -> io::Result<(usize, usize)> {
        // Nothing to keep (not retained, no persistent session takes it): straight to the
        // connected clients, no transaction. A commit syncs the disk, and one for each
        // message to connected clients alone limited a Site Manager's intake. A session
        // subscribing meanwhile is as one subscribing just after.
        if !(msg.retain && !persistent_only) {
            let mut st = self.0.state.lock_ok();
            let State { live, sessions, .. } = &mut *st;
            let best = |s: &SessionRec, client: &str| {
                s.subs
                    .iter()
                    .filter(|f| !(f.nolocal && from == Some(client)))
                    .filter(|f| mb::matches(&msg.topic, &f.filter))
                    .max_by_key(|f| f.qos)
                    .map(|f| f.qos)
            };
            let keeps = sessions
                .iter()
                .any(|(c, s)| s.expiry_s > 0 && best(s, c).is_some_and(|q| msg.qos.min(q) >= 1));
            if !keeps {
                let mut sent = 0;
                if !persistent_only {
                    for (client, s) in sessions.iter() {
                        let Some(q) = best(s, client) else { continue };
                        let Some(l) = live.get(client) else { continue };
                        // (Not retained here: a retained one always takes the path below.)
                        let mut m = msg.clone();
                        m.qos = msg.qos.min(q);
                        m.retain = false;
                        l.deliver(m);
                        sent += 1;
                    }
                }
                return Ok((0, sent));
            }
        }
        // One write transaction at a time, so numbers taken inside one are committed in
        // the order they were taken (a client reading its queue after a later number
        // never skips an earlier one). The broker's state is locked only to decide and
        // take the numbers, never across a store call: a slow store (Postgres) holds up
        // the publishers storing, not every client. The clients connected get it once it is
        // stored: a write that fails has handed nothing over, and the message sent again
        // comes once.
        off_runtime(|| {
            let _order = self.0.order.lock_ok();
            let (stored, direct, notify) =
                self.store_write(|w| self.keep(w, msg, from, persistent_only))?;
            for n in notify {
                let _ = n.send(Out::Queued);
            }
            let mut sent = 0;
            let st = self.0.state.lock_ok();
            for (client, conn, m) in direct {
                // (The same connection still: one made meanwhile has its own subscriptions.)
                if let Some(l) = st.live.get(&client).filter(|l| l.conn == conn) {
                    l.deliver(m);
                    sent += 1;
                }
            }
            Ok((stored, sent))
        })
    }

    /// Stores `msg` in the write `w`, for the sessions kept and as retained; how many
    /// sessions, and who is to be told once the write is done.
    fn keep(
        &self,
        w: &idn_store::Write<'_>,
        msg: &Msg,
        from: Option<&str>,
        persistent_only: bool,
    ) -> io::Result<Kept> {
        let mut stored = 0;
        let mut direct = Vec::new();
        let mut notify = Vec::new();
        // (Client, its sequence, the message as stored.)
        let mut rows: Vec<(String, u64, Vec<u8>)> = Vec::new();
        // The sessions given a new number, as they are after it.
        let mut changed: Vec<(String, Vec<u8>)> = Vec::new();
        {
            let mut st = self.0.state.lock_ok();
            let State { live, sessions, .. } = &mut *st;
            for (client, s) in sessions.iter_mut() {
                // The subscription granting the most, of those matching.
                let best = s
                    .subs
                    .iter()
                    .filter(|f| !(f.nolocal && from == Some(client.as_str())))
                    .filter(|f| mb::matches(&msg.topic, &f.filter))
                    .max_by_key(|f| f.qos);
                let Some(sub) = best else { continue };
                let mut m = msg.clone();
                m.qos = msg.qos.min(sub.qos);
                m.retain = sub.rap && msg.retain;
                if s.expiry_s > 0 && m.qos >= 1 {
                    // Taken in memory before it is stored: a write that fails leaves
                    // a gap in the numbers, never a number used twice.
                    s.next_seq += 1;
                    rows.push((client.clone(), s.next_seq, m.encode()));
                    changed.push((client.clone(), serde_json::to_vec(&*s).map_err(err)?));
                    stored += 1;
                    if let Some(l) = live.get(client) {
                        notify.push(l.tx.clone());
                    }
                } else if !persistent_only && let Some(l) = live.get(client) {
                    direct.push((client.clone(), l.conn, m));
                }
            }
        }
        if msg.retain && !persistent_only {
            if msg.payload.is_empty() {
                w.remove(RETAINED, msg.topic.as_str())?;
            } else {
                w.insert(RETAINED, msg.topic.as_str(), msg.encode().as_slice())?;
            }
        }
        for (client, seq, m) in &rows {
            w.insert(QUEUE, queue_key(client, *seq).as_slice(), m.as_slice())?;
            // The newest MAX_QUEUED kept for a session (its numbers follow on, so the
            // one that many back goes): an application gone for good grew the store
            // until the disk filled.
            if let Some(old) = seq.checked_sub(MAX_QUEUED) {
                w.remove(QUEUE, queue_key(client, old).as_slice())?;
            }
        }
        for (client, rec) in &changed {
            w.insert(SESSIONS, client.as_str(), rec.as_slice())?;
        }
        Ok((stored, direct, notify))
    }

    // ---- connections

    /// Hands `m` to the program; for a command (or a local message to bridge up), what
    /// says when it is kept.
    fn hook(&self, m: &Msg) -> Option<tokio::sync::oneshot::Receiver<bool>> {
        if self.0.role == Role::Local {
            let (saved, rx) = Saved::new();
            // (Nobody taking them: the device is told it failed, not acked.)
            if let Err(tokio::sync::mpsc::error::SendError(Hook::Local { saved, .. })) =
                self.0.hooks.send(Hook::Local {
                    msg: m.clone(),
                    saved,
                })
            {
                saved.done(false);
            }
            return Some(rx);
        }
        let l: Vec<&str> = m.topic.split('/').collect();
        if l.first() != Some(&"idn") || l.len() < 4 {
            return None;
        }
        // Commands over MQTT are off unless the Site Manager turns them on
        // ([`Broker::set_commands`]): what a client publishes to a command topic is
        // carried like any other message and nothing acts on it. Said once, so an
        // upgraded site that still publishes commands has something to read.
        if !self.commands() {
            if matches!(l[2], "cmd" | "res" | "nack" | "to")
                && !self
                    .0
                    .said_commands_off
                    .swap(true, std::sync::atomic::Ordering::Relaxed)
            {
                idn_open_protocol::log::log(&format!(
                    "mqtt: {}: MQTT commands are off (IDN_MQTT_COMMANDS); what is \
                     published to a command topic is carried, not acted on",
                    m.topic
                ));
            }
            return None;
        }
        let machine = l[1].to_owned();
        match l[2] {
            "cmd" => {
                let (saved, rx) = Saved::new();
                let _ = self.0.hooks.send(Hook::Command {
                    machine,
                    kind: l[3..].join("."),
                    msg: m.clone(),
                    saved,
                });
                return Some(rx);
            }
            "res" => {
                let _ = self.0.hooks.send(Hook::Answer {
                    machine,
                    id: l[3].to_owned(),
                    msg: m.clone(),
                });
            }
            "nack" => {
                let _ = self.0.hooks.send(Hook::Nack {
                    machine,
                    id: l[3].to_owned(),
                    msg: m.clone(),
                });
            }
            "to" => {
                let _ = self.0.hooks.send(Hook::Down {
                    machine,
                    topic: l[3..].join("/"),
                    msg: m.clone(),
                });
            }
            _ => {}
        }
        None
    }

    /// Whether the broker hands over what a client publishes to a command topic
    /// (`idn/<machine>/cmd/…`, `res/…`, `nack/…`, `to/…`, idn-site-manager.md §SM.6), for
    /// the Site Manager to act on. Off until this says otherwise: the broker is a broker,
    /// and IDN is driven through its API. A Node's local broker (`Role::Local`) is not
    /// affected — what a device publishes there goes up its link either way.
    pub fn set_commands(&self, on: bool) {
        self.0
            .commands
            .store(on, std::sync::atomic::Ordering::Relaxed);
    }

    /// Whether commands published to this broker are acted on.
    pub fn commands(&self) -> bool {
        self.0.commands.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Ends every client's connection (DISCONNECT "server shutting down"; their wills
    /// published, persistent sessions kept): the broker turned off.
    pub fn disconnect_all(&self) {
        let st = self.0.state.lock_ok();
        for l in st.live.values() {
            let _ = l.tx.send(Out::Shutdown);
        }
    }

    /// Clients connected now (client ids).
    pub fn clients(&self) -> Vec<String> {
        let st = self.0.state.lock_ok();
        let mut v: Vec<String> = st.live.keys().cloned().collect();
        v.sort();
        v
    }

    /// Whether any persistent session (session expiry above 0) is held, connected or
    /// not. Cheap: reads no queue.
    pub fn has_persistent_session(&self) -> bool {
        self.0
            .state
            .lock_ok()
            .sessions
            .values()
            .any(|s| s.expiry_s > 0)
    }

    /// Persistent sessions and the messages waiting for each.
    pub fn waiting(&self) -> HashMap<String, usize> {
        let names: HashSet<String> = self
            .0
            .state
            .lock_ok()
            .sessions
            .iter()
            .filter(|(_, s)| s.expiry_s > 0)
            .map(|(c, _)| c.clone())
            .collect();
        names
            .into_iter()
            .map(|c| {
                let n = self.queued(&c, 0, usize::MAX).map_or(0, |v| v.len());
                (c, n)
            })
            .collect()
    }
}

/// A message as it crosses the link between a Node's local broker and the Site Manager's
/// (idn-site-manager.md §SM.6.4): JSON with the payload in base64.
pub fn bridge_encode(m: &Msg) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "topic": m.topic,
        "payload": idn_common::text::base64(&m.payload),
        "retain": m.retain,
        "qos": m.qos,
        "props": m.props,
    }))
    .unwrap_or_default()
}

pub fn bridge_decode(b: &[u8]) -> Option<Msg> {
    let v: serde_json::Value = serde_json::from_slice(b).ok()?;
    let topic = v.get("topic")?.as_str()?.to_owned();
    let payload = idn_common::text::unbase64_r(v.get("payload")?.as_str()?).ok()?;
    Some(Msg {
        topic,
        payload: Bytes::from(payload),
        qos: v.get("qos").and_then(|q| q.as_u64()).unwrap_or(1).min(1) as u8,
        retain: v.get("retain").and_then(|r| r.as_bool()).unwrap_or(false),
        props: v
            .get("props")
            .and_then(|p| serde_json::from_value(p.clone()).ok())
            .unwrap_or_default(),
    })
}

/// How long a write may wait for the client to read: one that stopped reading (a laptop
/// asleep, a program hung) with its connection open is dropped, instead of its messages
/// piling up in the broker's memory.
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);

#[cfg(test)]
mod tests;
