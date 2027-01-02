//! The values the commands take: routes, IEM sends, buses and strips by name or number,
//! inserts, transport, audio-follow-video and X32 patches, rates, snapshot scopes; and what the
//! commands with many keys take.

use super::*;

/// One channel's route: the receiver's channel `ch` from the transmitter `tx`'s channel `tx_ch`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct RouteChange {
    /// The receiver's channel, from 0.
    pub ch: u8,
    /// The transmitter; absent or empty: the route cleared.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tx: Option<String>,
    /// The transmitter's channel, from 0 (with `tx`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tx_ch: Option<u8>,
}

/// One channel's entry in an IEM mix (only the keys given change).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct IemSendPatch {
    /// Its level, dB (−144: off, to +10).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub level_db: Option<f32>,
    /// −1 (left) to +1 (right); a linked pair's balance.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pan: Option<f32>,
    /// Muted in this mix.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mute: Option<bool>,
    /// Soloed in this mix (while any is, only the soloed are heard).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub solo: Option<bool>,
}

/// A send's bus: an aux bus, from 1, or the stream bus.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum SendBus {
    /// An aux bus, from 1.
    Aux(usize),
    /// The stream bus.
    Named(SendBusName),
    /// An aux bus's number as text (`"3"`, as a form sends it).
    AuxText(NumText),
}

/// The send buses addressed by name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SendBusName {
    /// The stream bus.
    Stream,
}

/// A bus by name or number.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum BusRef {
    /// An aux bus, from 1.
    Aux(usize),
    /// The main bus, the stream bus or the headphones.
    Named(BusName),
    /// An aux bus's number as text (`"5"`, as a form sends it).
    AuxText(NumText),
}

/// A whole number written as text (`"5"`): a form's value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NumText(pub usize);

impl Serialize for NumText {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.0.to_string())
    }
}

impl<'de> Deserialize<'de> for NumText {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let t = String::deserialize(d)?;
        t.trim()
            .parse()
            .map(NumText)
            .map_err(|_| serde::de::Error::custom(format!("{t:?}: not a number")))
    }
}

impl schemars::JsonSchema for NumText {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "NumText".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({"type": "string", "pattern": "^\\s*[0-9]+\\s*$"})
    }
}

/// The buses addressed by name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BusName {
    /// The main bus.
    Main,
    /// The stream bus (the livestream's own mix).
    Stream,
    /// The headphones (monitor) bus.
    Headphones,
    /// The headphones bus, by its other name.
    Monitor,
}

/// A strip with a plugin chain: a channel or a bus (one key).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Strip {
    /// An input channel, from 1 (a linked pair's plugins are on its first channel).
    Channel(usize),
    /// The main bus, an aux bus or the headphones.
    Bus(BusRef),
    /// A group bus, from 1.
    Group(usize),
    /// A matrix mix, from 1.
    Matrix(usize),
    /// An FX bus, from 1.
    Fx(usize),
}

/// A step of learning a strip's room.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LearnStep {
    /// What is heard from now on is the room's noise.
    Start,
    /// Learned: used from now on, and kept.
    Stop,
    /// Nothing learned any more: the noise is found by itself.
    Clear,
}

/// A change to a strip's plugin chain. (More may come: match with a `_` arm.)
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case")]
#[non_exhaustive]
pub enum InsertOp {
    /// Adds a plugin.
    Add {
        /// The plugin, from the plugin list (`clap:PATH#ID`, `vst3:PATH#CLASS`).
        key: String,
        /// Its name; absent: the plugin list's.
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// Its place, from 0; absent: last.
        #[serde(skip_serializing_if = "Option::is_none")]
        at: Option<usize>,
    },
    /// Removes a plugin.
    Remove {
        /// Its place, from 0.
        index: usize,
    },
    /// Moves a plugin.
    Move {
        /// Its place, from 0.
        index: usize,
        /// The new place, from 0.
        to: usize,
    },
    /// Bypasses a plugin or not.
    Bypass {
        /// Its place, from 0.
        index: usize,
        /// Bypassed.
        on: bool,
    },
    /// Says whether a plugin may stop being run while its strip is silent.
    Sleep {
        /// Its place, from 0.
        index: usize,
        /// `true`: also when it reports no tail; `false`: never; absent or null: once the
        /// tail it reports is over, never when it reports none.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        when_silent: Option<bool>,
    },
}

/// The soundcheck playback's transport.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Transport {
    /// Plays.
    Play,
    /// Pauses.
    Pause,
    /// Goes to a time.
    Locate {
        /// Seconds from the start; absent: 0.
        #[serde(skip_serializing_if = "Option::is_none")]
        seconds: Option<f64>,
    },
    /// Loops or not.
    Loop {
        /// Looping; absent: true.
        #[serde(skip_serializing_if = "Option::is_none")]
        on: Option<bool>,
    },
}

/// Audio follows video's settings (only the keys given change).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AfvPatch {
    /// On.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub on: Option<bool>,
    /// The switcher's program source (`HOST (Switcher)`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub switcher: Option<String>,
    /// A following channel's level while its input is off air, dB (−144: off).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub off: Option<f32>,
    /// The fade between, ms (0 to 5000).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fade: Option<f32>,
}

/// The last stage of every desk output (only the keys given change). Each is held to its
/// range.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct LastStagePatch {
    /// On.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub on: Option<bool>,
    /// The highest level that leaves, dBFS (−24 to 0).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ceiling: Option<f32>,
    /// How far it looks ahead, ms (0 to 10): every desk output is later by that much. 0: no delay, and a peak over the ceiling is bent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub look_ahead_ms: Option<f32>,
    /// How fast the gain comes back after a peak, ms (10 to 2000).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release: Option<f32>,
}

/// Feedback detection's settings (§M.31; only the keys given change). Each is held to its
/// range.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedbackPatch {
    /// A ring's least level, dBFS (−90 to 0; default −50).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_level_db: Option<f32>,
    /// How far a ring stands above its neighbouring frequencies, dB (6 to 40; default 15).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub above_neighbours_db: Option<f32>,
    /// How far above the spectrum's average, dB (0 to 40; default 10).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub above_average_db: Option<f32>,
    /// A peak with a partial (2 to 6 times it, or it 2 to 6 times another) within this many dB of it is music or a voice, dB (6 to 60; default 25).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub harmonics_db: Option<f32>,
    /// How much a ring has grown since first heard, dB (0 to 30; default 3; 0: a steady tone counts too).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rise_db: Option<f32>,
    /// How long a peak lasts before it is a ring, ms (100 to 2000; default 250).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub persist_ms: Option<f32>,
    /// How long a ring is gone before it is over, ms (200 to 10000; default 1000).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release_ms: Option<f32>,
    /// A notch's depth when placed, and its step deeper, dB (3 to 30; default 9).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notch_db: Option<f32>,
    /// The deepest a notch goes, dB (notch_db to 40; default 18).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notch_max_db: Option<f32>,
    /// A notch's width as a Q (5 to 100; default 30).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notch_q: Option<f32>,
    /// A notch whose ring has gone is let go after this long, s (0: kept until cleared; up to 3600; default 0).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notch_hold_s: Option<f32>,
    /// Notches a bus may have (1 to 6; default 6).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notches: Option<usize>,
}

/// The desk's X32 setting (only the keys given change).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct X32Patch {
    /// `""`: none; `"auto"`: the first X32 found on the LAN; else its IP address or host name (`:port` if not 10023).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
}

/// A sample rate: a number, or text ("48000"; "": the machine's).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum Rate {
    /// Hz: 44100, 48000 or 96000.
    Hz(u32),
    /// As text; empty: the machine's.
    Text(String),
}

/// What a snapshot's recall takes (absent keys: all of it).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SnapshotScope {
    /// The channels: a list (from 1), true (all) or false (none).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channels: Option<ScopeChannels>,
    /// The buses, DCAs, mute groups, talkback, user keys, automix, duckers and AFV.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub buses: Option<bool>,
    /// The output patch and its delays.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outputs: Option<bool>,
    /// What of each channel it takes; absent: all of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parts: Option<Vec<crate::engine::RecallPart>>,
}

/// A snapshot recall's channels.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum ScopeChannels {
    /// True: all; false: none.
    All(bool),
    /// These channels, from 1.
    List(Vec<usize>),
}

/// `talkback`'s `iem_mixes` when given: a list of mix ids, or `"all"` for every mix (as
/// an empty list).
fn mixes_given<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Vec<String>>, D::Error> {
    crate::desk::mixes_or_all(d).map(Some)
}

/// What `talkback` changes: only the keys given. Build it with
/// `..Default::default()`: a key added later doesn't break it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TalkbackPatch {
    /// The talkback microphone's channel, from 1; 0: none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel: Option<usize>,
    /// Talking.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub on: Option<bool>,
    /// Its level, dB.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub level: Option<f32>,
    /// The aux buses it goes to, one flag per bus (null: unchanged).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aux: Option<Vec<Option<bool>>>,
    /// It goes to the main bus.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub main: Option<bool>,
    /// The main bus turned down this much while talkback is on, dB (−40 to 0; 0: not).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dim_main: Option<f32>,
    /// The talkback microphone in the IEM flow, heard there while talkback is on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_iem: Option<bool>,
    /// The IEM mixes it reaches, by id (empty, or the word `"all"`: every mix).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "mixes_given"
    )]
    pub iem_mixes: Option<Vec<String>>,
    /// Its level on the phones it reaches, dB (−40 to +10).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iem_db: Option<f32>,
    /// The rest of a reached phone's mix turned down this much while it is heard, dB
    /// (−40 to 0; 0: not).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iem_dim_db: Option<f32>,
}

/// One step of an edit list ([`Command::Edit`]): its ops, all done or none. Build it with
/// `..Default::default()`: a key added later doesn't break it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct EditStep {
    /// The ops in order, each `{"op": NAME, …}`: `split`, `trim`, `slip`, `stretch`, `move`, `delete`, `duplicate`, `insert`, `set`, `crossfade`, `marker_add`, `marker_set`, `marker_delete`, `region_marker_add`, `region_marker_set`, `region_marker_delete`; places in samples on the timeline, or in seconds with `_s` after their name (`at_s`).
    pub ops: Vec<Value>,
    /// The step's description in the history; absent: made from its ops.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The list's `rev` the client has; another is refused. Absent: not checked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rev: Option<u64>,
    /// A drag's id (1 to 40 characters): commands that follow each other with the same one are one step of the history, each in place of the one before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gesture: Option<String>,
}

/// What an export is made of ([`Command::Render`]). Build it with
/// `..Default::default()`: a key added later doesn't break it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct RenderAsk {
    /// The recording's folder name; absent: the one the soundcheck has loaded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recording: Option<String>,
    /// Where the range starts: seconds, or `{"marker": id}`; absent: the start.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub from: Value,
    /// Where the range ends: seconds, or `{"marker": id}`; absent: the end.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub to: Value,
    /// What to make, one or a list of: `"main"`, `{"bus": n}`, `"stems"` (every channel the recording feeds, after its processing and fader), `"tracks"` (the recorded tracks, cut); absent: `"main"`.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub what: Value,
    /// `"wav"` (32-bit float), `"mp3"`, `"opus"` or `"flac"`, or `{"type", "bits"?: 24 | 32, "kbps"?}`; absent: `"wav"`.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub format: Value,
    /// A loudness target for the mixes: `{"lufs": -16, "true_peak": -1}`; absent: levels as they are.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub loudness: Value,
    /// Fades at the range's ends: `{"in_s", "out_s"}`, seconds.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub fades: Value,
    /// The export's folder name; absent: the recording's and the range.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Tags for MP3, Opus and FLAC, by name (`title`, `artist`, `album`, `date`, …).
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub tags: Value,
    /// The markers in the range as chapters of the mixes; absent: on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chapters: Option<bool>,
    /// Where the files go: `"local"`, a new folder of the desk's exports folder, on this machine only (refused when that folder is in the media library); `"library"`, a new folder of the media library's `Exports/`, written there once (hidden until done) as new items that stay on this campus, the end's `library` saying where (`{"folder", "items": [{"what", "file", "path"}]}`), refused when the desk has no library. Absent: `"local"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store: Option<String>,
    /// The edit list it is made through (§M.37): absent, the one open on the recording (when one is; else as recorded); `false`, as recorded; a name, that list of the recording (refused when it has none). `from`, `to` and the chapters are then on the list's timeline.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub edit: Value,
}

/// What `desk` changes: only the keys given; `rate` has a value that clears. Build it with
/// `..Default::default()`: a key added later doesn't break it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct DeskPatch {
    /// Solo is after the fader (AFL) rather than before it (PFL).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub solo_afl: Option<bool>,
    /// Automatic parking: channels follow their routing on and off the desk.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_park: Option<bool>,
    /// The automix on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub automix: Option<bool>,
    /// The duckers, each a merge patch (name, on, keys, targets, threshold, depth, attack, hold, release; null: unchanged).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duckers: Option<Vec<Value>>,
    /// Audio follows video (only the keys given change).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub afv: Option<AfvPatch>,
    /// Samples per block from the desk's next start: 32, 64, 128 or 256.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub block: Option<usize>,
    /// The desk's sample rate from its next start: 44100, 48000 or 96000; `""` (`Rate::Text(String::new())`) for the machine's (null in JSON too). Absent (`None`): unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate: Option<Rate>,
    /// Each desk output's delay, ms (null: unchanged).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_delay: Option<Vec<Option<f32>>>,
    /// The last stage of every desk output (only the keys given change); kept with the desk, not in snapshots.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_stage: Option<LastStagePatch>,
    /// The Behringer X32 whose preamps the desk controls over Ethernet (§M.23.1); kept with the desk, not in snapshots.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub x32: Option<X32Patch>,
    /// Whether phones may use a `control` token on the IEM flow (§M.26).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub iem_control: Option<bool>,
    /// Meter messages a second to phones that asked for them (§M.26): 0 (off), 1, 2, 4, 5, 10 or 20.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub iem_meter_hz: Option<u32>,
    /// The length of the Opus frames to phones, ms (§M.26): 2.5, 5, 10 or 20.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub iem_frame_ms: Option<f64>,
    /// Feedback detection's thresholds and notches (§M.31; only the keys given change); kept with the desk, not in snapshots. Each bus's `feedback` (off, detect, notch) is a bus setting.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub feedback: Option<FeedbackPatch>,
    /// The recorder's track format: `"float32"` (the default) or `"pcm24"`, from the next recording; kept with the desk, not in snapshots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_format: Option<String>,
    /// Where new recordings go: `"library"` (the default; the media library's recordings when this machine has one, else the folder) or `"folder"`; kept with the desk, not in snapshots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recordings_place: Option<String>,
    /// The steps an edit list's history keeps, 1 to 10000 (500 by default), from the next list opened; kept with the desk, not in snapshots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edit_history_max: Option<usize>,
    /// The fade an edit list's cut edge with no fade of its own is played and exported with, 0 to 50 ms (5 by default), so a cut doesn't click; kept with the desk, not in snapshots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edit_cut_fade_ms: Option<u64>,
    /// How long the OSC port remembers a sender after its last message, 10 to 86400 s (300 by default), unless it subscribes; kept with the desk, not in snapshots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub osc_client_keep_s: Option<u64>,
    /// How late a block may start before the desk counts itself behind real time, 0.5 to 50 ms (5 by default): the state's `behind` and the `behind` event; kept with the desk, not in snapshots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub behind_ms: Option<f32>,
    /// How long a level (a fader, a mute, a pan, a send, a trim, a bus level) takes to a new value changed by hand, 0.5 to 100 ms (2 by default); kept with the desk, not in snapshots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level_ramp_ms: Option<f32>,
    /// How long a network source's sound is waited for on its way to the desk: `"auto"` (the default; as long as its path needs, so a packet sent again is still played), `"ceiling"` (the same, but no longer than `net_wait_ms`) or `"fixed"` (exactly `net_wait_ms`; it never grows or falls); sound that takes longer is missing where it would have played; kept with the desk, not in snapshots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net_wait: Option<String>,
    /// The figure for `net_wait` `"ceiling"` and `"fixed"`, 0 to 1000 ms (20 by default); kept with the desk, not in snapshots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net_wait_ms: Option<u32>,
    /// How much a network source is given on top of what its path is found to need, 0 to 50 percent of that, without what the source says it added before (5 by default), never less than 0.3 ms (0: that alone): a single block later than all before it is heard so; a fixed wait has the 0.3 ms alone, and a ceiling holds for both together; kept with the desk, not in snapshots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net_safety_pct: Option<u32>,
    /// Whether a source the site's Discovery Server doesn't have is looked for on the local network (mDNS), from its next look-up (on by default; in JSON, null: as the desk was started); kept with the desk, not in snapshots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mdns_fallback: Option<bool>,
    /// For how many days a network source that is not heard is remembered with the delay it needed, so it begins with that when it is heard again: 0 to 365 (30 by default; 0: none is remembered); kept with the desk, not in snapshots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net_kept_days: Option<u32>,
    /// How many times a minute the desk's clock may be woken more than a block late before the problem `clock_held` says so, 0 to 600 (3 by default; 0: at the first); kept with the desk, not in snapshots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clock_held_max: Option<u32>,
    /// How long after the desk's clock was last started again the problem `clock_restarted` stays, 10 to 86400 s (600 by default); kept with the desk, not in snapshots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clock_restarted_keep_s: Option<u64>,
    /// How long after a source's sound was last missing the problem `sound_missing` stays, 5 to 3600 s (60 by default); kept with the desk, not in snapshots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sound_missing_clear_s: Option<u64>,
    /// The most silence a recording has written for sound lost in one go, 1 to 3600 s (60 by default); a longer gap ends the recording with an error; from the next recording; kept with the desk, not in snapshots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_gap_max_s: Option<u64>,
    /// How much sound of a recording can wait for its disk, 1 to 30 s (4 by default); a disk that stalls longer loses blocks; in memory 192 kB a second and channel at 48 kHz; from the next recording; kept with the desk, not in snapshots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_buffer_s: Option<u64>,
    /// The most memory that sound may take, 16 to 16384 MB (512 by default): where the seconds take more, they are cut to what fits (the answer of `record_start` and the state's `record` say `buffer_s` and `buffer_mb` in force); from the next recording; kept with the desk, not in snapshots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_buffer_mb: Option<u64>,
    /// How far a recording's writing may be behind before the problem `recorder_late` says so, 0.5 to 30 s (2 by default); a block lost is one at once; kept with the desk, not in snapshots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_late_s: Option<f32>,
    /// How long a recording's disk must keep up before the problem `recorder_late` is over, 5 to 3600 s (30 by default); kept with the desk, not in snapshots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_late_clear_s: Option<u64>,
    /// Whether a strip plays with its other plugins while one of them can't be loaded (`false` by default: the whole strip plays without its plugins until all of them load); kept with the desk, not in snapshots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugins_run_without_failed: Option<bool>,
    /// Whether a strip's plugins stop being run while the strip is silent (`true` by default), where every one of them may (its tail over, or marked with the insert's `sleep`); kept with the desk, not in snapshots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugins_sleep: Option<bool>,
    /// How long a strip is silent before its plugins sleep, 1 to 3600 s (10 by default), or their tails when those are longer; kept with the desk, not in snapshots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugins_sleep_after_s: Option<f32>,
    /// The share of a block's time that one plugin may take alone before that block of it is counted (`over_share` in the state's `plugins.strips`), 0.05 to 1 (0.5 by default); kept with the desk, not in snapshots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugins_over_share: Option<f32>,
}
