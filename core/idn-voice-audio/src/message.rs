//! Voice's JSON messages as its programs read and write them (docs/VOICE-CLIENT.md §4): one
//! copy for `voice-feed` and `voice-out` (idn-ffmpeg), so a program names a message and its
//! fields, not texts of its own. Only what those programs act on is here; any other message
//! is [`ServerMessage::Other`].
//!
//! Read as leniently as a client must: a field missing or of another type is as one not
//! given, the rest of its message still counts, and text that is no message is `Other`.

use crate::{hello, reason};
use serde_json::Value;
use std::collections::HashMap;

/// A jitter buffer's start and maximum, ms.
pub type JitterLimits = (u32, u32);

/// The jitter settings until the server gives some: the site settings' defaults.
pub const DEFAULT_LIMITS: JitterLimits =
    (hello::JITTER_START_MS.default, hello::JITTER_MAX_MS.default);

/// A channel in `hello`'s and `channels`' lists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelEntry {
    pub id: u64,
    /// Its frame length, ms (10 or 20), where the entry gives one.
    pub frame_ms: Option<u32>,
    /// Its jitter settings, where the entry gives a start.
    pub jitter: Option<JitterLimits>,
}

/// Someone talking, in a `talkers` message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TalkerEntry {
    /// The talking session (0 where not given).
    pub sid: u64,
    pub name: String,
    /// The talker's lasting key; `None` where null, empty or not given.
    pub key: Option<String>,
}

/// A message from the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerMessage {
    Hello {
        /// The site's frame length, ms (10 or 20).
        frame_ms: Option<u32>,
        /// The site's jitter settings (its `link` block's).
        jitter: Option<JitterLimits>,
        /// `None` where there is no list.
        channels: Option<Vec<ChannelEntry>>,
        /// The first channel this session is in (a program is in one).
        joined: Option<u64>,
    },
    /// The site's sound settings changed.
    Settings {
        frame_ms: Option<u32>,
        jitter: Option<JitterLimits>,
    },
    /// The site's link changed.
    Link { jitter: Option<JitterLimits> },
    /// The channel list changed.
    Channels { channels: Option<Vec<ChannelEntry>> },
    /// This session was put in a channel.
    Joined { channel: Option<u64> },
    /// Who talks in a channel now, in the server's order.
    Talkers {
        channel: Option<u64>,
        talkers: Vec<TalkerEntry>,
    },
    /// This session's talk started or ended (`why`).
    Talking {
        on: Option<bool>,
        why: Option<String>,
    },
    /// A talk refused: someone has the floor.
    Busy,
    /// Dispatch took the floor.
    Taken,
    /// A command (`what`) refused.
    Error { what: Option<String> },
    /// Anything else.
    Other,
}

fn text(v: &Value) -> Option<String> {
    v.as_str().map(str::to_owned)
}

/// `frame_ms` in a message or a channel list entry: 10 or 20, else none.
fn frame_ms(v: &Value) -> Option<u32> {
    match v["frame_ms"].as_u64() {
        Some(10) => Some(10),
        Some(20) => Some(20),
        _ => None,
    }
}

/// The jitter settings in a `link` block or a channel list entry; `None` without a start.
fn jitter(v: &Value) -> Option<JitterLimits> {
    let u32_of = |n: u64| u32::try_from(n).unwrap_or(u32::MAX);
    let start = u32_of(v[hello::JITTER_START_MS.name].as_u64()?);
    let max = v[hello::JITTER_MAX_MS.name]
        .as_u64()
        .map_or(DEFAULT_LIMITS.1, u32_of);
    Some((start, max))
}

/// A channel list; entries without an id are left out.
fn channels(v: &Value) -> Option<Vec<ChannelEntry>> {
    let list = v["channels"].as_array()?;
    Some(
        list.iter()
            .filter_map(|c| {
                Some(ChannelEntry {
                    id: c["id"].as_u64()?,
                    frame_ms: frame_ms(c),
                    jitter: jitter(c),
                })
            })
            .collect(),
    )
}

impl ServerMessage {
    /// A message read from its text.
    pub fn parse(json: &str) -> ServerMessage {
        serde_json::from_str(json).map_or(ServerMessage::Other, |v: Value| {
            ServerMessage::from_json(&v)
        })
    }

    /// A message read from its JSON.
    pub fn from_json(v: &Value) -> ServerMessage {
        match v["t"].as_str().unwrap_or_default() {
            "hello" => ServerMessage::Hello {
                frame_ms: frame_ms(v),
                jitter: jitter(&v["link"]),
                channels: channels(v),
                joined: v["joined"][0]["channel"].as_u64(),
            },
            "settings" => ServerMessage::Settings {
                frame_ms: frame_ms(v),
                jitter: jitter(&v["link"]),
            },
            "link" => ServerMessage::Link {
                jitter: jitter(&v["link"]),
            },
            "channels" => ServerMessage::Channels {
                channels: channels(v),
            },
            "joined" => ServerMessage::Joined {
                channel: v["channel"].as_u64(),
            },
            "talkers" => match v["talkers"].as_array() {
                Some(list) => ServerMessage::Talkers {
                    channel: v["channel"].as_u64(),
                    talkers: list
                        .iter()
                        .map(|t| TalkerEntry {
                            sid: t["sid"].as_u64().unwrap_or(0),
                            name: text(&t["name"]).unwrap_or_default(),
                            key: text(&t["key"]).filter(|k| !k.is_empty()),
                        })
                        .collect(),
                },
                None => ServerMessage::Other,
            },
            "talking" => ServerMessage::Talking {
                on: v["on"].as_bool(),
                why: text(&v["why"]),
            },
            "busy" => ServerMessage::Busy,
            "taken" => ServerMessage::Taken,
            "error" => ServerMessage::Error {
                what: text(&v["what"]),
            },
            _ => ServerMessage::Other,
        }
    }

    /// Whether this ends (or refuses) the session's own talk: `talking` off (but not a
    /// recording's roll-over: the server starts the talk again at once), `busy`, `taken`,
    /// or an error about the talk.
    pub fn ends_talk(&self) -> bool {
        match self {
            ServerMessage::Talking { on, why } => {
                *on == Some(false) && why.as_deref() != Some(reason::talk::NEW_RECORDING)
            }
            ServerMessage::Busy | ServerMessage::Taken => true,
            ServerMessage::Error { what } => what.as_deref() == Some("talk"),
            _ => false,
        }
    }

    /// Who talks in channel `ours` (in any while it isn't known yet), from a `talkers`
    /// message; `None` for another channel's or another message.
    pub fn talkers_in(&self, ours: Option<u64>) -> Option<&[TalkerEntry]> {
        match self {
            ServerMessage::Talkers { channel, talkers } if ours.is_none() || *channel == ours => {
                Some(talkers)
            }
            _ => None,
        }
    }
}

/// A command a program sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientMessage {
    /// A talk into a channel started.
    TalkOn { channel: u32 },
    /// The talk ended.
    TalkOff,
    /// Still there (the server ends a session quiet for its idle timeout).
    Ping,
}

impl ClientMessage {
    /// As it goes on the wire.
    pub fn to_json(self) -> String {
        match self {
            ClientMessage::TalkOn { channel } => {
                format!(r#"{{"t":"talk","on":true,"channel":{channel}}}"#)
            }
            ClientMessage::TalkOff => r#"{"t":"talk","on":false}"#.to_owned(),
            ClientMessage::Ping => r#"{"t":"ping"}"#.to_owned(),
        }
    }
}

/// The frame lengths sound is coded in (idn-voice.md §V.8): the site's (`frame_ms` at the
/// top of `hello` and `settings`) and each channel's (its own mode's, else the site's:
/// `frame_ms` in `hello`'s and `channels`' lists, by id). Packets of either length are
/// decoded by their own; this is the length to code and to send blocks in.
#[derive(Debug, Clone)]
pub struct Frames {
    site: u32,
    each: HashMap<u64, u32>,
}

impl Default for Frames {
    /// 20 ms (the standard mode) until a message says otherwise.
    fn default() -> Frames {
        Frames {
            site: 20,
            each: HashMap::new(),
        }
    }
}

impl Frames {
    /// What a server message says of them.
    pub fn learn(&mut self, m: &ServerMessage) {
        if let ServerMessage::Hello { frame_ms, .. } | ServerMessage::Settings { frame_ms, .. } = m
            && let Some(f) = frame_ms
        {
            self.site = *f;
        }
        if let ServerMessage::Hello { channels, .. } | ServerMessage::Channels { channels } = m
            && let Some(list) = channels
        {
            self.each = list
                .iter()
                .filter_map(|c| Some((c.id, c.frame_ms?)))
                .collect();
        }
    }

    /// Channel `channel`'s frame length (not known or not listed: the site's), ms.
    pub fn of(&self, channel: Option<u64>) -> u32 {
        channel
            .and_then(|c| self.each.get(&c).copied())
            .unwrap_or(self.site)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn read(v: Value) -> ServerMessage {
        ServerMessage::from_json(&v)
    }

    /// The commands, byte for byte.
    #[test]
    fn commands_are_written_as_they_always_were() {
        assert_eq!(
            ClientMessage::TalkOn { channel: 7 }.to_json(),
            r#"{"t":"talk","on":true,"channel":7}"#
        );
        assert_eq!(
            ClientMessage::TalkOff.to_json(),
            r#"{"t":"talk","on":false}"#
        );
        assert_eq!(ClientMessage::Ping.to_json(), r#"{"t":"ping"}"#);
    }

    /// Text that is no message is another message; a field of another type is one not
    /// given, and the rest of the message counts.
    #[test]
    fn what_cannot_be_read_is_not_there() {
        for bad in ["", "{", "7", "null", "[]", "{}", r#"{"t":7}"#] {
            assert_eq!(ServerMessage::parse(bad), ServerMessage::Other, "{bad}");
        }
        assert_eq!(
            ServerMessage::parse(
                r#"{"t":"hello","frame_ms":"10","link":7,"joined":[{"channel":4}],
                    "channels":[{"id":"x","frame_ms":10},{"id":5,"frame_ms":true}]}"#
            ),
            ServerMessage::Hello {
                frame_ms: None,
                jitter: None,
                channels: Some(vec![ChannelEntry {
                    id: 5,
                    frame_ms: None,
                    jitter: None,
                }]),
                joined: Some(4),
            }
        );
        assert_eq!(
            read(json!({"t": "talkers", "channel": 4})),
            ServerMessage::Other
        );
    }

    /// The talkers of this program's channel are taken, another channel's not; a message
    /// of another kind is none.
    #[test]
    fn talkers_of_the_programs_channel() {
        let m = read(json!({"t": "talkers", "channel": 4,
            "talkers": [{"sid": 7, "name": "Alice", "key": "alice"},
                        {"sid": 9, "name": "Bob", "key": ""},
                        {"sid": 11, "name": "Visitor (guest)", "key": null},
                        {"name": "Phone"}]}));
        let who = |sid, name: &str, key: Option<&str>| TalkerEntry {
            sid,
            name: name.to_owned(),
            key: key.map(str::to_owned),
        };
        let all = [
            who(7, "Alice", Some("alice")),
            who(9, "Bob", None),
            who(11, "Visitor (guest)", None),
            who(0, "Phone", None),
        ];
        assert_eq!(m.talkers_in(Some(4)), Some(&all[..]));
        assert_eq!(m.talkers_in(None), Some(&all[..]));
        assert_eq!(m.talkers_in(Some(5)), None);
        assert_eq!(read(json!({"t": "hello"})).talkers_in(Some(4)), None);
        let empty = read(json!({"t": "talkers", "channel": 4, "talkers": []}));
        assert_eq!(empty.talkers_in(Some(4)), Some(&all[..0]));
    }

    /// The frame length is 10 or 20 ms only: the channel's own where its list entry gives
    /// one, else the site's; a talk's `talking` or another message's changes nothing.
    #[test]
    fn frames_per_channel() {
        for (v, want) in [
            (json!(10), Some(10)),
            (json!(20), Some(20)),
            (json!(15), None),
            (Value::Null, None),
        ] {
            assert_eq!(frame_ms(&json!({"frame_ms": v})), want);
        }
        let mut f = Frames::default();
        assert_eq!(f.of(None), 20);
        f.learn(&read(
            json!({"t": "hello", "frame_ms": 20, "joined": [{"channel": 4}],
            "channels": [{"id": 4, "frame_ms": 10}, {"id": 5}]}),
        ));
        assert_eq!((f.of(Some(4)), f.of(Some(5)), f.of(None)), (10, 20, 20));
        f.learn(&read(json!({"t": "talking", "on": true, "frame_ms": 20})));
        assert_eq!(f.of(Some(4)), 10);
        f.learn(&read(json!({"t": "settings", "frame_ms": 10})));
        // (5 listed without a length of its own: the site's.)
        assert_eq!((f.of(Some(4)), f.of(Some(5)), f.of(None)), (10, 10, 10));
        f.learn(&read(
            json!({"t": "channels", "channels": [{"id": 4, "frame_ms": 20}]}),
        ));
        assert_eq!((f.of(Some(4)), f.of(Some(5))), (20, 10));
    }

    /// A jitter maximum not given is the default; no start, no settings.
    #[test]
    fn jitter_settings() {
        assert_eq!(
            read(json!({"t": "link", "link": {"jitter_start_ms": 20}})),
            ServerMessage::Link {
                jitter: Some((20, 2_000))
            }
        );
        assert_eq!(
            read(json!({"t": "link", "link": {"jitter_max_ms": 500}})),
            ServerMessage::Link { jitter: None }
        );
    }

    /// A recording's roll-over doesn't end the talk; other ends and refusals do.
    #[test]
    fn a_roll_over_is_not_an_end() {
        let ends = |v: Value| read(v).ends_talk();
        assert!(!ends(
            json!({"t": "talking", "on": false, "why": reason::talk::NEW_RECORDING, "n": 3})
        ));
        assert!(ends(
            json!({"t": "talking", "on": false, "why": reason::talk::NO_SOUND})
        ));
        assert!(ends(json!({"t": "talking", "on": false})));
        assert!(!ends(json!({"t": "talking", "on": true, "n": 4})));
        assert!(!ends(json!({"t": "talking"})));
        assert!(ends(json!({"t": "busy"})));
        assert!(ends(json!({"t": "taken"})));
        assert!(ends(json!({"t": "error", "what": "talk"})));
        assert!(!ends(json!({"t": "error", "what": "join"})));
        assert!(!ends(json!({"t": "pong"})));
    }
}
