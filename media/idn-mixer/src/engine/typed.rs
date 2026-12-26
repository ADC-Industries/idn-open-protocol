//! The desk's commands as typed values (an embedding program's way in, spec §M.5): each
//! command [`Console::command`] takes, as a [`Command`] run with [`Console::run`], plus
//! one-line helpers for the common live operations. Each serializes to exactly the JSON
//! the dispatcher reads (`{"cmd": NAME, "body": {...}}`). Its JSON schema: [`schema`]
//! (`GET /api/v1/schema`).
//!
//! The strip commands (`channel`, `bus`, `group`, `matrix`, `fx`) carry their settings as a
//! JSON merge patch: the settings are nested (EQ bands, dynamics, sends) and merged element
//! by element, so the patch stays JSON with its keys named in each variant's comment.

use super::Console;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

mod args;
mod methods;
pub mod views;
pub use args::{
    AfvPatch, BusName, BusRef, FeedbackPatch, IemSendPatch, InsertOp, NumText, Rate, RouteChange,
    ScopeChannels, SendBus, SendBusName, SnapshotScope, Strip, Transport, X32Patch,
};

/// `talkback`'s `iem_mixes` when given: a list of mix ids, or `"all"` for every mix (as
/// an empty list).
fn mixes_given<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Vec<String>>, D::Error> {
    crate::desk::mixes_or_all(d).map(Some)
}

/// One desk command (the body of `POST /api/v1/<cmd>`).
// (One command at a time, parsed and applied: the size difference costs nothing worth a
// box, and boxing would show in the JSON schema's Rust users.)
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "cmd", content = "body", rename_all = "snake_case")]
pub enum Command {
    /// Applies a built-in starter (names, colours, filters, groups); refused while locked.
    Starter {
        /// The starter's name, as the state's `starters` lists it.
        name: String,
    },
    /// Looks for plugins on this machine again (the list: `GET /api/v1/plugins`).
    PluginsScan {},
    /// Routes channels of a receiver through this machine's IDN Node (the desk's own routes only).
    Route {
        /// The receiver's name (the desk's own, or one the desk's transmitter feeds).
        receiver: String,
        /// The channels' routes, applied all or none.
        changes: Vec<RouteChange>,
    },
    /// Sets the latency of the desk's receiver or of one it feeds.
    ReceiverLatency {
        /// The receiver's name.
        receiver: String,
        /// Milliseconds, 1 to 500; absent or null: the receiving program's own.
        #[serde(skip_serializing_if = "Option::is_none")]
        ms: Option<u16>,
    },
    /// Asks the IDN transmitter feeding a desk input to identify itself (its lamp, its screens; beeps only if asked); works while locked.
    IdentifyInput {
        /// The desk input, from 1.
        input: usize,
        /// How long, 1 to 60 seconds; absent: 10.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seconds: Option<u32>,
        /// Three short 1 kHz beeps on its outputs, if it plays sound; absent: false.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tone: Option<bool>,
    },
    /// Asks receivers of the desk's output or of an output endpoint to identify themselves; works while locked.
    IdentifyReceiver {
        /// The output endpoint's id; absent, `"desk"` (the state's `listeners` key for it) or `""`: the desk's own output.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<String>,
        /// The receiver's name, as the state's `listeners` lists it; absent: every receiver of that output.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        receiver: Option<String>,
        /// How long, 1 to 60 seconds; absent: 10.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seconds: Option<u32>,
        /// Three short 1 kHz beeps on its outputs, if it plays sound; absent: false.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tone: Option<bool>,
    },
    /// Locks or unlocks the desk (while locked, nothing changes but the lock).
    Lock {
        /// Locked; absent: true.
        #[serde(skip_serializing_if = "Option::is_none")]
        on: Option<bool>,
    },
    /// Changes a group bus by a merge patch (keys: name, color, eq_on, eq, comp, limiter, mute, fader (dB), pre, stereo, inserts, to_main, sources, source_names, listen, mono, dim, effect, geq, safe, aux_sends, loudness, feedback).
    Group {
        /// The group bus, from 1.
        group: usize,
        /// The bus settings merge patch (keys in the variant's comment; nested objects merge, null removes).
        #[serde(flatten)]
        patch: Map<String, Value>,
    },
    /// Changes a matrix mix by a merge patch (keys: name, color, eq_on, eq, comp, limiter, mute, fader (dB), pre, stereo, inserts, to_main, sources, source_names, listen, mono, dim, effect, geq, safe, aux_sends, loudness, feedback).
    Matrix {
        /// The matrix mix, from 1.
        matrix: usize,
        /// The bus settings merge patch (keys in the variant's comment; nested objects merge, null removes).
        #[serde(flatten)]
        patch: Map<String, Value>,
    },
    /// Changes an FX return bus by a merge patch (keys: name, color, eq_on, eq, comp, limiter, mute, fader (dB), pre, stereo, inserts, to_main, sources, source_names, listen, mono, dim, effect, geq, safe, aux_sends, loudness, feedback).
    Fx {
        /// The FX bus, from 1.
        fx: usize,
        /// The bus settings merge patch (keys in the variant's comment; nested objects merge, null removes).
        #[serde(flatten)]
        patch: Map<String, Value>,
    },
    /// Changes a mute group (only the keys given change).
    MuteGroup {
        /// The mute group, 1 to 8.
        group: usize,
        /// Its name.
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// On: its member channels muted.
        #[serde(skip_serializing_if = "Option::is_none")]
        on: Option<bool>,
        /// Its colour in panels (`#rrggbb`; empty: none).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        color: Option<String>,
    },
    /// Changes talkback (only the keys given change).
    Talkback {
        /// The talkback microphone's channel, from 1; 0: none.
        #[serde(skip_serializing_if = "Option::is_none")]
        channel: Option<usize>,
        /// Talking.
        #[serde(skip_serializing_if = "Option::is_none")]
        on: Option<bool>,
        /// Its level, dB.
        #[serde(skip_serializing_if = "Option::is_none")]
        level: Option<f32>,
        /// The aux buses it goes to, one flag per bus (null: unchanged).
        #[serde(skip_serializing_if = "Option::is_none")]
        aux: Option<Vec<Option<bool>>>,
        /// It goes to the main bus.
        #[serde(skip_serializing_if = "Option::is_none")]
        main: Option<bool>,
        /// The main bus turned down this much while talkback is on, dB (−40 to 0; 0: not).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dim_main: Option<f32>,
        /// The talkback microphone in the IEM flow, heard there while talkback is on.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to_iem: Option<bool>,
        /// The IEM mixes it reaches, by id (empty, or the word `"all"`: every mix).
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "mixes_given"
        )]
        iem_mixes: Option<Vec<String>>,
        /// Its level on the phones it reaches, dB (−40 to +10).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        iem_db: Option<f32>,
        /// The rest of a reached phone's mix turned down this much while it is heard, dB
        /// (−40 to 0; 0: not).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        iem_dim_db: Option<f32>,
    },
    /// Changes a user button (only the keys given change).
    Button {
        /// The button, 1 to 8.
        button: usize,
        /// Its label.
        #[serde(skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        /// What it does: `mute:N`, `mute_group:N`, `dca_mute:N`, `snapshot:NAME`, `talkback`, `clear_solo`, `fx_mute` or empty.
        #[serde(skip_serializing_if = "Option::is_none")]
        action: Option<String>,
    },
    /// Presses a user button: does its action.
    Press {
        /// The button, 1 to 8.
        button: usize,
    },
    /// Clears every solo and listen.
    ClearSolo {},
    /// Resets the loudness meters.
    LoudnessReset {},
    /// Clears feedback detection's notches (§M.31) on one bus strip, or on every bus when none is named; the rings reported there end, and are found again if they still ring.
    FeedbackClear {
        /// The main bus, an aux bus from 1, "stream" or "headphones".
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bus: Option<BusRef>,
        /// A group bus, from 1.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        group: Option<usize>,
        /// A matrix mix, from 1.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        matrix: Option<usize>,
        /// An FX bus, from 1.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fx: Option<usize>,
    },
    /// Starts a multitrack recording.
    RecordStart {
        /// The channels recorded, from 1; absent: all.
        #[serde(skip_serializing_if = "Option::is_none")]
        channels: Option<Vec<usize>>,
        /// The recording's folder name; absent or empty: by date and time.
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    /// Stops the multitrack recording.
    RecordStop {},
    /// Places a marker in the recording being made, at the sample it is at now; works while locked. Answered with the marker.
    RecordMarker {
        /// Its name; absent or empty: "Marker N".
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// Its colour in panels (free text, e.g. `#rrggbb`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        color: Option<String>,
        /// What it marks, free text (song, sermon, note).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<String>,
        /// The caller's own JSON, kept as given (at most 1 KB serialized).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        data: Option<Value>,
        /// Placed this many milliseconds earlier (a press that came late; not before the start); absent: 0.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ago_ms: Option<u64>,
    },
    /// Adds a marker to a recording (a finished one, or the one being made); works while locked. Answered with the marker.
    MarkerAdd {
        /// The recording's folder name.
        recording: String,
        /// Its place: seconds from the recording's start (not past its end).
        at: f64,
        /// Its name; absent or empty: "Marker N".
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// Its colour in panels (free text, e.g. `#rrggbb`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        color: Option<String>,
        /// What it marks, free text (song, sermon, note).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<String>,
        /// The caller's own JSON, kept as given (at most 1 KB serialized).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        data: Option<Value>,
    },
    /// Changes a recording's marker (only the keys given change); works while locked. Answered with the marker.
    MarkerSet {
        /// The recording's folder name.
        recording: String,
        /// The marker's id.
        id: u32,
        /// Its name; empty: "Marker N" again.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// Its colour; empty: none.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        color: Option<String>,
        /// What it marks; empty: nothing.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<String>,
        /// The caller's own JSON (at most 1 KB serialized); null clears it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        data: Option<Value>,
        /// Its new place: seconds from the recording's start (not past its end).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        at: Option<f64>,
    },
    /// Deletes a recording's marker (its id is not used again); works while locked. Answered with the marker as it was.
    MarkerDelete {
        /// The recording's folder name.
        recording: String,
        /// The marker's id.
        id: u32,
    },
    /// A recording's saved desk settings (as a snapshot holds them): as it started, or as it stopped; works while locked. Answered with `{"desk": settings}`.
    RecordingDesk {
        /// The recording's folder name.
        recording: String,
        /// As it stopped (`desk-end.json`); absent: false, as it started (`desk.json`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        end: Option<bool>,
    },
    /// Saves a recording's desk settings as a snapshot (as `snapshot_save` does: a name taken is saved over).
    SnapshotFromRecording {
        /// The recording's folder name.
        recording: String,
        /// The snapshot's name.
        name: String,
        /// As it stopped; absent: false, as it started.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        end: Option<bool>,
        /// It holds the recording's IEM mixes and marks too; absent: false.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        include_iem: Option<bool>,
    },
    /// Makes a recording's waveform data (its tracks' peaks files) where it has none, in the background (events `peaks_done`, `peaks_failed`); one at a time; refused for the recording being made. Works while locked.
    PeaksMake {
        /// The recording's folder name.
        recording: String,
    },
    /// Moves a finished recording between the library and the desk's recordings folder, in the background (events `recording_moved`, `recording_move_failed`); refused while it records or plays, or when the other place has that name.
    RecordingMove {
        /// The recording's folder name.
        recording: String,
        /// Where to: `"library"` or `"folder"`.
        to: String,
    },
    /// Renames a finished recording of the desk's own folder (its folder's name); refused for one in the library, while it is being made, loaded in the soundcheck, moved or has its peaks made, and when the name is taken.
    RecordingRename {
        /// The recording's folder name.
        recording: String,
        /// Its new name.
        name: String,
    },
    /// Deletes a finished recording of the desk's own folder, for good; refused as `recording_rename` is.
    RecordingDelete {
        /// The recording's folder name.
        recording: String,
    },
    /// A recording's mix moves (the desk's changes while it recorded), in a span and of a channel and/or a control; works while locked. Answered with `{"rate", "base", "moves": [{"at", "at_s", "set"}], "truncated"}` (at most 5000 moves).
    Moves {
        /// The recording's folder name.
        recording: String,
        /// The span's start, seconds from the recording's start; absent: its start.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<f64>,
        /// The span's end (in it), seconds; absent: the end.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to: Option<f64>,
        /// A channel's moves only, from 1.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        channel: Option<usize>,
        /// A control's moves only: its keys in a channel's settings by dots (`fader`, `mute`, `eq`, `sends.2.level`), on every channel without `channel` (and that path from the top: `main.fader`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        control: Option<String>,
        /// A mix version's lines in place of the recorded moves, wherever it is kept (its sets and its releases, `{"at", "at_s", "release": [paths]}`; the answer's `store` says where: `"local"` or `"library"`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        version: Option<String>,
    },
    /// Adds mix moves to a recording, after taking out those `replace` names (the file rewritten whole, the one before kept as `moves.jsonl.bak`); refused while it is being recorded. Answered with `{"count"}`: its moves now.
    MovesSet {
        /// The recording's folder name.
        recording: String,
        /// The moves to add: each `{"at": samples | "at_s": seconds, "set": merge patch}`.
        changes: Vec<crate::record::moves::MoveChange>,
        /// The moves taken out first: `{"from", "to"}` (seconds, both in) and `channel`, `control` as `moves` takes them.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replace: Option<crate::record::moves::MovesSpan>,
        /// A mix version to write in place of the recorded moves, wherever it is kept (one of a name the recording has nowhere is made locally, on this machine only; allowed while the recording is being made). Its changes may `release` controls.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        version: Option<String>,
    },
    /// An offline desk opens a mix version of the loaded recording: played over the recorded moves, and where its touch is written. One the recording has is opened where it is kept; a new one is made at its first write. Without `name`: the recorded moves themselves (refused while the recording is being made).
    MixOpen {
        /// The version's name: 1 to 40 letters, digits, `-` or `_`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// Where a new version is kept: `"local"` (on this machine only, in the desk's state folder) or `"library"` (with the recording: the library's copy for a recording of the media library); absent: `"local"`. For a version that exists, where it is (another is refused: `mix_store` moves it).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        store: Option<String>,
    },
    /// Deletes a recording's mix version, wherever it is kept (not the one open on the loaded recording).
    MixDelete {
        /// The recording's folder name.
        recording: String,
        /// The version's name.
        name: String,
    },
    /// Moves a recording's mix version between this machine (`"local"`) and the recording (`"library"`): written whole there, then removed where it was. Refused over a version of that name already there unless `replace`. The version open goes on from its new place. Event `mix_stored {recording, name, store}`.
    MixStore {
        /// The recording's folder name; absent: the one loaded.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        recording: Option<String>,
        /// The version's name.
        name: String,
        /// Where to: `"library"` or `"local"`.
        to: String,
        /// Over a version of that name already there (kept as its `.bak`); absent: false.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replace: Option<bool>,
    },
    /// One step of the edit list open on an offline desk's loaded recording (§M.37): its ops all done or none, one step of the history. Answered with `{"rev", "changed", "removed", "added", "markers", "places", "description"}` (the new `rev`, and the regions the step changed, removed and made by id); event `edit_changed`. Refused with a stale `rev` ("stale (the list's rev is N)").
    Edit {
        /// The ops in order, each `{"op": NAME, …}`: `split`, `trim`, `slip`, `stretch`, `move`, `delete`, `duplicate`, `insert`, `set`, `crossfade`, `marker_add`, `marker_set`, `marker_delete`, `region_marker_add`, `region_marker_set`, `region_marker_delete`; places in samples on the timeline, or in seconds with `_s` after their name (`at_s`).
        ops: Vec<Value>,
        /// The step's description in the history; absent: made from its ops.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        /// The list's `rev` the client has; another is refused. Absent: not checked.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rev: Option<u64>,
        /// A drag's id (1 to 40 characters): commands that follow each other with the same one are one step of the history, each in place of the one before.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        gesture: Option<String>,
    },
    /// An offline desk opens an edit list of the loaded recording: one it has where it is kept (this machine first, then the recording's folder), else a new one made where `store` says (absent: refused, nothing made). Refused while another desk of the machine has that list open, and, for one not kept on this machine, while another machine has a list of that name open. Without `name`: none, the recording as recorded. Answered `{"made": true}` when the list was made, else `{}`. Event `edit_opened {name, made?}`.
    EditOpen {
        /// The list's name: 1 to 40 letters, digits, `-` or `_`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// Where a new list is made: `"local"` (on this machine only, in the desk's folder of local versions) or `"library"` (with the recording, in its folder); absent: none is made. For a list that exists, where it is (another is refused: `edit_store` moves it).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        store: Option<String>,
    },
    /// An edit list of the loaded recording, or its regions in a span; works while locked. Answered with `{"edit", "rate", "rev", "frames", "regions", "markers", "store"}`.
    EditGet {
        /// Another list than the one open, read where it is kept (not opened); absent: the one open.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// Only these lanes' regions: a list of `"all"` (the cut lane) and track numbers; absent or `"all"`: every lane.
        #[serde(default, skip_serializing_if = "Value::is_null")]
        lanes: Value,
        /// The span's start on the timeline, samples (or `from_s`, seconds); absent: its start.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<u64>,
        /// The span's end, samples (or `to_s`, seconds); absent: its end.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to: Option<u64>,
        /// The span's start, seconds.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from_s: Option<f64>,
        /// The span's end, seconds.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to_s: Option<f64>,
    },
    /// Turns back the last steps of the edit list open; answered as `edit` is (event `edit_changed`).
    EditUndo {
        /// How many; absent: 1.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        steps: Option<usize>,
    },
    /// Does again the last steps turned back; answered as `edit` is (event `edit_changed`).
    EditRedo {
        /// How many; absent: 1.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        steps: Option<usize>,
    },
    /// The history of the edit list open; works while locked. Answered with `{"steps": [{"n", "description", "at_ms", "ops"}], "position"}`.
    EditHistory {},
    /// Copies an edit list of the loaded recording (the copy made on this machine only, without the history).
    EditCopy {
        /// The list's name.
        from: String,
        /// The copy's name; refused when the recording has a list of that name.
        to: String,
    },
    /// Renames an edit list of the loaded recording where it is kept, its history with it.
    EditRename {
        /// The list's name.
        from: String,
        /// Its new name; refused when the recording has a list of that name.
        to: String,
    },
    /// Deletes an edit list of the loaded recording where it is kept, with its history; not the one open (here, or on another desk of the machine). The mix versions made on it name no list from then on (read as made with none open). Answered `{versions}`: how many were changed.
    EditDelete {
        /// The list's name.
        name: String,
    },
    /// Moves an edit list of the loaded recording, its history with it, between this machine (`"local"`) and the recording (`"library"`): written whole there, then removed where it was. Refused over a list of that name already there unless `replace`, and for a list another desk of the machine has open. The list open goes on from its new place. Event `edit_stored {recording, name, store}`.
    EditStore {
        /// The list's name.
        name: String,
        /// Where to: `"library"` or `"local"`.
        to: String,
        /// Over a list of that name already there (kept as its `.bak`); absent: false.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replace: Option<bool>,
    },
    /// An offline desk plays the loaded recording's mix moves as the soundcheck plays and in its exports, or not (on when a recording is loaded).
    MovesPlay {
        /// On.
        on: bool,
    },
    /// An offline desk writes changes made by hand while the soundcheck plays into the loaded recording's mix moves ("touch"), or stops and writes them now.
    MovesRecord {
        /// On.
        on: bool,
    },
    /// An offline desk's playback of the mix moves leaves a channel, or a control (on a channel or on all), to the hand, or plays it again.
    MovesIgnore {
        /// The channel, from 1.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        channel: Option<usize>,
        /// The control: its keys in a channel's settings by dots (`fader`, `mute`, `eq`, `sends`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        control: Option<String>,
        /// Left to the hand; false: played again (with neither `channel` nor `control`: everything).
        on: bool,
    },
    /// Plays a recording back into the channels (virtual soundcheck), or stops that.
    Soundcheck {
        /// The recording's folder name; absent: stops the soundcheck.
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    /// The soundcheck playback's transport.
    SoundcheckTransport(Transport),
    /// Loops a section of the soundcheck's recording at a speed with its pitch kept (every track on one timeline), from where it plays when that is in the section, else from its start; sent again with the same section, changes the speed. `on: false` lets it go: playback goes on from where it is at 1×.
    SoundcheckLoop {
        /// Where the section starts: seconds from the recording's start, or `{"marker": id}`; needed unless `on` is false.
        #[serde(default, skip_serializing_if = "Value::is_null")]
        from: Value,
        /// Where it ends (the turn): seconds, or `{"marker": id}`; needed unless `on` is false.
        #[serde(default, skip_serializing_if = "Value::is_null")]
        to: Value,
        /// The speed, 0.5 to 1.5; absent: 1.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        speed: Option<f64>,
        /// Looping; false lets it go; absent: true.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        on: Option<bool>,
    },
    /// Asks an offline desk for an export of a recording: its range run through the desk faster than real time and written as files in a new folder of the exports folder; `render_done` or `render_failed` tells its end, `GET /api/v1/render` its progress. One at a time; more wait their turn.
    Render {
        /// The recording's folder name; absent: the one the soundcheck has loaded.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        recording: Option<String>,
        /// Where the range starts: seconds, or `{"marker": id}`; absent: the start.
        #[serde(default, skip_serializing_if = "Value::is_null")]
        from: Value,
        /// Where the range ends: seconds, or `{"marker": id}`; absent: the end.
        #[serde(default, skip_serializing_if = "Value::is_null")]
        to: Value,
        /// What to make, one or a list of: `"main"`, `{"bus": n}`, `"stems"` (every channel the recording feeds, after its processing and fader), `"tracks"` (the recorded tracks, cut); absent: `"main"`.
        #[serde(default, skip_serializing_if = "Value::is_null")]
        what: Value,
        /// `"wav"` (32-bit float), `"mp3"`, `"opus"` or `"flac"`, or `{"type", "bits"?: 24 | 32, "kbps"?}`; absent: `"wav"`.
        #[serde(default, skip_serializing_if = "Value::is_null")]
        format: Value,
        /// A loudness target for the mixes: `{"lufs": -16, "true_peak": -1}`; absent: levels as they are.
        #[serde(default, skip_serializing_if = "Value::is_null")]
        loudness: Value,
        /// Fades at the range's ends: `{"in_s", "out_s"}`, seconds.
        #[serde(default, skip_serializing_if = "Value::is_null")]
        fades: Value,
        /// The export's folder name; absent: the recording's and the range.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// Tags for MP3, Opus and FLAC, by name (`title`, `artist`, `album`, `date`, …).
        #[serde(default, skip_serializing_if = "Value::is_null")]
        tags: Value,
        /// The markers in the range as chapters of the mixes; absent: on.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        chapters: Option<bool>,
        /// Where the files go: `"local"`, a new folder of the desk's exports folder, on this machine only (refused when that folder is in the media library); `"library"`, a new folder of the media library's `Exports/`, written there once (hidden until done) as new items that stay on this campus, the end's `library` saying where (`{"folder", "items": [{"what", "file", "path"}]}`), refused when the desk has no library. Absent: `"local"`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        store: Option<String>,
        /// The edit list it is made through (§M.37): absent, the one open on the recording (when one is; else as recorded); `false`, as recorded; a name, that list of the recording (refused when it has none). `from`, `to` and the chapters are then on the list's timeline.
        #[serde(default, skip_serializing_if = "Value::is_null")]
        edit: Value,
    },
    /// Gives up an export: the one with this id (waiting or under way), or the one under way.
    RenderCancel {
        /// The export's id (`render`'s answer); absent: the one under way.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<u64>,
    },
    /// Loads a set list into the track player (folders of the desk's tracks folder, in order), cued at the first track's start; an empty list unloads it. Refused while a soundcheck is loaded; works while locked.
    PlayerLoad {
        /// The tracks' folder names, in order.
        tracks: Vec<String>,
    },
    /// Plays the track player: from where it is, or from a track's start and/or a section (while playing: at once, crossfaded); works while locked.
    PlayerPlay {
        /// The track's folder (or name) in the set list; absent: the one it is on.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        track: Option<String>,
        /// The section's name (of several, the first from where it is); absent: the track's start, or where it is.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        section: Option<String>,
    },
    /// Pauses the track player where it is (a few ms' fade); works while locked.
    PlayerPause {},
    /// Stops the track player with a fade, back to the track's start; works while locked.
    PlayerStop {
        /// The fade, seconds (0 to 30); absent: 0.05.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fade_s: Option<f64>,
    },
    /// The set list's next track: at once with no gap while playing (crossfaded), else cued; works while locked.
    PlayerNext {},
    /// To a section of the track playing: at the end of the bar (by its tempo and time signature), or at once; stopped or paused: cued there. Works while locked.
    PlayerJump {
        /// The section's name (of several, the first from where it is).
        section: String,
        /// At once (a few ms' crossfade) rather than at the end of the bar; absent: false.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        now: Option<bool>,
    },
    /// Loops a section until released, then plays on from its end; works while locked.
    PlayerLoop {
        /// The section's name; absent: the one playing (another is reached as a jump is).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        section: Option<String>,
        /// Looping; false releases it.
        on: bool,
    },
    /// Counts in by the desk's click (on the click role's channel, at the track's tempo), then plays; refused for a track with its own count-in. Works while locked.
    PlayerCountIn {
        /// Bars, 1 to 8.
        bars: u32,
    },
    /// Patches a stem role onto a desk channel (a stereo role onto a linked pair's first), or off it; kept with the desk, not in snapshots.
    PlayerPatch {
        /// The role (click, guide, drums…; any case).
        role: String,
        /// The channel, from 1; absent or null: unpatched.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        channel: Option<usize>,
    },
    /// Takes one channel live (its input) or back to the soundcheck playback.
    SoundcheckLive {
        /// The channel, from 1.
        n: usize,
        /// Live: from its input; absent: true.
        #[serde(skip_serializing_if = "Option::is_none")]
        live: Option<bool>,
    },
    /// Patches a desk output and/or sets its delay (at least one of them; what isn't given stays).
    Output {
        /// The desk output, from 1.
        out: usize,
        /// What it carries: `bus:J`, `input:N`, `preeq:N`, `posteq:N`, `pre:N`, `post:N`, `in:N` or empty.
        #[serde(skip_serializing_if = "Option::is_none")]
        source: Option<String>,
        /// Its delay, ms (0 to 500).
        #[serde(skip_serializing_if = "Option::is_none")]
        delay: Option<f64>,
    },
    /// Changes desk-wide settings (only the keys given change; null leaves a key unchanged, but for `rate` and `clock_device`, where it clears).
    Desk {
        /// Solo is after the fader (AFL) rather than before it (PFL).
        #[serde(skip_serializing_if = "Option::is_none")]
        solo_afl: Option<bool>,
        /// Automatic parking: channels follow their routing on and off the desk.
        #[serde(skip_serializing_if = "Option::is_none")]
        auto_park: Option<bool>,
        /// The automix on.
        #[serde(skip_serializing_if = "Option::is_none")]
        automix: Option<bool>,
        /// The duckers, each a merge patch (name, on, keys, targets, threshold, depth, attack, hold, release; null: unchanged).
        #[serde(skip_serializing_if = "Option::is_none")]
        duckers: Option<Vec<Value>>,
        /// Audio follows video (only the keys given change).
        #[serde(skip_serializing_if = "Option::is_none")]
        afv: Option<AfvPatch>,
        /// Samples per block from the desk's next start: 32, 64, 128 or 256.
        #[serde(skip_serializing_if = "Option::is_none")]
        block: Option<usize>,
        /// The desk's sample rate from its next start: 44100, 48000 or 96000; `""` (`Rate::Text(String::new())`) for the machine's (null in JSON too). Absent (`None`): unchanged.
        #[serde(skip_serializing_if = "Option::is_none")]
        rate: Option<Rate>,
        /// Each desk output's delay, ms (null: unchanged).
        #[serde(skip_serializing_if = "Option::is_none")]
        output_delay: Option<Vec<Option<f32>>>,
        /// The Behringer X32 whose preamps the desk controls over Ethernet (§M.23.1); kept with the desk, not in snapshots.
        #[serde(skip_serializing_if = "Option::is_none")]
        x32: Option<X32Patch>,
        /// The clock the desk follows (R.26): `auto`, `card`, `site`, `own` or `device` (the transmitter `clock_device`); kept with the desk, not in snapshots.
        #[serde(skip_serializing_if = "Option::is_none")]
        clock: Option<String>,
        /// The IDN audio transmitter (`HOST (name)`) the clock follows when `clock` is `device` (`""` or null: none); one the desk receives, not the desk's own output or one of its endpoints; at most 256 characters.
        #[serde(skip_serializing_if = "Option::is_none")]
        clock_device: Option<String>,
        /// Whether phones may use a `control` token on the IEM flow (§M.26).
        #[serde(skip_serializing_if = "Option::is_none")]
        iem_control: Option<bool>,
        /// Meter messages a second to phones that asked for them (§M.26): 0 (off), 1, 2, 4, 5, 10 or 20.
        #[serde(skip_serializing_if = "Option::is_none")]
        iem_meter_hz: Option<u32>,
        /// Feedback detection's thresholds and notches (§M.31; only the keys given change); kept with the desk, not in snapshots. Each bus's `feedback` (off, detect, notch) is a bus setting.
        #[serde(skip_serializing_if = "Option::is_none")]
        feedback: Option<FeedbackPatch>,
        /// The recorder's track format: `"float32"` (the default) or `"pcm24"`, from the next recording; kept with the desk, not in snapshots.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        record_format: Option<String>,
        /// Where new recordings go: `"library"` (the default; the media library's recordings when this machine has one, else the folder) or `"folder"`; kept with the desk, not in snapshots.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        recordings_place: Option<String>,
        /// The steps an edit list's history keeps, 1 to 10000 (500 by default), from the next list opened; kept with the desk, not in snapshots.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        edit_history_max: Option<usize>,
        /// The fade an edit list's cut edge with no fade of its own is played and exported with, 0 to 50 ms (5 by default), so a cut doesn't click; kept with the desk, not in snapshots.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        edit_cut_fade_ms: Option<u64>,
        /// How long the OSC port remembers a sender after its last message, 10 to 86400 s (300 by default), unless it subscribes; kept with the desk, not in snapshots.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        osc_client_keep_s: Option<u64>,
        /// How late a block may start before the desk counts itself behind real time, 0.5 to 50 ms (5 by default): the state's `behind` and the `behind` event; kept with the desk, not in snapshots.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        behind_ms: Option<f32>,
        /// The most silence a recording has written for sound lost in one go, 1 to 3600 s (60 by default); a longer gap ends the recording with an error; from the next recording; kept with the desk, not in snapshots.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        record_gap_max_s: Option<u64>,
    },
    /// Sets the X32 preamp behind input channel `n` (§M.23.1; at least one of the values). Not a channel setting: never saved, snapshotted or copied. Refused while the desk is locked, or when the channel's input is not an X32 USB channel carrying a preamp.
    Preamp {
        /// The channel, from 1.
        n: usize,
        /// The X32 preamp's gain, dB (-12 to 60, 0.5 dB steps).
        #[serde(skip_serializing_if = "Option::is_none")]
        gain_db: Option<f32>,
        /// 48 V phantom power on the X32 input.
        #[serde(skip_serializing_if = "Option::is_none")]
        phantom: Option<bool>,
        /// X32 polarity: inverts the X32's own channel strip, not what the desk receives over USB (the desk's `polarity` changes the desk's sound).
        #[serde(skip_serializing_if = "Option::is_none")]
        invert: Option<bool>,
    },
    /// Saves channel `n`'s settings as a preset.
    PresetSave {
        /// The preset's name.
        name: String,
        /// The channel, from 1.
        n: usize,
    },
    /// Loads a preset onto channel `n`.
    PresetLoad {
        /// The preset's name.
        name: String,
        /// The channel, from 1.
        n: usize,
    },
    /// Deletes a preset.
    PresetDelete {
        /// The preset's name.
        name: String,
    },
    /// The desk's channel count from its next start (1 to 64); `restart` to use it now.
    ChannelCount {
        /// Channels.
        n: usize,
    },
    /// The desk saved and started again at once by the IDN Node (refused when run by
    /// hand, or while it records).
    Restart {},
    /// The round trip measured: a click out of `output`, heard back on `input` (both from
    /// 1) looped back to it; answers `{ms, samples}`. Works while locked.
    LatencyTest {
        /// A desk output, from 1 (silent but for the click while it runs).
        output: usize,
        /// A desk input, from 1.
        input: usize,
    },
    /// Who is on the desk's OSC port (§M.38): the senders it listens to and the subscribers, each with when it was first and last heard, its messages and its last address; and the senders refused, the 16 heard last. Works while locked. Answered with `{"port", "clients": [{"address", "port", "first_heard", "last_heard", "ago_s", "messages", "last", "subscriber", "meters", "subscribed_for_s", "held"}], "refused": [{"address", "last_heard", "ago_s", "messages"}]}` (`port` null and the lists empty with OSC off).
    OscClients {},
    /// A channel as on a fresh desk (processing, levels, sends, groups), its name,
    /// colour, inputs, failover, place on the desk and link kept.
    ChannelReset {
        /// The channel, from 1.
        n: usize,
    },
    /// Copies one channel's settings onto another.
    CopyChannel {
        /// The channel copied, from 1.
        from: usize,
        /// The channel copied onto, from 1.
        n: usize,
    },
    /// Changes an input channel by a merge patch (keys: name, color, source, input_b, use_b, failover, shown, trim, polarity, delay, hpf, lpf, hpf_on, lpf_on, hpf_last, lpf_last, hpf_slope, lpf_slope, gate, eq_on, eq, comp, deesser, limiter, denoise, denoise_amount, mute, fader (dB), pan, link, solo, sends, fx_sends, stream, inserts, insert_point, dca, main, groups, mute_groups, automix, automix_weight, follows, safe, iem, iem_only). `hpf_on`/`lpf_on` switch a filter at its last frequency. A linked pair's second channel keeps its name, source, input_b, use_b and failover; the rest goes to the pair's first, whose settings it is given. Only an odd-numbered channel takes link: true.
    Channel {
        /// The channel, from 1.
        n: usize,
        /// The channel settings merge patch (keys in the variant's comment; nested objects merge, null removes).
        #[serde(flatten)]
        patch: Map<String, Value>,
    },
    /// Changes several input channels by the same merge patch, all or none (keys as `channel`).
    Channels {
        /// The channels, from 1.
        n: Vec<usize>,
        /// The channel settings merge patch (keys as `channel`'s).
        #[serde(flatten)]
        patch: Map<String, Value>,
    },
    /// Changes the main bus, an aux bus, the stream bus or the headphones by a merge patch (keys: name, color, eq_on, eq, comp, limiter, mute, fader (dB), pre, stereo, inserts, to_main, sources, source_names, listen, mono, dim, effect, geq, safe, aux_sends, loudness, feedback).
    Bus {
        /// The bus: "main", an aux bus from 1, "stream" or "headphones".
        bus: BusRef,
        /// The bus settings merge patch (keys in the variant's comment; nested objects merge, null removes).
        #[serde(flatten)]
        patch: Map<String, Value>,
    },
    /// Changes a DCA group (only the keys given change).
    Dca {
        /// The DCA group, 1 to 16.
        dca: usize,
        /// Its name.
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// Its fader, dB (added to each member's).
        #[serde(skip_serializing_if = "Option::is_none")]
        fader: Option<f32>,
        /// Its members muted.
        #[serde(skip_serializing_if = "Option::is_none")]
        mute: Option<bool>,
        /// Its colour in panels (`#rrggbb`; empty: none).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        color: Option<String>,
    },
    /// Saves the desk as a snapshot.
    SnapshotSave {
        /// The snapshot's name.
        name: String,
        /// It holds the IEM mixes and marks too (recalled with it); absent: false.
        #[serde(skip_serializing_if = "Option::is_none")]
        include_iem: Option<bool>,
    },
    /// Adds an IEM mix (answered with its id).
    IemMixAdd {
        /// The mix's name.
        name: String,
        /// Its id (letters, digits, '-', '_', '.'); absent: made from the name.
        #[serde(skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    /// Changes an IEM mix (only the keys given change); an `iem:<id>` token's only command.
    IemMix {
        /// The mix's id.
        id: String,
        /// Its name.
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// Its master level, dB (−144: off, to +10).
        #[serde(skip_serializing_if = "Option::is_none")]
        master_db: Option<f32>,
        /// The channels by id (the desk channel's number as text): each entry's keys given change; null takes the channel out of the mix.
        #[serde(skip_serializing_if = "Option::is_none")]
        channels: Option<std::collections::BTreeMap<String, Option<IemSendPatch>>>,
    },
    /// Deletes an IEM mix.
    IemMixDelete {
        /// The mix's id.
        id: String,
    },
    /// Adds a named output endpoint: some desk outputs as their own IDN output
    /// ("<desk> <name>"); answers its `id`.
    EndpointAdd {
        /// Its name (1 to 40 characters).
        name: String,
        /// The desk outputs it carries, from 1, in order; needed unless `bus` is given.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outputs: Option<Vec<usize>>,
        /// A desk bus to carry instead: `"main"`, or an aux bus from 1 (the outputs the output patch has it on, else two free ones patched to it).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bus: Option<BusRef>,
    },
    /// Changes an endpoint's name and/or outputs (its IDN output is made again).
    Endpoint {
        /// The endpoint's id.
        id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        outputs: Option<Vec<usize>>,
        /// A desk bus to carry instead, as `endpoint_add`'s.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bus: Option<BusRef>,
    },
    /// Removes an endpoint.
    EndpointRemove {
        /// The endpoint's id.
        id: String,
    },
    /// Changes one channel's send into one aux bus or the stream bus (only the keys given
    /// change).
    Send {
        /// The channel, from 1.
        n: usize,
        /// The aux bus, from 1, or "stream".
        bus: SendBus,
        /// The send's level, dB (−144: off).
        #[serde(skip_serializing_if = "Option::is_none")]
        level: Option<f32>,
        /// On.
        #[serde(skip_serializing_if = "Option::is_none")]
        on: Option<bool>,
        /// Its place in a stereo aux bus, −1 to +1.
        #[serde(skip_serializing_if = "Option::is_none")]
        pan: Option<f32>,
        /// Before the channel's fader (true) or after.
        #[serde(skip_serializing_if = "Option::is_none")]
        pre: Option<bool>,
    },
    /// Recalls a snapshot (the recall-safe channels and buses stay).
    SnapshotRecall {
        /// The snapshot's name.
        name: String,
        /// What it takes; absent: everything.
        #[serde(skip_serializing_if = "Option::is_none")]
        scope: Option<SnapshotScope>,
        /// Faders, sends and pans moved over this many seconds (0 to 10; absent: 0.2).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fade_s: Option<f32>,
    },
    /// The snapshots' order: those named first, in this order; the rest after by name.
    SnapshotOrder {
        /// Snapshot names.
        names: Vec<String>,
    },
    /// Deletes a snapshot.
    SnapshotDelete {
        /// The snapshot's name.
        name: String,
    },
    /// Takes the site's switchers' outputs as desk inputs, or stops.
    SwitcherInputs {
        /// On; absent: true.
        #[serde(skip_serializing_if = "Option::is_none")]
        on: Option<bool>,
    },
    /// Takes one switcher's output as a desk input, or stops.
    SwitcherInput {
        /// The switcher's name.
        name: String,
        /// On; absent: true.
        #[serde(skip_serializing_if = "Option::is_none")]
        on: Option<bool>,
    },
    /// A switcher output's sound from a desk bus.
    SwitcherFeed {
        /// The switcher's name.
        name: String,
        /// The desk bus (as the state names it); absent or null: the switcher's own sound.
        #[serde(skip_serializing_if = "Option::is_none")]
        bus: Option<String>,
    },
    /// Changes a strip's plugin chain.
    Insert {
        /// The strip.
        #[serde(flatten)]
        strip: Strip,
        /// What changes.
        #[serde(flatten)]
        op: InsertOp,
    },
    /// Sets a plugin's parameter.
    PluginSet {
        /// The strip.
        #[serde(flatten)]
        strip: Strip,
        /// The plugin's place in the chain, from 0.
        index: usize,
        /// The parameter's id.
        param: u32,
        /// The value, in the parameter's range.
        value: f64,
    },
    /// Opens or closes a plugin's own window on the desk's machine.
    PluginWindow {
        /// The strip.
        #[serde(flatten)]
        strip: Strip,
        /// The plugin's place in the chain, from 0.
        index: usize,
        /// Open; absent: the other way round from now.
        #[serde(skip_serializing_if = "Option::is_none")]
        open: Option<bool>,
        /// The application's window to show it in (`x11:ID`, `hwnd:ID`); absent: its own.
        #[serde(skip_serializing_if = "Option::is_none")]
        parent: Option<String>,
    },
}

/// `cmd` with `body` as its typed [`Command`], or why it isn't one (an unknown name, a
/// field of the wrong kind, one missing, one the command doesn't have). A field the
/// command doesn't have but given as null is let through: it asks for nothing.
pub fn parse(cmd: &str, body: &Value) -> Result<Command, String> {
    let body = if body.is_null() {
        json!({})
    } else {
        body.clone()
    };
    let given = json!({"cmd": cmd, "body": body});
    let c = Command::deserialize(&given).map_err(|e| {
        let e = e.to_string();
        if e.starts_with("unknown variant") {
            format!("no such command {cmd:?}")
        } else {
            format!("{cmd}: {e}")
        }
    })?;
    // (A misspelled field was passed over: the command did nothing, or more than asked.)
    let taken = serde_json::to_value(&c).map_err(|e| format!("{cmd}: {e}"))?;
    match not_taken(&given["body"], &taken["body"]) {
        Some(field) => Err(format!("{cmd}: no such field {field:?}")),
        None => Ok(c),
    }
}

/// The first field of `given` (not null) that `taken`, what was read of it, doesn't have:
/// its path (`eq.2.gian`; a list's elements from 1). Compared only where both are objects,
/// or both lists: a value may be taken in another form (a number as text).
pub(super) fn not_taken(given: &Value, taken: &Value) -> Option<String> {
    let below = |k: &str, g: &Value, t: &Value| not_taken(g, t).map(|p| format!("{k}.{p}"));
    match (given, taken) {
        (Value::Object(g), Value::Object(t)) => {
            g.iter()
                .filter(|(_, v)| !v.is_null())
                .find_map(|(k, v)| match t.get(k) {
                    None => Some(k.clone()),
                    Some(x) => below(k, v, x),
                })
        }
        (Value::Array(g), Value::Array(t)) => g
            .iter()
            .zip(t)
            .enumerate()
            .find_map(|(i, (g, t))| below(&(i + 1).to_string(), g, t)),
        _ => None,
    }
}

/// The JSON schema of [`Command`].
pub fn schema() -> Value {
    serde_json::to_value(schemars::schema_for!(Command)).unwrap_or(Value::Null)
}

/// A one-key merge patch.
fn one(k: &str, v: Value) -> Map<String, Value> {
    Map::from_iter([(k.to_owned(), v)])
}

#[cfg(test)]
mod tests;
