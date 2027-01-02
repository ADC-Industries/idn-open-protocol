//! What the library tells the app: one [`Event`] at a time, from its own threads. Each is
//! also JSON ([`Event::to_json`]) for the C ABI.

use crate::data::Payload;
use serde_json::{Value, json};

/// The transport a connection runs on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    /// QUIC on IDN's link (`idn-voice/1`).
    Quic,
    /// The WebSocket over TLS (TCP).
    WebSocket,
}

impl Transport {
    pub fn name(self) -> &'static str {
        match self {
            Transport::Quic => "quic",
            Transport::WebSocket => "websocket",
        }
    }
}

/// Someone talking in a channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Talker {
    /// Their session (the `talker` of their sound frames).
    pub sid: u32,
    pub name: String,
    /// Who they are for good (`driver:…`, `handset:…`, a site user's name), if told.
    pub key: Option<String>,
    /// In a dispatch line: the driver (by key, and name) whose conversation the talk is in;
    /// a dispatcher answers with [`Target::Driver`](crate::Target::Driver). None for an
    /// announcement, and in any other channel.
    pub conversation: Option<String>,
    pub conversation_name: Option<String>,
}

/// An event.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// Connected (or moved over) on this transport; a `Hello` follows.
    Connected(Transport),
    /// The connection ended; the library connects again (`attempt` counts the tries since
    /// the last connection, 0 at once after a drop).
    Reconnecting { attempt: u32, why: String },
    /// The server's `hello` (VOICE-CLIENT.md §4.2), whole. `resumed`: the session went on
    /// (channels kept, missed sound coming); otherwise a fresh one.
    Hello { resumed: bool, hello: Value },
    /// The handset's driver changed (`hello.me.driver`: `{"id", "name"}`, or none).
    Driver { driver: Option<Value> },
    /// In a channel (joined, or put there by a driver's assignment).
    Joined { channel: u32, may_talk: bool },
    /// Out of a channel (`why`: `left`, `driver changed`, `access changed`, …).
    Left { channel: u32, why: String },
    /// Who talks in a channel now (empty: nobody).
    Talking { channel: u32, talkers: Vec<Talker> },
    /// This client's own talk started or ended (`why` when ended: `released`, `time
    /// limit`, `taken`, …), or was refused (`busy`).
    Talk { on: bool, why: Option<String> },
    /// A text message (the MESSAGE object).
    Message(Value),
    /// `sos` (dispatch: its `sos` names a `handset` or a `person`, the other null),
    /// `sos_sent` (this session's reached the server) or `sos_ack`: the server's message,
    /// whole.
    Sos(Value),
    /// A command refused (`what`: the command), a command dropped unsent by the
    /// configuration's limits (`hold_cmd_s`, `hold_message_s`, `hold_sos_s`, `hold_cmds`;
    /// `what`: its `t`, `error` starting "not sent"), or a connection's error. `code`: the
    /// server's word for why (`busy`, `too_many`, `code_wrong`, …; VOICE-CLIENT.md §4.2),
    /// none for the library's own; `channel`: a refused join's. (A channel joined again
    /// on a fresh session and refused as `busy` or `too_many` is tried again by the
    /// library a few times: [`Event::Joined`] tells when it is in.)
    Error {
        what: Option<String>,
        error: String,
        code: Option<String>,
        channel: Option<u32>,
    },
    /// The session ended for good: `bye` from the server (revoked, taken over by another
    /// connection of this handset), or the credential refused. The library stops; a new
    /// [`Client`](crate::Client) is needed (after enrolling again, for a refused one).
    /// ([`Client::close`](crate::Client::close) sends none: no event follows it.)
    Closed { why: String },
    /// App data the site's program pushed: each once. A push made while the link was lost
    /// comes with the next one, within the site's `data_keep_s` (60 s). The library
    /// acknowledges it once the event callback has returned.
    Data { topic: String, payload: Payload },
    /// Any other server message, whole (`members`, `presence`, `ring`, `call`, …). A
    /// `members` has `who`, `{name, key, dispatch}` for each of its names; `presence`'s
    /// `handsets` and `people` say `dispatch` (whether they have that permission).
    Other(Value),
}

impl Event {
    /// As the C ABI delivers it: `{"event": NAME, …}`.
    pub fn to_json(&self) -> Value {
        match self {
            Event::Connected(t) => json!({"event": "connected", "transport": t.name()}),
            Event::Reconnecting { attempt, why } => {
                json!({"event": "reconnecting", "attempt": attempt, "why": why})
            }
            Event::Hello { resumed, hello } => {
                json!({"event": "hello", "resumed": resumed, "hello": hello})
            }
            Event::Driver { driver } => json!({"event": "driver", "driver": driver}),
            Event::Joined { channel, may_talk } => {
                json!({"event": "joined", "channel": channel, "may_talk": may_talk})
            }
            Event::Left { channel, why } => {
                json!({"event": "left", "channel": channel, "why": why})
            }
            Event::Talking { channel, talkers } => json!({
                "event": "talking", "channel": channel,
                "talkers": talkers.iter().map(|t| json!({
                    "sid": t.sid, "name": t.name, "key": t.key,
                    "conversation": t.conversation, "conversation_name": t.conversation_name,
                })).collect::<Vec<_>>(),
            }),
            Event::Talk { on, why } => json!({"event": "talk", "on": on, "why": why}),
            Event::Message(m) => json!({"event": "message", "message": m}),
            Event::Sos(m) => json!({"event": "sos", "message": m}),
            Event::Error {
                what,
                error,
                code,
                channel,
            } => json!({
                "event": "error", "what": what, "error": error, "code": code, "channel": channel,
            }),
            Event::Closed { why } => json!({"event": "closed", "why": why}),
            Event::Data { topic, payload } => {
                json!({"event": "data", "topic": topic, "payload": payload.as_str()})
            }
            Event::Other(m) => json!({"event": "other", "message": m}),
        }
    }
}
