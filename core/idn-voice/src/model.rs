//! What an administrator sets up and users choose: channels (§V.4), their ways in (§V.3),
//! a user's own settings (§V.5) and the voice settings of the site.

use idn_voice_audio::hello as H;
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::BTreeMap;

/// The kind of a channel (§V.4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Kind {
    /// A fed source, listen-only: `source` an IDN source of the site.
    Iem { source: String },
    /// A talk channel: full duplex, or one talker at a time (`half_duplex`), a talk ending
    /// after `limit_s` seconds (0: no limit) in half duplex.
    Walkie {
        #[serde(default)]
        half_duplex: bool,
        #[serde(default = "default_limit")]
        limit_s: u32,
    },
}

fn default_limit() -> u32 {
    60
}

/// A channel's way in (§V.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "access", rename_all = "snake_case")]
pub enum Access {
    /// Anyone with a display name, no account.
    Guest,
    /// Any signed-in site user.
    Open,
    /// Anyone with the password (its hash, `idn_web` form).
    Password { hash: String },
    /// Only these users and roles; `talk` false: listen only.
    Auth { allow: Vec<Allowed> },
}

/// One entry of an Auth channel's list: a user (`user`) or a role (`role`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Allowed {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default = "yes")]
    pub talk: bool,
}

fn yes() -> bool {
    true
}

/// The last channel a feed's `|ch=N` may name: the pair N, N+1 within an IDN source's 64.
pub const MAX_FEED_CHANNEL: u32 = 63;

/// A text message's length at most, in characters (a person's or a program's post).
pub const MAX_MESSAGE_CHARS: usize = 2000;

/// Why `s` can't be an IEM channel's source, if it can't (§V.4): `SOURCE`, an IDN source's
/// name, or `SOURCE|ch=N`, its channels N and N+1 (N from 1 to [`MAX_FEED_CHANNEL`]: a
/// desk's matrix or aux pair); at most 200 characters, no control characters.
pub fn iem_source_error(s: &str) -> Option<String> {
    let s = s.trim();
    let source = match s.rsplit_once("|ch=") {
        Some((source, n)) => {
            match n.trim().parse::<u32>() {
                Ok(n) if (1..=MAX_FEED_CHANNEL).contains(&n) => {}
                _ => {
                    return Some(format!(
                        "source: |ch= takes a channel from 1 to {MAX_FEED_CHANNEL}"
                    ));
                }
            }
            source.trim()
        }
        None => s,
    };
    if source.is_empty() {
        return Some("an IEM channel needs its source".into());
    }
    if s.chars().count() > 200 || s.chars().any(char::is_control) || source.contains('|') {
        return Some("source: an IDN source's name, or SOURCE|ch=N".into());
    }
    None
}

/// A channel (§V.4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Channel {
    /// Its number on the wire (the WebSocket's frames, slots), never reused.
    pub id: u32,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(flatten)]
    pub kind: Kind,
    #[serde(flatten)]
    pub access: Access,
    /// Transmissions recorded (IEM: not by default).
    #[serde(default = "yes")]
    pub record: bool,
    /// A Walkie-Talkie channel talked into from an IDN source while it has sound (the
    /// desk's talkback, §V.10).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub talk_source: Option<String>,
    /// The channel made an IDN source ("HOST (Voice NAME)") for a desk input (§V.10).
    #[serde(default)]
    pub as_source: bool,
    /// Its own store-and-forward window for handsets whose link is down, seconds (0: none
    /// kept); unset: the site's ([`Settings::store_forward_s`], §V.13).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store_forward_s: Option<u32>,
    /// Its own jitter buffer advice for clients, ms; unset: the site's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jitter_start_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jitter_max_ms: Option<u32>,
    /// Its own latency mode (§V.8): its talks' frame length, jitter start and whether
    /// they go as datagrams; unset: the site's ([`Settings::latency`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency: Option<Latency>,
    /// A talkback channel (full-duplex Walkie-Talkie only): its members talk but don't
    /// hear each other; their talk goes to the channel's program listeners (voice-out of
    /// its IDN source, so `as_source` is always on) and to administrators who joined it.
    #[serde(default)]
    pub talkback: bool,
    /// A dispatch line (half-duplex Walkie-Talkie of `auth` access only): what a member
    /// without the dispatch permission (a driver) says is heard by the dispatchers in it
    /// alone; a dispatcher answers one driver, or talks to everyone. Half duplex holds in
    /// each driver's conversation, not in the whole line.
    #[serde(default)]
    pub dispatch_line: bool,
    /// Voice in it: off, nobody talks or listens there and its programs don't run; its
    /// members stay, for its texts.
    #[serde(default = "yes")]
    pub voice: bool,
    /// Text messages in it: off, none is sent or read there; those kept stay kept.
    #[serde(default = "yes")]
    pub messaging: bool,
}

/// What a site switches on and off (the hub asks wherever either starts).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Feature {
    Voice,
    Messaging,
}

impl Feature {
    pub fn as_str(self) -> &'static str {
        match self {
            Feature::Voice => "voice",
            Feature::Messaging => "messaging",
        }
    }
}

/// A role's or a person's switches: each on, off, or left to the level above (`None`: a
/// person's to their roles, a role's to nobody: on).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Switches {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub messaging: Option<bool>,
}

impl Switches {
    pub fn is_empty(&self) -> bool {
        *self == Switches::default()
    }

    pub fn get(&self, what: Feature) -> Option<bool> {
        match what {
            Feature::Voice => self.voice,
            Feature::Messaging => self.messaging,
        }
    }

    /// Those given changed, the others kept.
    pub fn change(&mut self, given: SwitchesGiven) {
        if let Some(v) = given.voice {
            self.voice = v;
        }
        if let Some(m) = given.messaging {
            self.messaging = m;
        }
    }
}

/// A change of someone's switches: `true` or `false` sets one, `null` leaves it to their
/// roles, one left out stays as it is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SwitchesGiven {
    #[serde(default, deserialize_with = "nullable")]
    pub voice: Option<Option<bool>>,
    #[serde(default, deserialize_with = "nullable")]
    pub messaging: Option<Option<bool>>,
}

impl SwitchesGiven {
    pub fn is_empty(&self) -> bool {
        *self == SwitchesGiven::default()
    }
}

/// A switch that was given, `null` included; left out: `None` (by `default`).
fn nullable<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Option<bool>>, D::Error> {
    Option::<bool>::deserialize(d).map(Some)
}

/// What is on for someone, whatever the channel: as `hello` and `features` tell it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Features {
    pub voice: bool,
    pub messaging: bool,
    /// App data ([`crate::data`]): the site's switch alone.
    pub data: bool,
}

/// What the program that runs Voice starts it with ([`crate::Voice::start_options`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartOptions {
    #[serde(default)]
    pub voice: bool,
    /// Left out: as `voice`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub messaging: Option<bool>,
}

impl StartOptions {
    /// Whether messaging is asked for.
    pub fn messaging(&self) -> bool {
        self.messaging.unwrap_or(self.voice)
    }

    /// Whether Voice runs at all with these: one of the two is on.
    pub fn runs(&self) -> bool {
        self.voice || self.messaging()
    }
}

impl Channel {
    /// Whether `what` is on in it.
    pub fn on(&self, what: Feature) -> bool {
        match what {
            Feature::Voice => self.voice,
            Feature::Messaging => self.messaging,
        }
    }

    pub fn is_iem(&self) -> bool {
        matches!(self.kind, Kind::Iem { .. })
    }

    pub fn half_duplex(&self) -> Option<u32> {
        match self.kind {
            Kind::Walkie {
                half_duplex: true,
                limit_s,
            } => Some(limit_s),
            _ => None,
        }
    }

    /// The channel as clients see it (no password hash).
    pub fn public(&self) -> serde_json::Value {
        let mut v = serde_json::to_value(self).unwrap_or_default();
        if let Some(o) = v.as_object_mut() {
            o.remove("hash");
        }
        v
    }
}

/// Who may talk to a user straight away (instant talk, §V.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum InstantFrom {
    #[default]
    Anyone,
    Dispatch,
    Never,
}

/// How sound travels (§V.8), the site's and each channel's: the Opus frame size encoders
/// send, the jitter buffer clients start with, and whether QUIC datagrams carry it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Latency {
    /// 20 ms frames, the site's jitter settings, sound on the reliable stream or WebSocket.
    #[default]
    Standard,
    /// 10 ms frames, the jitter buffer starting at `low_jitter_start_ms`; still reliable.
    Low,
    /// As `low`, and sound as QUIC datagrams on the link where both ends take them (no
    /// resend, no queueing: a gap is a loss).
    Datagram,
}

impl Latency {
    /// The Opus frame length encoders send, ms.
    pub fn frame_ms(self) -> u32 {
        match self {
            Latency::Standard => 20,
            Latency::Low | Latency::Datagram => 10,
        }
    }

    /// As written in settings, channels and `hello`.
    pub fn as_str(self) -> &'static str {
        match self {
            Latency::Standard => "standard",
            Latency::Low => "low",
            Latency::Datagram => "datagram",
        }
    }
}

/// A user's own Voice settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct UserSettings {
    #[serde(default)]
    pub instant_from: InstantFrom,
    /// Their own switches, set by the site's program: kept with their settings, never
    /// told or taken as one of them.
    #[serde(default, skip_serializing_if = "Switches::is_empty")]
    pub switches: Switches,
}

/// The site's Voice settings (administrators; the Site Manager's API key). Every timing and
/// limit of the links and handsets (§V.13) is one, with its default and range
/// ([`Settings::check`]); a field left out of a change keeps its value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settings {
    /// Voice on this site: off, no talk, call, in-ear feed or replay; people stay signed
    /// in and in their channels, and SOS works. Default on.
    #[serde(default = "yes")]
    pub voice_on: bool,
    /// Text messages on this site: off, none is sent or read; those kept stay kept.
    /// Default on.
    #[serde(default = "yes")]
    pub messaging_on: bool,
    /// Voice and messaging by role: `{ROLE: {"voice", "messaging"}}`, each `true`, `false`
    /// or left out. A role without a rule leaves both on; of several with one, a single
    /// "on" is enough; a person's own switch goes before their roles'.
    #[serde(default)]
    pub role_switches: BTreeMap<String, Switches>,
    /// App data between the site's program and people's sessions ([`crate::data`]): works
    /// with voice and messaging both off. Default on.
    #[serde(default = "yes")]
    pub data_on: bool,
    /// An app data payload's size at most, either way, bytes. 1024–32768, default 16384.
    #[serde(default = "d_data_max")]
    pub data_max_bytes: u32,
    /// App data requests a session may send a minute. 10–6000, default 600.
    #[serde(default = "d_data_per_min")]
    pub data_per_min: u32,
    /// The site's program has this long to answer one, seconds. 1–60, default 10.
    #[serde(default = "ten")]
    pub data_timeout_s: u32,
    /// App data longer than this goes over a WebSocket in pieces of this size, sound and
    /// other messages between them, bytes. 1024–16384, default 4096.
    #[serde(default = "d_data_piece")]
    pub data_piece_bytes: u32,
    /// An app data push is kept this long for a client that acknowledges them and hasn't
    /// (asleep, out of reach), and sent again once it is back, seconds. 0: none is kept.
    /// 0–3600, default 60.
    #[serde(default = "d_data_keep")]
    pub data_keep_s: u32,
    /// So many are kept for one app at most; past it the oldest goes. 1–256, default 32.
    #[serde(default = "d_data_keep_count")]
    pub data_keep_count: u32,
    /// And so many bytes of them (one alone may be longer). 32768–8388608, default 524288.
    #[serde(default = "d_data_keep_bytes")]
    pub data_keep_bytes: u32,
    /// What became of a push can be asked for this long, seconds. 10–3600, default 300.
    #[serde(default = "d_data_state")]
    pub data_state_s: u32,
    /// What Voice was started with last ([`Settings::start_with`]). No setting: neither
    /// told nor taken as one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_options: Option<StartOptions>,
    /// Days recordings and messages are kept (0: until deleted).
    #[serde(default = "thirty")]
    pub keep_days: u32,
    /// Users and roles with the dispatch permission (§V.2): priority, all-call.
    #[serde(default)]
    pub dispatch: Vec<Allowed>,
    /// A dispatcher starting a talk doesn't cut another dispatcher off: a half-duplex
    /// channel whose talker has the dispatch permission too is `busy` for them, as it is
    /// for anyone else, and an all-call goes on without it. Default off: the last one to
    /// talk takes the floor.
    #[serde(default)]
    pub dispatch_waits_for_dispatch: bool,
    /// The most channels the site has, and so the most an assignment (a driver's, a
    /// person's) may name. Those there already stay when it is set lower. 1–2000, default
    /// 100.
    #[serde(default = "d_max_channels")]
    pub max_channels: u32,
    /// A handset whose link dropped keeps its session this long for its resume, seconds
    /// (0: none, it ends at once). 0–3600, default 120.
    #[serde(default = "d_resume")]
    pub resume_s: u32,
    /// Sound for a handset whose link is down kept and sent on its resume. Default on.
    #[serde(default = "yes")]
    pub store_forward: bool,
    /// ... for this long at most, seconds (a channel may set its own). 0–300, default 30.
    #[serde(default = "thirty")]
    pub store_forward_s: u32,
    /// Sound kept for a WebSocket client whose link is slow, seconds; older goes first.
    /// 1–60, default 10.
    #[serde(default = "ten")]
    pub ws_queue_s: u32,
    /// An enrolment code works for this long, hours. 1–720, default 24.
    #[serde(default = "d_code_hours")]
    pub code_hours: u32,
    /// An enrolment code's characters (5 bits each). 10–16, default 10.
    #[serde(default = "ten")]
    pub code_length: u32,
    /// Enrolment tries an address (IPv6: its /64) may get wrong a minute. 1–100, default
    /// 5.
    #[serde(default = "d_enrol")]
    pub enrol_per_minute: u32,
    /// ... and the whole site (behind a tunnel every app has the tunnel's address).
    /// 1–10000, default 60.
    #[serde(default = "d_enrol_all")]
    pub enrol_all_per_minute: u32,
    /// Sound queued for every session together (slow links, handsets away, sent sound
    /// kept for a resume), MB; past it each queue's oldest go first, counted. 8–4096,
    /// default 64.
    #[serde(default = "d_budget")]
    pub frame_budget_mb: u32,
    /// Handset credentials, enrolment and provisioning taken over plain HTTP from a
    /// connection that isn't a trusted proxy's (a plant network without
    /// the TLS port). Default off.
    #[serde(default)]
    pub plain_handsets: bool,
    /// SOS presses from one handset (or person) this close together are one alert, seconds. 0–60,
    /// default 5.
    #[serde(default = "d_enrol")]
    pub sos_merge_s: u32,
    /// Times a minute dispatch is told at once of one handset's (or person's) SOS presses:
    /// more are counted in its open alert, or raise one that is told once the minute has
    /// room. None is refused. 1–600, default 10.
    #[serde(default = "ten")]
    pub sos_per_min: u32,
    /// An SOS not yet acknowledged is sent to dispatch again this often, seconds (0:
    /// never). 0–3600, default 30.
    #[serde(default = "thirty")]
    pub sos_realert_s: u32,
    /// After a restart, an SOS nobody acknowledged is open again when its last press is
    /// at most this old, hours (0: none are). 0–720, default 24.
    #[serde(default = "d_sos_restore")]
    pub sos_restore_h: u32,
    /// A talk that brings no sound for this long ends (a talker whose link dropped),
    /// seconds. 1–60, default 3.
    #[serde(default = "d_silence")]
    pub talk_silence_s: u32,
    /// ... before its first packet (a microphone opening). 1–120, default 10.
    #[serde(default = "ten")]
    pub talk_first_s: u32,
    /// The jitter buffer clients are told to start with, ms (a channel may set its own).
    /// 20–5000, default 200.
    #[serde(default = "d_jitter_start")]
    pub jitter_start_ms: u32,
    /// ... and to grow to at most, after stalls. start–20000, default 2000.
    #[serde(default = "d_jitter_max")]
    pub jitter_max_ms: u32,
    /// How sound travels (§V.8): `standard` (default), `low` or `datagram`; the mode of
    /// every channel without its own, and of calls and talks to a person or all-calls.
    #[serde(default)]
    pub latency: Latency,
    /// In the `low` and `datagram` modes, the jitter buffer clients start with at most,
    /// ms (a channel's or the site's start, if smaller, stays). 10–5000, default 20.
    #[serde(default = "d_low_jitter_start")]
    pub low_jitter_start_ms: u32,
    /// A session that sends nothing for this long ends, seconds. 20–600, default 30.
    #[serde(default = "d_idle_timeout")]
    pub idle_timeout_s: u32,
    /// Clients are told to ping this often, seconds; at most half the idle timeout.
    /// 2–300, default 10.
    #[serde(default = "d_ping")]
    pub ping_s: u32,
    /// Voice over IDN's link (§V.14: QUIC, for handsets moving between networks) offered
    /// where the Site Manager runs its listener. Default on.
    #[serde(default = "yes")]
    pub link: bool,
    /// Clients give QUIC this long to connect before they use the WebSocket, ms.
    /// 500–30000, default 3000.
    #[serde(default = "d_link_connect")]
    pub link_connect_ms: u32,
    /// ... and on the WebSocket try QUIC again this often, seconds. 5–3600, default 60.
    #[serde(default = "d_link_retry")]
    pub link_retry_s: u32,
    /// QUIC keep-alive, ms (the idle timeout is `idle_timeout_s`). 1000–60000 and below
    /// the idle timeout, default 5000.
    #[serde(default = "d_link_keepalive")]
    pub link_keepalive_ms: u32,
    /// Guests (a display name, no account) connected at once from one address (behind a
    /// trusted proxy, the client's). 1–1000, default 10.
    #[serde(default = "ten")]
    pub guests_per_address: u32,
    /// ... and on the whole site. 1–10000, default 200.
    #[serde(default = "d_guests_all")]
    pub guests_all: u32,
    /// Guests' talk recorded in a day at most, minutes, from one guest's session (a day: 24
    /// hours from the first; more than 64 kbit/s counts as longer). Past any of the three
    /// guests talk on unrecorded; 0 in one: they never are. 0–1440, default 60.
    #[serde(default = "d_guest_record_session")]
    pub guest_record_session_min: u32,
    /// ... in one channel. 0–100000, default 480.
    #[serde(default = "d_guest_record_channel")]
    pub guest_record_channel_min: u32,
    /// ... and in all. 0–100000, default 1440 (at most 700 MB a day).
    #[serde(default = "d_guest_record_all")]
    pub guest_record_all_min: u32,
    /// A person's credential from the site's program works this long when the program
    /// gives no `ttl_s`, seconds. 60 to `person_ttl_max_s`, default 43200 (12 hours).
    #[serde(default = "d_person_ttl")]
    pub person_ttl_s: u32,
    /// ... and at most this long. 60–2592000, default 86400 (24 hours).
    #[serde(default = "d_person_ttl_max")]
    pub person_ttl_max_s: u32,
    /// WebSocket connections waiting to sign in by their first message (`?auth=first`)
    /// at once on the whole site. 1–10000, default 64.
    #[serde(default = "d_auth_waiting")]
    pub auth_waiting: u32,
    /// ... and from one address (IPv6: its /64; behind a trusted proxy, the client's).
    /// 1–1000, default 8.
    #[serde(default = "d_auth_waiting_per_address")]
    pub auth_waiting_per_address: u32,
    /// Each recording's waveform (`peaks`): pairs a second, a long recording's fewer so
    /// its waveform stays small. 1–200, default 50.
    #[serde(default = "d_peaks_per_s")]
    pub peaks_per_s: u32,
    /// Days the log of who listened to which recording is kept (0: until deleted).
    /// 0–3650, default 365.
    #[serde(default = "d_listened_keep_days")]
    pub listened_keep_days: u32,
    /// An export's recordings brought to this loudness each (`level_match`), LUFS.
    /// −40 to −10, default −20.
    #[serde(default = "d_export_target_db")]
    pub export_target_db: i32,
    /// ... by this much at most either way, dB. 0–24, default 12.
    #[serde(default = "d_export_range_db")]
    pub export_range_db: i32,
    /// An export's peaks held under this, dBFS (a limiter). −12 to 0, default −1.
    #[serde(default = "d_export_ceiling_db")]
    pub export_ceiling_db: i32,
    /// The language a transcript is made in when the request names none: whisper's code
    /// (`en`, `es`, …) or `auto` (whisper's own guess). Default `en`.
    #[serde(default = "d_transcript_language")]
    pub transcript_language: String,
    /// The model a transcript is made with when the request names none (one the host
    /// installed: `base.en`, `small`…); empty: the host's choice. Default empty.
    #[serde(default)]
    pub transcript_model: String,
    /// Transcript jobs waiting or under way at most, the site's; past it a request is
    /// refused (429). 1–10000, default 200.
    #[serde(default = "d_transcript_queue")]
    pub transcript_queue: u32,
    /// Transcript jobs handed to the host's transcriber at once (the rest wait in Voice's
    /// own queue): 1–8, default 1. The host's transcriber may run fewer at once still.
    #[serde(default = "d_transcript_jobs")]
    pub transcript_jobs: u32,
    /// Recordings one request for a range's transcripts may queue at most. 1–1000,
    /// default 100.
    #[serde(default = "d_transcript_bulk_max")]
    pub transcript_bulk_max: u32,
}

fn thirty() -> u32 {
    30
}
fn ten() -> u32 {
    10
}
fn d_data_max() -> u32 {
    H::DATA_MAX_BYTES.default
}
fn d_data_per_min() -> u32 {
    600
}
fn d_data_piece() -> u32 {
    H::DATA_PIECE_BYTES.default
}
fn d_data_keep() -> u32 {
    60
}
fn d_data_keep_count() -> u32 {
    32
}
fn d_data_keep_bytes() -> u32 {
    512 << 10
}
fn d_data_state() -> u32 {
    300
}
fn d_max_channels() -> u32 {
    100
}
fn d_resume() -> u32 {
    120
}
fn d_code_hours() -> u32 {
    24
}
fn d_enrol() -> u32 {
    5
}
fn d_sos_restore() -> u32 {
    24
}
fn d_enrol_all() -> u32 {
    60
}
fn d_budget() -> u32 {
    64
}
fn d_silence() -> u32 {
    3
}
fn d_jitter_start() -> u32 {
    H::JITTER_START_MS.default
}
fn d_jitter_max() -> u32 {
    H::JITTER_MAX_MS.default
}
fn d_low_jitter_start() -> u32 {
    20
}
fn d_link_connect() -> u32 {
    H::LINK_CONNECT_MS.default
}
fn d_link_retry() -> u32 {
    H::LINK_RETRY_S.default
}
fn d_link_keepalive() -> u32 {
    H::LINK_KEEPALIVE_MS.default
}
fn d_idle_timeout() -> u32 {
    H::IDLE_TIMEOUT_S.default
}
fn d_ping() -> u32 {
    H::PING_S.default
}
fn d_guests_all() -> u32 {
    200
}
fn d_guest_record_session() -> u32 {
    60
}
fn d_guest_record_channel() -> u32 {
    480
}
fn d_guest_record_all() -> u32 {
    1440
}
fn d_person_ttl() -> u32 {
    12 * 3600
}
fn d_person_ttl_max() -> u32 {
    24 * 3600
}
fn d_auth_waiting() -> u32 {
    64
}
fn d_auth_waiting_per_address() -> u32 {
    8
}
fn d_peaks_per_s() -> u32 {
    50
}
fn d_listened_keep_days() -> u32 {
    365
}
fn d_export_target_db() -> i32 {
    -20
}
fn d_export_range_db() -> i32 {
    12
}
fn d_export_ceiling_db() -> i32 {
    -1
}
fn d_transcript_language() -> String {
    "en".to_owned()
}
fn d_transcript_queue() -> u32 {
    200
}
fn d_transcript_jobs() -> u32 {
    1
}
fn d_transcript_bulk_max() -> u32 {
    100
}

/// Whether `l` has the form of a transcript's language: `auto`, or whisper's code (two or
/// three lower-case letters; `haw` and `yue` have three). Whether whisper knows it is the
/// transcriber's to say.
pub fn transcript_language_form(l: &str) -> bool {
    l == "auto" || ((2..=3).contains(&l.len()) && l.bytes().all(|b| b.is_ascii_lowercase()))
}

/// Whether `m` has the form of a model's name (`base.en`, `large-v3-turbo`): lower-case
/// letters, digits, `.` and `-`, 40 at most.
pub fn model_name_form(m: &str) -> bool {
    !m.is_empty()
        && m.len() <= 40
        && m.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-')
}

impl Default for Settings {
    fn default() -> Self {
        // (Each default once, where serde has it.)
        serde_json::from_value(serde_json::json!({})).expect("defaults")
    }
}

impl Settings {
    /// Each value within its range.
    pub fn check(&self) -> Result<(), String> {
        let within = |name: &str, v: u32, lo: u32, hi: u32| {
            if (lo..=hi).contains(&v) {
                Ok(())
            } else {
                Err(format!("{name}: {lo} to {hi}"))
            }
        };
        if !self.role_switches.keys().all(|r| valid_name(r)) {
            return Err("role_switches: a role's name: 1 to 64 characters".to_owned());
        }
        let range = |h: H::Setting, v: u32| within(h.name, v, h.min, h.max);
        range(H::DATA_MAX_BYTES, self.data_max_bytes)?;
        within("data_per_min", self.data_per_min, 10, 6000)?;
        within("data_timeout_s", self.data_timeout_s, 1, 60)?;
        range(H::DATA_PIECE_BYTES, self.data_piece_bytes)?;
        within("data_keep_s", self.data_keep_s, 0, 3600)?;
        within("data_keep_count", self.data_keep_count, 1, 256)?;
        within("data_keep_bytes", self.data_keep_bytes, 32 << 10, 8 << 20)?;
        within("data_state_s", self.data_state_s, 10, 3600)?;
        within("max_channels", self.max_channels, 1, 2000)?;
        within("resume_s", self.resume_s, 0, 3600)?;
        within("store_forward_s", self.store_forward_s, 0, 300)?;
        within("ws_queue_s", self.ws_queue_s, 1, 60)?;
        within("code_hours", self.code_hours, 1, 720)?;
        within("code_length", self.code_length, 10, 16)?;
        within("enrol_per_minute", self.enrol_per_minute, 1, 100)?;
        within("enrol_all_per_minute", self.enrol_all_per_minute, 1, 10_000)?;
        within("frame_budget_mb", self.frame_budget_mb, 8, 4096)?;
        within("sos_merge_s", self.sos_merge_s, 0, 60)?;
        within("sos_per_min", self.sos_per_min, 1, 600)?;
        within("sos_realert_s", self.sos_realert_s, 0, 3600)?;
        within("sos_restore_h", self.sos_restore_h, 0, 720)?;
        within("talk_silence_s", self.talk_silence_s, 1, 60)?;
        within("talk_first_s", self.talk_first_s, 1, 120)?;
        range(H::JITTER_START_MS, self.jitter_start_ms)?;
        within(
            H::JITTER_MAX_MS.name,
            self.jitter_max_ms,
            self.jitter_start_ms.max(H::JITTER_MAX_MS.min),
            H::JITTER_MAX_MS.max,
        )?;
        within("low_jitter_start_ms", self.low_jitter_start_ms, 10, 5000)?;
        range(H::IDLE_TIMEOUT_S, self.idle_timeout_s)?;
        within(
            H::PING_S.name,
            self.ping_s,
            H::PING_S.min,
            (self.idle_timeout_s / 2).min(H::PING_S.max),
        )?;
        range(H::LINK_CONNECT_MS, self.link_connect_ms)?;
        range(H::LINK_RETRY_S, self.link_retry_s)?;
        within(
            H::LINK_KEEPALIVE_MS.name,
            self.link_keepalive_ms,
            H::LINK_KEEPALIVE_MS.min,
            (self.idle_timeout_s * 1000 - 1).min(H::LINK_KEEPALIVE_MS.max),
        )?;
        within("guests_per_address", self.guests_per_address, 1, 1000)?;
        within("guests_all", self.guests_all, 1, 10_000)?;
        within(
            "guest_record_session_min",
            self.guest_record_session_min,
            0,
            1440,
        )?;
        within(
            "guest_record_channel_min",
            self.guest_record_channel_min,
            0,
            100_000,
        )?;
        within(
            "guest_record_all_min",
            self.guest_record_all_min,
            0,
            100_000,
        )?;
        within("person_ttl_max_s", self.person_ttl_max_s, 60, 30 * 86_400)?;
        within("person_ttl_s", self.person_ttl_s, 60, self.person_ttl_max_s)?;
        within("auth_waiting", self.auth_waiting, 1, 10_000)?;
        within(
            "auth_waiting_per_address",
            self.auth_waiting_per_address,
            1,
            1000,
        )?;
        within("peaks_per_s", self.peaks_per_s, 1, 200)?;
        within("listened_keep_days", self.listened_keep_days, 0, 3650)?;
        let db = |name: &str, v: i32, lo: i32, hi: i32| {
            if (lo..=hi).contains(&v) {
                Ok(())
            } else {
                Err(format!("{name}: {lo} to {hi}"))
            }
        };
        db("export_target_db", self.export_target_db, -40, -10)?;
        db("export_range_db", self.export_range_db, 0, 24)?;
        db("export_ceiling_db", self.export_ceiling_db, -12, 0)?;
        if !transcript_language_form(&self.transcript_language) {
            return Err("transcript_language: auto, or a language's code (en, es, …)".to_owned());
        }
        if !self.transcript_model.is_empty() && !model_name_form(&self.transcript_model) {
            return Err(
                "transcript_model: empty (the host's choice) or a model's name (base.en, small, …)"
                    .to_owned(),
            );
        }
        within("transcript_queue", self.transcript_queue, 1, 10_000)?;
        within("transcript_jobs", self.transcript_jobs, 1, 8)?;
        within("transcript_bulk_max", self.transcript_bulk_max, 1, 1000)?;
        Ok(())
    }

    /// Whether `what` is on for the site.
    pub fn on(&self, what: Feature) -> bool {
        match what {
            Feature::Voice => self.voice_on,
            Feature::Messaging => self.messaging_on,
        }
    }

    /// The settings as they are told: without what Voice was started with.
    pub fn public(&self) -> serde_json::Value {
        let mut v = serde_json::json!(self);
        if let Some(o) = v.as_object_mut() {
            o.remove("start_options");
        }
        v
    }

    /// Voice starts with `given`: each option that differs from the last start's sets its
    /// switch, at the first start both do; one given again changes nothing, so a switch
    /// changed while Voice ran stays as it is over a restart. An option is compared by what
    /// it comes to: messaging left out and messaging given as voice is are the same.
    /// Whether anything changed.
    pub fn start_with(&mut self, given: StartOptions) -> bool {
        let last = self.start_options.replace(given);
        if last.is_none_or(|l| l.voice != given.voice) {
            self.voice_on = given.voice;
        }
        if last.is_none_or(|l| l.messaging() != given.messaging()) {
            self.messaging_on = given.messaging();
        }
        last != Some(given)
    }

    /// A channel's latency mode: its own, else the site's.
    pub fn latency_of(&self, c: &Channel) -> Latency {
        c.latency.unwrap_or(self.latency)
    }

    /// The jitter buffer clients are told to start with for sound in mode `latency` whose
    /// own start is `own` (a channel's; unset: the site's): in the `low` and `datagram`
    /// modes, no more than `low_jitter_start_ms`.
    pub fn jitter_start(&self, own: Option<u32>, latency: Latency) -> u32 {
        let start = own.unwrap_or(self.jitter_start_ms);
        match latency {
            Latency::Standard => start,
            Latency::Low | Latency::Datagram => start.min(self.low_jitter_start_ms),
        }
    }

    /// The jitter buffer's maximum clients are told for sound whose own maximum is `own`
    /// (a channel's; unset: the site's) and whose start is `start`: never below the
    /// start (a channel's own value against the site's other one wasn't checked; bug
    /// run 2026-12).
    pub fn jitter_max(&self, own: Option<u32>, start: u32) -> u32 {
        own.unwrap_or(self.jitter_max_ms).max(start)
    }

    /// What clients are told in `hello` to keep their link and play sound with, and how
    /// much app data they may send.
    pub fn link(&self) -> serde_json::Value {
        serde_json::json!({
            (H::PING_S.name): self.ping_s,
            (H::IDLE_TIMEOUT_S.name): self.idle_timeout_s,
            "resume_s": self.resume_s,
            (H::JITTER_START_MS.name): self.jitter_start(None, self.latency),
            (H::JITTER_MAX_MS.name): self.jitter_max_ms,
            (H::LINK_CONNECT_MS.name): self.link_connect_ms,
            (H::LINK_RETRY_S.name): self.link_retry_s,
            (H::LINK_KEEPALIVE_MS.name): self.link_keepalive_ms,
            "data_max_bytes": self.data_max_bytes,
            "data_piece_bytes": self.data_piece_bytes,
        })
    }
}

impl Channel {
    /// Its own overrides checked: store-and-forward 0–300 s, jitter 20–5000 ms to start
    /// and at most 20000 ms, the start not above the maximum; talkback only on a
    /// full-duplex Walkie-Talkie channel made an IDN source, with no talk source; a dispatch
    /// line only on a half-duplex Walkie-Talkie channel of `auth` access, not a talkback
    /// one, with no talk source.
    pub fn check_overrides(&self) -> Result<(), String> {
        if self.dispatch_line {
            if self.talkback {
                return Err("dispatch_line: not together with talkback".into());
            }
            if self.half_duplex().is_none() {
                return Err("dispatch_line: a half-duplex Walkie-Talkie channel only".into());
            }
            // (A guest has no key: no conversation would be theirs.)
            if !matches!(self.access, Access::Auth { .. }) {
                return Err("dispatch_line: access auth only".into());
            }
            // (A source is no driver and no dispatcher.)
            if self.talk_source.is_some() {
                return Err("dispatch_line: a dispatch line takes no talk_source".into());
            }
        }
        if self.talkback {
            if !matches!(
                self.kind,
                Kind::Walkie {
                    half_duplex: false,
                    ..
                }
            ) {
                return Err("talkback: a full-duplex Walkie-Talkie channel only".into());
            }
            if !self.as_source {
                return Err("talkback: the channel must be an IDN source (as_source)".into());
            }
            // (Its sound goes to the desk: a source talking into it would come back to
            // the desk late, as an echo.)
            if self.talk_source.is_some() {
                return Err("talkback: a talkback channel takes no talk_source".into());
            }
        }
        if self.store_forward_s.is_some_and(|v| v > 300) {
            return Err("store_forward_s: 0 to 300".into());
        }
        if self
            .jitter_start_ms
            .is_some_and(|v| !(20..=5000).contains(&v))
        {
            return Err("jitter_start_ms: 20 to 5000".into());
        }
        if self
            .jitter_max_ms
            .is_some_and(|v| !(20..=20_000).contains(&v))
        {
            return Err("jitter_max_ms: 20 to 20000".into());
        }
        if let (Some(a), Some(b)) = (self.jitter_start_ms, self.jitter_max_ms)
            && a > b
        {
            return Err("jitter_start_ms above jitter_max_ms".into());
        }
        Ok(())
    }
}

/// A handset (§V.13): a radio or phone app with a credential of its own, enrolled once.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Handset {
    pub id: String,
    /// Shown ("Truck 12"); unique on the site.
    pub name: String,
    /// What the app said it runs on at enrolment (model, OS).
    #[serde(default)]
    pub device: String,
    pub created_ms: i64,
    /// When it last enrolled or was given a credential (0: not yet).
    #[serde(default)]
    pub enrolled_ms: i64,
    #[serde(default)]
    pub last_seen_ms: i64,
    #[serde(default)]
    pub revoked: bool,
    /// Its credential's SHA-256 (hex); empty until enrolled. The credential itself is kept
    /// by the handset alone.
    #[serde(default)]
    pub secret_sha256: String,
    /// A pending enrolment code's SHA-256 (hex) and when it expires (0: none).
    #[serde(default)]
    pub code_sha256: String,
    #[serde(default)]
    pub code_until_ms: i64,
    /// The driver the site's program (its dispatch system) assigned it.
    #[serde(default)]
    pub driver: Option<Driver>,
    /// Channels where its talk is switched off (by an administrator or the site's
    /// program): it stays in them, listening.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub talk_off: Vec<u32>,
    /// When it expires (Unix ms); `None`: never. Then it is revoked or removed, as
    /// `at_expiry` says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_ms: Option<i64>,
    /// What its expiry does.
    #[serde(default)]
    pub at_expiry: AtExpiry,
}

/// What a handset's expiry does (§V.13.1).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AtExpiry {
    /// Revoked, as by an administrator: its sessions end; it may be reinstated.
    #[default]
    Revoke,
    /// Removed, as by an administrator.
    Delete,
}

impl AtExpiry {
    /// `revoke` or `delete`.
    pub fn parse(s: &str) -> Option<AtExpiry> {
        match s {
            "revoke" => Some(AtExpiry::Revoke),
            "delete" => Some(AtExpiry::Delete),
            _ => None,
        }
    }
}

impl Handset {
    /// As administrators see it (no hashes).
    pub fn public(&self, now_ms: i64) -> serde_json::Value {
        serde_json::json!({
            "id": self.id,
            "name": self.name,
            "device": self.device,
            "created_ms": self.created_ms,
            "enrolled_ms": self.enrolled_ms,
            "last_seen_ms": self.last_seen_ms,
            "revoked": self.revoked,
            "enrolled": !self.secret_sha256.is_empty(),
            "code_expires_ms": (!self.code_sha256.is_empty() && self.code_until_ms > now_ms)
                .then_some(self.code_until_ms),
            "driver": self.driver,
            "talk_off": self.talk_off,
            "expires_ms": self.expires_ms,
            "at_expiry": self.at_expiry,
        })
    }
}

/// A driver as the site's program gives one (§V.13): not a site account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Driver {
    /// The program's own id for them.
    pub id: String,
    pub name: String,
    /// Matched against Auth lists and the dispatch list as a user's roles are.
    #[serde(default)]
    pub roles: Vec<String>,
    /// Voice channels (by name) they are put in, past their Password or Auth gates; each
    /// to talk in, or to listen in only.
    #[serde(default)]
    pub channels: Vec<ChannelGrant>,
    /// The channel (by name) their client talks into by default: shown to the client,
    /// nothing enforced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub talk_default: Option<String>,
    /// Who may talk to them directly, and whom they may talk to and call.
    #[serde(default, skip_serializing_if = "DirectRules::is_empty")]
    pub direct: DirectRules,
    /// Their own switches, given with the assignment ([`SwitchesGiven`]): taken out of it
    /// and kept with their settings, so they hold beyond it.
    #[serde(default, deserialize_with = "nullable", skip_serializing)]
    pub voice: Option<Option<bool>>,
    #[serde(default, deserialize_with = "nullable", skip_serializing)]
    pub messaging: Option<Option<bool>>,
    /// When assigned.
    #[serde(default)]
    pub since_ms: i64,
}

impl Driver {
    /// Checked as given: an id, a name, at most 32 roles and `max_channels` channels (the
    /// site's [`Settings::max_channels`]).
    pub fn check(&self, max_channels: u32) -> Result<(), String> {
        self.check_as("driver", max_channels)
    }

    /// [`Driver::check`], its errors naming `what` (a driver, a person).
    pub fn check_as(&self, what: &str, max_channels: u32) -> Result<(), String> {
        let id = self.id.trim();
        if id.is_empty() || id.chars().count() > 128 || id.chars().any(char::is_control) {
            return Err(format!("{what} id: 1 to 128 characters"));
        }
        if !valid_name(&self.name) {
            return Err(format!("{what} name: 1 to 64 characters"));
        }
        if self.roles.len() > 32 || !self.roles.iter().all(|r| valid_name(r)) {
            return Err(format!("{what} roles: at most 32, each 1 to 64 characters"));
        }
        if self.channels.len() > max_channels as usize
            || !self.channels.iter().all(|c| valid_name(&c.name))
        {
            return Err(format!("{what} channels: at most {max_channels} names"));
        }
        if self.talk_default.as_deref().is_some_and(|c| !valid_name(c)) {
            return Err(format!("{what} talk_default: a channel's name"));
        }
        Ok(())
    }

    /// The switches given with it, taken out.
    pub fn take_switches(&mut self) -> SwitchesGiven {
        SwitchesGiven {
            voice: self.voice.take(),
            messaging: self.messaging.take(),
        }
    }

    /// Trimmed, its channels named once each (the first of a name, any case), and
    /// assigned now.
    pub fn tidy(&mut self, now_ms: i64) {
        self.id = self.id.trim().to_owned();
        self.name = self.name.trim().to_owned();
        self.roles = self.roles.iter().map(|r| r.trim().to_owned()).collect();
        let mut seen = std::collections::BTreeSet::new();
        self.channels = std::mem::take(&mut self.channels)
            .into_iter()
            .map(|c| ChannelGrant {
                name: c.name.trim().to_owned(),
                talk: c.talk,
            })
            .filter(|c| seen.insert(c.name.to_lowercase()))
            .collect();
        self.talk_default = self.talk_default.take().map(|c| c.trim().to_owned());
        self.since_ms = now_ms;
    }
}

/// A channel an assignment (a driver's, a person's) puts someone in: by name, to talk in
/// (written as the name alone) or to listen in only (`{"name", "talk": false}`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelGrant {
    pub name: String,
    pub talk: bool,
}

impl Serialize for ChannelGrant {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        if self.talk {
            s.serialize_str(&self.name)
        } else {
            serde_json::json!({"name": self.name, "talk": false}).serialize(s)
        }
    }
}

impl<'de> Deserialize<'de> for ChannelGrant {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Given {
            Name(String),
            Full {
                name: String,
                #[serde(default = "yes")]
                talk: bool,
            },
        }
        Ok(match Given::deserialize(d)? {
            Given::Name(name) => ChannelGrant { name, talk: true },
            Given::Full { name, talk } => ChannelGrant { name, talk },
        })
    }
}

/// Whom someone may reach directly (instant talk, calls): anyone, only people with the
/// dispatch permission, or nobody.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reach {
    Anyone,
    Dispatch,
    Nobody,
}

/// Direct-talk rules the site's program sets with an assignment (a driver's, a person's);
/// each left out keeps what the person, or the site, has without it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DirectRules {
    /// Who may talk to them straight away: fixed (their own `settings` can't change it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instant_from: Option<InstantFrom>,
    /// Whom they may talk to straight away.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub talk_to: Option<Reach>,
    /// Whom they may call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_to: Option<Reach>,
}

impl DirectRules {
    pub fn is_empty(&self) -> bool {
        *self == DirectRules::default()
    }
}

/// A person the site's program signs in with a credential of its own (§V.13): not a site
/// account, not a handset (a dispatcher in a browser, a driver on a shared tablet).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Person {
    /// Who they are, as given: the program's id, the name shown, roles, channels, the
    /// default talk channel and the direct-talk rules.
    #[serde(flatten)]
    pub assigned: Driver,
    /// The dispatch permission, given by the program (the site's `dispatch` list applies
    /// too).
    #[serde(default)]
    pub dispatch: bool,
    /// What finds the record from its credential (`idnp1.<this>.<secret>`): never the
    /// program's id, which may be any text.
    pub cred_id: String,
    /// The credential's SHA-256 (hex). The credential itself is the program's alone.
    pub secret_sha256: String,
    /// When the credential stops working (Unix ms).
    pub expires_ms: i64,
}

impl Person {
    /// As the program sees it (no hashes).
    pub fn public(&self) -> serde_json::Value {
        let a = &self.assigned;
        serde_json::json!({
            "id": a.id,
            "name": a.name,
            "key": format!("person:{}", a.id),
            "roles": a.roles,
            "channels": a.channels,
            "dispatch": self.dispatch,
            "talk_default": a.talk_default,
            "direct": a.direct,
            "since_ms": a.since_ms,
            "expires_ms": self.expires_ms,
        })
    }
}

/// A certificate's SHA-256 as `AA:BB:…` (64 hex digits, colons or not, either case);
/// `None` if it isn't one.
pub fn cert_fingerprint_text(s: &str) -> Option<String> {
    // (Any white space between the digits, more than idn-pin's own reading passes over.)
    let s: String = s.split_whitespace().collect();
    idn_pin::CertFingerprint::parse(&s).map(|f| f.to_string())
}

/// Whether a valid name (a channel's, a guest's, a handset's, a person's, a role's): 1–64
/// characters, no control characters and none [`unseen`].
pub fn valid_name(n: &str) -> bool {
    let n = n.trim();
    !n.is_empty() && n.chars().count() <= 64 && !n.chars().any(|c| c.is_control() || unseen(c))
}

/// Whether `c` turns the text's direction or shows nothing: with one, two names look the
/// same in a list, or a name reads as another. (The two joiners some languages and emoji
/// need, U+200C and U+200D, are no such.)
pub fn unseen(c: char) -> bool {
    matches!(c, '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}'
        | '\u{2066}'..='\u{2069}' | '\u{200B}' | '\u{2060}' | '\u{FEFF}')
}

/// The characters a channel name may not have besides control characters: a name is a
/// level of an MQTT topic (`idn/site/voice/messages/NAME`, §V.10), where `/` starts
/// another level, `+` and `#` are wildcards and NUL is refused.
const NOT_IN_CHANNEL_NAMES: [char; 4] = ['/', '+', '#', '\0'];

/// Why `n` can't be a channel's name, if it can't: [`valid_name`], and none of `/`, `+`,
/// `#` (they went into MQTT topics as they were; wide run 2026-12-03).
pub fn channel_name_error(n: &str) -> Option<&'static str> {
    if !valid_name(n) {
        return Some("a name: 1 to 64 characters, no control or invisible characters");
    }
    if n.contains(NOT_IN_CHANNEL_NAMES) {
        return Some("a channel's name can't have /, + or #");
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channels_round_trip_and_hide_their_password() {
        let c = Channel {
            id: 3,
            name: "Stage".into(),
            description: String::new(),
            kind: Kind::Walkie {
                half_duplex: true,
                limit_s: 30,
            },
            access: Access::Password {
                hash: "secret-hash".into(),
            },
            record: true,
            talk_source: None,
            as_source: false,
            store_forward_s: Some(0),
            jitter_start_ms: None,
            jitter_max_ms: None,
            latency: Some(Latency::Low),
            talkback: false,
            dispatch_line: false,
            voice: true,
            messaging: false,
        };
        let j = serde_json::to_string(&c).unwrap();
        let back: Channel = serde_json::from_str(&j).unwrap();
        assert_eq!(back, c);
        assert!(!c.public().to_string().contains("secret-hash"));
        assert_eq!(c.half_duplex(), Some(30));
        let iem: Channel = serde_json::from_value(serde_json::json!({
            "id": 4, "name": "Band", "kind": "iem", "source": "PC (Aux 1)", "access": "open"
        }))
        .unwrap();
        assert!(iem.is_iem() && iem.record);
        assert_eq!(iem.store_forward_s, None);
        assert!(!iem.talkback && !iem.dispatch_line);
        assert!(iem.voice && iem.messaging);
    }

    /// A start's options count where they differ from the last start's: the four ways to
    /// give them first, then a switch changed live kept until its option changes.
    #[test]
    fn a_start_option_given_again_leaves_the_switch_alone() {
        let first = |voice, messaging| {
            let mut s = Settings::default();
            assert!(s.start_with(StartOptions { voice, messaging }));
            (s.voice_on, s.messaging_on)
        };
        assert_eq!(first(true, None), (true, true));
        assert_eq!(first(false, Some(true)), (false, true));
        assert_eq!(first(true, Some(false)), (true, false));
        assert_eq!(first(true, Some(true)), (true, true));
        let runs = |voice, messaging| StartOptions { voice, messaging }.runs();
        assert!(!runs(false, None) && !runs(false, Some(false)));
        assert!(runs(true, Some(false)) && runs(false, Some(true)));

        let both = StartOptions {
            voice: true,
            messaging: None,
        };
        let mut s = Settings::default();
        s.start_with(both);
        s.voice_on = false;
        let kept = serde_json::to_string(&s).unwrap();
        let mut s: Settings = serde_json::from_str(&kept).unwrap();
        assert!(!s.start_with(both), "the same again");
        assert!(!s.voice_on && s.messaging_on);
        // Only the option that changed sets its switch.
        assert!(s.start_with(StartOptions {
            voice: true,
            messaging: Some(false),
        }));
        assert!(!s.voice_on && !s.messaging_on);
        assert!(s.public().get("start_options").is_none());
    }

    /// A change of switches: given, `null`, left out, and a misspelt one refused. Those in
    /// an assignment are read there and never written with it.
    #[test]
    fn switches_are_set_cleared_or_kept() {
        let given = |v| serde_json::from_value::<SwitchesGiven>(v);
        let mut s = Switches::default();
        s.change(given(serde_json::json!({"voice": false, "messaging": true})).unwrap());
        assert_eq!((s.voice, s.messaging), (Some(false), Some(true)));
        s.change(given(serde_json::json!({"voice": null})).unwrap());
        assert_eq!((s.voice, s.messaging), (None, Some(true)));
        assert!(given(serde_json::json!({"voise": true})).is_err());
        let mut d: Driver = serde_json::from_value(serde_json::json!({
            "id": "1", "name": "Kim", "voice": null, "messaging": false
        }))
        .unwrap();
        let text = serde_json::to_string(&d).unwrap();
        assert!(!text.contains("messaging"), "{text}");
        let g = d.take_switches();
        assert_eq!((g.voice, g.messaging), (Some(None), Some(Some(false))));
        assert!(d.take_switches().is_empty());
    }

    /// An IEM channel's source: a source's name, or `SOURCE|ch=N` (its channels N, N+1).
    #[test]
    fn iem_sources_may_name_their_channels() {
        assert_eq!(iem_source_error("PC (Aux 1)"), None);
        assert_eq!(iem_source_error("DESK (Matrix)|ch=37"), None);
        assert_eq!(iem_source_error("DESK (Matrix) |ch= 1"), None);
        for bad in [
            "",
            "  ",
            "|ch=3",
            "DESK (Matrix)|ch=0",
            "DESK (Matrix)|ch=64",
            "DESK (Matrix)|ch=x",
            "A|B",
            "DESK\n(Matrix)",
        ] {
            assert!(iem_source_error(bad).is_some(), "{bad:?}");
        }
    }

    /// Talkback only on a full-duplex Walkie-Talkie channel that is an IDN source.
    #[test]
    fn talkback_channels_are_full_duplex_sources() {
        let mut c: Channel = serde_json::from_value(serde_json::json!({
            "id": 5, "name": "Phones", "kind": "walkie", "access": "open",
            "talkback": true, "as_source": true
        }))
        .unwrap();
        assert!(c.talkback && c.check_overrides().is_ok());
        c.as_source = false;
        assert!(c.check_overrides().is_err());
        c.as_source = true;
        c.kind = Kind::Walkie {
            half_duplex: true,
            limit_s: 60,
        };
        assert!(c.check_overrides().is_err());
        c.kind = Kind::Iem {
            source: "PC (Aux 1)".into(),
        };
        assert!(c.check_overrides().is_err());
    }

    /// A dispatch line only on a half-duplex Walkie-Talkie channel of `auth` access, with
    /// no talkback and no talk source.
    #[test]
    fn dispatch_lines_are_half_duplex_and_signed_in() {
        let line: Channel = serde_json::from_value(serde_json::json!({
            "id": 6, "name": "Dispatch", "kind": "walkie", "half_duplex": true, "limit_s": 60,
            "access": "auth", "allow": [], "dispatch_line": true
        }))
        .unwrap();
        assert!(line.dispatch_line && line.check_overrides().is_ok());
        let refused = |change: fn(&mut Channel)| {
            let mut c = line.clone();
            change(&mut c);
            c.check_overrides().is_err()
        };
        assert!(refused(|c| {
            c.kind = Kind::Walkie {
                half_duplex: false,
                limit_s: 60,
            }
        }));
        assert!(refused(|c| {
            c.kind = Kind::Iem {
                source: "PC (Aux 1)".into(),
            }
        }));
        assert!(refused(|c| c.access = Access::Open));
        assert!(refused(|c| c.access = Access::Guest));
        assert!(refused(|c| c.access = Access::Password { hash: "h".into() }));
        assert!(refused(|c| c.talk_source = Some("PC (Mic)".into())));
        assert!(refused(|c| {
            c.talkback = true;
            c.as_source = true;
        }));
    }

    /// The latency modes: frame sizes and the jitter start clients are told.
    #[test]
    fn latency_modes_set_frames_and_jitter() {
        let mut s = Settings::default();
        assert_eq!(s.latency, Latency::Standard);
        assert_eq!(s.low_jitter_start_ms, 20);
        assert_eq!(s.latency.frame_ms(), 20);
        assert_eq!(s.jitter_start(None, s.latency), 200);
        assert_eq!(s.jitter_start(Some(60), s.latency), 60);
        // A channel's own mode: its start capped, the site's left as it is.
        assert_eq!(s.jitter_start(Some(60), Latency::Datagram), 20);
        assert_eq!(s.link()["jitter_start_ms"], 200);
        s.latency = Latency::Low;
        assert_eq!(s.latency.frame_ms(), 10);
        assert_eq!(s.jitter_start(None, s.latency), 20);
        assert_eq!(s.jitter_start(Some(15), s.latency), 15);
        assert_eq!(s.jitter_start(None, Latency::Standard), 200);
        assert_eq!(s.link()["jitter_start_ms"], 20);
        // A channel without its own mode has the site's; with one, its own.
        let mut c: Channel = serde_json::from_value(serde_json::json!({
            "id": 1, "name": "Stage", "kind": "walkie", "access": "open"
        }))
        .unwrap();
        assert_eq!((c.latency, s.latency_of(&c)), (None, Latency::Low));
        assert!(c.public().get("latency").is_none());
        c.latency = Some(Latency::Standard);
        assert_eq!(s.latency_of(&c), Latency::Standard);
        assert_eq!(c.public()["latency"], "standard");
        let d: Settings = serde_json::from_str(r#"{"latency": "datagram"}"#).unwrap();
        assert_eq!(d.latency, Latency::Datagram);
        assert_eq!(serde_json::to_value(d.latency).unwrap(), "datagram");
        let bad = Settings {
            low_jitter_start_ms: 5,
            ..Settings::default()
        };
        assert!(bad.check().is_err());
        assert!(serde_json::from_str::<Settings>(r#"{"latency": "fast"}"#).is_err());
    }

    /// Settings stored before §V.13 load with the new defaults; each range is checked.
    #[test]
    fn settings_defaults_and_ranges() {
        let s: Settings = serde_json::from_str(r#"{"keep_days": 7, "dispatch": []}"#).unwrap();
        assert_eq!(s.keep_days, 7);
        assert_eq!(s.resume_s, 120);
        assert_eq!(s.sos_restore_h, 24);
        assert!(s.store_forward);
        assert_eq!(s.store_forward_s, 30);
        assert_eq!((s.jitter_start_ms, s.jitter_max_ms), (200, 2000));
        assert_eq!((s.idle_timeout_s, s.ping_s), (30, 10));
        assert!(s.link);
        assert_eq!(
            (s.link_connect_ms, s.link_retry_s, s.link_keepalive_ms),
            (3000, 60, 5000)
        );
        assert!(s.check().is_ok());
        assert_eq!(Settings::default(), serde_json::from_str("{}").unwrap());
        let bad = Settings {
            store_forward_s: 301,
            ..Settings::default()
        };
        assert!(bad.check().is_err());
        let bad = Settings {
            ping_s: 20,
            idle_timeout_s: 30,
            ..Settings::default()
        };
        assert!(bad.check().is_err());
        // The keep-alive comes within the idle timeout.
        let bad = Settings {
            link_keepalive_ms: 30_000,
            idle_timeout_s: 30,
            ..Settings::default()
        };
        assert!(bad.check().is_err());
        // A person's credential: 12 hours unless given, 24 at most; within the maximum.
        assert_eq!((s.person_ttl_s, s.person_ttl_max_s), (43_200, 86_400));
        let bad = Settings {
            person_ttl_s: 90_000,
            ..Settings::default()
        };
        assert!(bad.check().is_err());
        assert_eq!((s.auth_waiting, s.auth_waiting_per_address), (64, 8));
        // Channels: 100 unless set, 1 to 2000.
        assert_eq!(s.max_channels, 100);
        assert!(!s.dispatch_waits_for_dispatch);
        for (n, ok) in [(0, false), (1, true), (2000, true), (2001, false)] {
            let s = Settings {
                max_channels: n,
                ..Settings::default()
            };
            assert_eq!(s.check().is_ok(), ok, "{n}");
        }
        // App data.
        assert!(s.data_on);
        assert_eq!((s.data_per_min, s.data_timeout_s), (600, 10));
        assert_eq!((s.data_keep_s, s.data_keep_count), (60, 32));
        assert_eq!((s.data_keep_bytes, s.data_state_s), (524_288, 300));
        assert_eq!(s.link()["data_max_bytes"], 16_384);
        assert_eq!(s.link()["data_piece_bytes"], 4096);
        for (name, lo, hi) in [
            ("data_max_bytes", 1024, 32_768),
            ("data_per_min", 10, 6000),
            ("data_timeout_s", 1, 60),
            ("data_piece_bytes", 1024, 16_384),
            ("data_keep_count", 1, 256),
            ("data_keep_bytes", 32_768, 8_388_608),
            ("data_state_s", 10, 3600),
        ] {
            for (v, ok) in [(lo - 1, false), (lo, true), (hi, true), (hi + 1, false)] {
                let mut given = serde_json::json!({});
                given[name] = serde_json::json!(v);
                let s: Settings = serde_json::from_value(given).unwrap();
                assert_eq!(s.check().is_ok(), ok, "{name} {v}");
            }
        }
        // SOS presses told, and guests' talk recorded.
        assert_eq!(s.sos_per_min, 10);
        for (name, lo, hi) in [
            ("sos_per_min", 1, 600),
            ("guest_record_session_min", 0, 1440),
            ("guest_record_channel_min", 0, 100_000),
            ("guest_record_all_min", 0, 100_000),
        ] {
            for (v, ok) in [(lo, true), (hi, true), (hi + 1, false)] {
                let mut given = serde_json::json!({});
                given[name] = serde_json::json!(v);
                let s: Settings = serde_json::from_value(given).unwrap();
                assert_eq!(s.check().is_ok(), ok, "{name} {v}");
            }
        }
        // Guests: 10 an address and 200 the site by default, at least one each.
        assert_eq!((s.guests_per_address, s.guests_all), (10, 200));
        let bad = Settings {
            guests_per_address: 0,
            ..Settings::default()
        };
        assert!(bad.check().is_err());
    }

    /// A name that reads as another isn't one: characters that turn the direction, or show
    /// nothing. The joiners languages and emoji need are fine.
    #[test]
    fn names_have_no_unseen_characters() {
        for c in [
            '\u{202E}', '\u{2066}', '\u{200F}', '\u{061C}', '\u{200B}', '\u{FEFF}',
        ] {
            assert!(!valid_name(&format!("Ann{c}Lee")), "{c:?}");
        }
        for n in [
            "Ann Lee",
            "\u{1F469}\u{200D}\u{1F692}",
            "\u{645}\u{200C}\u{647}",
            "\u{5D0}\u{5D1}",
        ] {
            assert!(valid_name(n), "{n:?}");
        }
    }

    /// Channel names go into MQTT topics: `/`, `+`, `#` and NUL are refused (a name saved
    /// before has them written `%XX` in its topic: `idn_mqtt::topic::level`).
    #[test]
    fn channel_names_are_one_topic_level() {
        assert_eq!(channel_name_error("Gate 2 (north)"), None);
        for n in ["a/b", "a+", "#", "x\0y", "", "\n"] {
            assert!(channel_name_error(n).is_some(), "{n:?}");
        }
    }

    /// An assignment's channel is a name (to talk in) or `{"name", "talk"}`; one stored
    /// as a name loads as before, and one to talk in is written as its name.
    #[test]
    fn assignment_channels_and_direct_rules() {
        let d: Driver = serde_json::from_value(serde_json::json!({
            "id": "D1", "name": "Dan",
            "channels": ["Yard", {"name": "Gate", "talk": false}, {"name": "Shop"}],
        }))
        .unwrap();
        assert_eq!(
            d.channels,
            vec![
                ChannelGrant {
                    name: "Yard".into(),
                    talk: true
                },
                ChannelGrant {
                    name: "Gate".into(),
                    talk: false
                },
                ChannelGrant {
                    name: "Shop".into(),
                    talk: true
                },
            ]
        );
        assert!(d.direct.is_empty() && d.talk_default.is_none());
        let v = serde_json::to_value(&d).unwrap();
        assert_eq!(
            v["channels"],
            serde_json::json!(["Yard", {"name": "Gate", "talk": false}, "Shop"])
        );
        assert!(v.get("direct").is_none() && v.get("talk_default").is_none());
        let r: DirectRules =
            serde_json::from_value(serde_json::json!({"talk_to": "nobody"})).unwrap();
        assert_eq!(r.talk_to, Some(Reach::Nobody));
        assert_eq!(r.instant_from, None);
        // A misspelt rule is refused, not left out.
        assert!(
            serde_json::from_value::<DirectRules>(serde_json::json!({"talk_too": "x"})).is_err()
        );
        let mut long = d.clone();
        long.talk_default = Some(String::new());
        assert!(
            long.check_as("person", 100)
                .unwrap_err()
                .starts_with("person ")
        );
        // As many channels as the site may have, no more.
        assert!(d.check(3).is_ok());
        assert_eq!(d.check(2).unwrap_err(), "driver channels: at most 2 names");
    }

    #[test]
    fn fingerprints_are_written_one_way() {
        let hex = "ab".repeat(32);
        let fp = cert_fingerprint_text(&hex).unwrap();
        assert!(fp.starts_with("AB:AB:") && fp.len() == 95);
        assert_eq!(cert_fingerprint_text(&fp).as_deref(), Some(fp.as_str()));
        assert!(cert_fingerprint_text("abc").is_none());
    }
}
